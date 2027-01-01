//! The janiform auth plane against a real OpenID Connect issuer: navikt
//! mock-oauth2-server 6.1.1, with an issuer named `pali-test`.
//!
//! Every test here is `#[ignore]`d, so a run without the mock reports them
//! as skipped, not passed. Run them with `PALI_TEST_OIDC_ISSUER` naming the
//! mock's `pali-test` issuer, reached as `127.0.0.1` (the mock builds its
//! issuer string from the Host header); a test run without it fails:
//!
//! ```text
//! PALI_TEST_OIDC_ISSUER=http://127.0.0.1:8080/pali-test \
//!     cargo nextest run --test auth_plane_oidc --run-ignored all
//! PALI_TEST_OIDC_ISSUER=http://127.0.0.1:8080/pali-test \
//!     cargo test --test auth_plane_oidc -- --ignored
//! ```
//!
//! The mock's signing keys are public: run it on 127.0.0.1 only, and never
//! point a pali that is not a test at it.
//!
//! The plane is started the way `pali serve` starts it,
//! [`AuthPlane::connect`] with discovery against the issuer, and driven
//! through [`app_router`] with an `Authorization: Bearer` header on `/mcp`.
//! Every refusal answers the same 401, so the reason a token was refused is
//! read from janiform's `bearer token refused` event; each negative
//! must be refused for the one thing that makes it negative. Each token is
//! decoded first, so the test also shows that the mock gave the shape the
//! case is named for.
//!
//! Regressions that turn this red: discovery or key-set handling that does
//! not work against a real issuer, an RS256 key janiform cannot use, or
//! a check on `typ`, `aud`, `iss`, `exp`, `sub` or the signature that
//! admits what it should refuse or refuses for the wrong reason.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use http::{Method, Request, StatusCode};
use janiform::{AuditError, AuditPoint, AuditRecord, AuditSink, BoxFut};
use pali::{
    access::{
        app_router, required_audit, AuthPlane, AuthPlaneMode, AuthPlaneSettings,
        RawAuthPlaneSettings,
    },
    auth::AuthProvider,
    embedding::EmbeddingBackend,
    error::MemoryError,
    health::{healthz_handler, HealthRegistry},
    index::InMemoryStore,
    repo::MemoryRepo,
    server::MemoryServer,
    types::{AppState, MemoryName, Scope},
};
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;
use tracing_subscriber::layer::SubscriberExt as _;

/// The audience the mock's `pali-test` mappings must put in `aud`. janiform
/// takes only a URL here, so mappings that mint `pali` do not work.
const AUDIENCE: &str = "https://pali.example/mcp";
/// Any client id and secret are accepted by the mock; this one becomes
/// `sub` and `client_id` in client_credentials tokens.
const CLIENT_ID: &str = "pali-test-client";
const CLIENT_SECRET: &str = "anything";

/// The issuer under test. These tests are `#[ignore]`d; one that is run
/// without `PALI_TEST_OIDC_ISSUER` fails rather than passing unexercised.
fn oidc_issuer() -> String {
    match std::env::var("PALI_TEST_OIDC_ISSUER") {
        Ok(issuer) if !issuer.is_empty() => issuer.trim_end_matches('/').to_owned(),
        _ => panic!("PALI_TEST_OIDC_ISSUER is not set; see this file's doc comment"),
    }
}

/// Another issuer id of the same mock: `<base>/<id>`.
fn sibling(issuer: &str, id: &str) -> String {
    let (base, _) = issuer.rsplit_once('/').expect("issuer has a path");
    format!("{base}/{id}")
}

// ---------------------------------------------------------------------------
// Refusal reasons, from janiform's event
// ---------------------------------------------------------------------------

/// Collects the `reason` of every `bearer token refused` event.
#[derive(Clone, Default)]
struct Refusals(Arc<Mutex<Vec<String>>>);

#[derive(Default)]
struct Fields {
    message: Option<String>,
    reason: Option<String>,
}

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "reason" {
            self.reason = Some(value.to_owned());
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Refusals {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        if fields.message.as_deref() == Some("bearer token refused") {
            self.0
                .lock()
                .unwrap()
                .push(fields.reason.unwrap_or_default());
        }
    }
}

impl Refusals {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

// ---------------------------------------------------------------------------
// Tokens from the mock
// ---------------------------------------------------------------------------

struct Jwt {
    raw: String,
    header: Value,
    claims: Value,
}

fn decode_part(part: &str) -> Value {
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).expect("base64url part"))
        .expect("JSON part")
}

impl Jwt {
    fn parse(raw: &str) -> Self {
        let parts: Vec<&str> = raw.split('.').collect();
        assert_eq!(parts.len(), 3, "a compact JWS");
        Self {
            raw: raw.to_owned(),
            header: decode_part(parts[0]),
            claims: decode_part(parts[1]),
        }
    }

    /// The same token with its header's `kid` replaced: the signature then
    /// covers a header it was not made over.
    fn with_kid(&self, kid: &str) -> String {
        let mut header = self.header.clone();
        header["kid"] = json!(kid);
        let (_, rest) = self.raw.split_once('.').unwrap();
        format!("{}.{rest}", URL_SAFE_NO_PAD.encode(header.to_string()))
    }
}

/// Whether `aud` is, or contains, `audience`.
fn names_audience(aud: &Value, audience: &str) -> bool {
    match aud {
        Value::String(s) => s == audience,
        Value::Array(a) => a.iter().any(|v| v == audience),
        _ => false,
    }
}

/// The per-token claims, which differ between any two tokens.
const PER_TOKEN: [&str; 4] = ["jti", "iat", "nbf", "exp"];

/// Asserts that `control` differs from `positive` in its header only at
/// `header_keys` and in its claims only at `claim_keys` (besides the
/// per-token claims), each key present in at least one of the two.
fn assert_differs_only(positive: &Jwt, control: &Jwt, header_keys: &[&str], claim_keys: &[&str]) {
    fn diff(a: &Value, b: &Value, skip: &[&str]) -> Vec<String> {
        let (a, b) = (a.as_object().unwrap(), b.as_object().unwrap());
        let mut keys: Vec<&String> = a.keys().chain(b.keys()).collect();
        keys.sort();
        keys.dedup();
        keys.into_iter()
            .filter(|k| !skip.contains(&k.as_str()) && a.get(*k) != b.get(*k))
            .cloned()
            .collect()
    }
    let mut header_keys: Vec<String> = header_keys.iter().map(|k| k.to_string()).collect();
    header_keys.sort();
    assert_eq!(diff(&positive.header, &control.header, &[]), header_keys);
    let mut claim_keys: Vec<String> = claim_keys.iter().map(|k| k.to_string()).collect();
    claim_keys.sort();
    let skip: Vec<&str> = PER_TOKEN
        .into_iter()
        .filter(|k| !claim_keys.iter().any(|c| c == k))
        .collect();
    assert_eq!(diff(&positive.claims, &control.claims, &skip), claim_keys);
}

/// A token response from `issuer`'s token endpoint for `form`.
async fn token_response(issuer: &str, form: &[(&str, &str)]) -> Value {
    let resp = reqwest::Client::new()
        .post(format!("{issuer}/token"))
        .basic_auth(CLIENT_ID, Some(CLIENT_SECRET))
        .form(form)
        .send()
        .await
        .expect("token request");
    assert!(
        resp.status().is_success(),
        "token request: {}",
        resp.status()
    );
    resp.json().await.expect("token response JSON")
}

/// The client_credentials access token from `issuer`, with `control` if
/// given.
async fn access_token(issuer: &str, control: Option<&str>) -> Jwt {
    let mut form = vec![
        ("grant_type", "client_credentials"),
        ("scope", "memory:read"),
    ];
    if let Some(control) = control {
        form.push(("control", control));
    }
    let resp = token_response(issuer, &form).await;
    assert!(
        resp.get("id_token").is_none(),
        "client_credentials issues no ID token"
    );
    Jwt::parse(resp["access_token"].as_str().expect("access_token"))
}

/// The positive, checked to be the access token every control is measured
/// against.
async fn positive(issuer: &str) -> Jwt {
    let token = access_token(issuer, None).await;
    assert_eq!(token.header["typ"], "at+jwt");
    assert_eq!(token.claims["iss"], issuer);
    assert!(names_audience(&token.claims["aud"], AUDIENCE));
    assert_eq!(token.claims["sub"], CLIENT_ID);
    assert_eq!(token.claims["client_id"], CLIENT_ID);
    token
}

// ---------------------------------------------------------------------------
// The host under test
// ---------------------------------------------------------------------------

/// A deterministic embedding, so writes succeed and only the plane decides.
struct UnitEmbedding;

#[async_trait]
impl EmbeddingBackend for UnitEmbedding {
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, MemoryError> {
        Ok(texts.iter().map(|_| vec![1.0, 0.0, 0.0, 0.0]).collect())
    }

    fn dimensions(&self) -> usize {
        4
    }
}

/// An audit sink that records and acknowledges every record.
#[derive(Default)]
struct Sink(Mutex<Vec<AuditRecord>>);

impl AuditSink for Sink {
    fn write(&self, rec: AuditRecord) -> BoxFut<'_, Result<(), AuditError>> {
        self.0.lock().unwrap().push(rec);
        Box::pin(std::future::ready(Ok(())))
    }
}

struct Host {
    _tmp: tempfile::TempDir,
    _trace: tracing::subscriber::DefaultGuard,
    issuer: String,
    state: Arc<AppState>,
    sink: Arc<Sink>,
    refusals: Refusals,
    router: axum::Router,
}

/// A host whose plane was started by [`AuthPlane::connect`] against
/// `issuer`, with the settings `pali serve` reads from its environment.
async fn host(issuer: &str) -> Host {
    let refusals = Refusals::default();
    // Thread-local: a `#[tokio::test]` runs on the current thread.
    let trace =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(refusals.clone()));

    let mut raw = RawAuthPlaneSettings::default();
    raw.oidc_issuer = Some(issuer.to_owned());
    raw.oidc_client_id = Some(CLIENT_ID.into());
    raw.oidc_client_secret = Some(CLIENT_SECRET.into());
    raw.oidc_redirect_url = Some("https://pali.example/auth/callback".into());
    raw.access_token_profile = Some("rfc9068".into());
    raw.access_token_audience = Some(AUDIENCE.into());
    let settings = AuthPlaneSettings::resolve(AuthPlaneMode::Janiform, raw)
        .expect("settings")
        .expect("a configured plane");
    let sink = Arc::new(Sink::default());
    let plane = Arc::new(
        AuthPlane::connect(&settings, required_audit(sink.clone()), 10)
            .await
            .expect("the plane starts against the issuer"),
    );
    assert_eq!(plane.issuer(), issuer);

    let tmp = tempfile::tempdir().expect("temp dir");
    let repo = MemoryRepo::init_or_open(tmp.path(), None).expect("repo init");
    let state = Arc::new(AppState::new(
        Arc::new(repo),
        "main".to_string(),
        Box::new(UnitEmbedding),
        Box::new(InMemoryStore::new(4)),
        AuthProvider::new(),
        HealthRegistry::new(),
        None,
    ));
    let public = axum::Router::new()
        .route("/healthz", axum::routing::get(healthz_handler))
        .with_state(Arc::clone(&state));
    let ct = CancellationToken::new();
    let mut config = StreamableHttpServerConfig::default();
    config.cancellation_token = ct.child_token();
    std::mem::forget(ct);
    let factory = {
        let state = Arc::clone(&state);
        let plane = Arc::clone(&plane);
        move || Ok(MemoryServer::new(Arc::clone(&state)).with_auth_plane(&plane))
    };
    let mcp = StreamableHttpService::new(
        factory,
        Arc::new(LocalSessionManager::default()),
        config
            .with_legacy_session_mode(false)
            .with_json_response(true),
    );
    let router = app_router(public, "/mcp", mcp, Some(&plane));
    Host {
        _tmp: tmp,
        _trace: trace,
        issuer: issuer.to_owned(),
        state,
        sink,
        refusals,
        router,
    }
}

impl Host {
    /// A `remember` of `name` sent with `bearer`.
    async fn remember(&self, bearer: &str, name: &str) -> http::Response<Body> {
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "remember", "arguments": { "name": name, "content": "x" } },
        });
        let req = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header(http::header::HOST, "localhost")
            .header(http::header::ACCEPT, "application/json, text/event-stream")
            .header(http::header::CONTENT_TYPE, "application/json")
            .header(http::header::AUTHORIZATION, format!("Bearer {bearer}"))
            .body(Body::from(body.to_string()))
            .unwrap();
        self.router
            .clone()
            .oneshot(req)
            .await
            .expect("service call")
    }

    async fn stored(&self, name: &str) -> bool {
        self.state
            .repo
            .read_memory(&MemoryName::new(name).unwrap(), &Scope::Root)
            .await
            .is_ok()
    }

    fn checks(&self) -> Vec<AuditRecord> {
        self.sink
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.point == AuditPoint::Check)
            .cloned()
            .collect()
    }

    /// `token` is admitted: the write lands, checked as the token's
    /// subject from the configured issuer, and nothing is refused.
    async fn assert_admitted(&self, token: &Jwt, name: &str) {
        let before = self.checks().len();
        let resp = self.remember(&token.raw, name).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body.get("error").is_none(), "{body}");
        assert_ne!(body["result"]["isError"], true, "{body}");
        assert!(self.stored(name).await, "the write landed");
        let checks = self.checks();
        assert_eq!(checks.len(), before + 1);
        let check = checks.last().unwrap();
        assert_eq!(check.subject.as_ref().unwrap().as_str(), CLIENT_ID);
        assert_eq!(check.issuer.as_ref().unwrap().as_str(), self.issuer);
        assert_eq!(self.refusals.take(), Vec::<String>::new());
    }

    /// `token` is refused with the RFC 6750 challenge, for `reason` and
    /// nothing else, before any write or check.
    async fn assert_refused(&self, token: &str, reason: &str) {
        let resp = self.remember(token, "refused").await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers().get(http::header::WWW_AUTHENTICATE).unwrap(),
            "Bearer resource_metadata=\"https://pali.example/.well-known/oauth-protected-resource/mcp\", \
             error=\"invalid_token\""
        );
        assert_eq!(self.refusals.take(), vec![reason.to_owned()]);
        assert!(!self.stored("refused").await, "no write");
        assert!(self.checks().is_empty(), "no check");
    }
}

/// A one-claim control from `pali-test`: shown to differ from the positive
/// where `header_keys` and `claim_keys` say, then refused for `reason`; the
/// positive, from the same issuer and host, is admitted beside it.
async fn control_case(
    control: &str,
    header_keys: &[&str],
    claim_keys: &[&str],
    reason: &str,
) -> (Jwt, Jwt) {
    let issuer = oidc_issuer();
    let host = host(&issuer).await;
    let positive = positive(&issuer).await;
    let token = access_token(&issuer, Some(control)).await;
    assert_differs_only(&positive, &token, header_keys, claim_keys);
    host.assert_refused(&token.raw, reason).await;
    host.assert_admitted(&positive, "admitted").await;
    (positive, token)
}

// ---------------------------------------------------------------------------
// The cases
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "needs PALI_TEST_OIDC_ISSUER (a mock OIDC issuer)"]
async fn the_positive_access_token_is_admitted() {
    let issuer = oidc_issuer();
    let host = host(&issuer).await;
    let token = positive(&issuer).await;
    host.assert_admitted(&token, "admitted").await;
}

/// The token-purpose case: the ID token the mock issues on the password
/// grant, from the same issuer and key, is refused as not an access token.
/// So is the access token beside it, which carries `typ: JWT` too.
#[tokio::test]
#[ignore = "needs PALI_TEST_OIDC_ISSUER (a mock OIDC issuer)"]
async fn an_id_token_from_the_same_issuer_is_refused() {
    let issuer = oidc_issuer();
    let host = host(&issuer).await;
    let positive = positive(&issuer).await;
    let resp = token_response(
        &issuer,
        &[
            ("grant_type", "password"),
            ("username", "alice"),
            ("password", "anything"),
            ("scope", "openid memory:read"),
        ],
    )
    .await;
    let id_token = Jwt::parse(resp["id_token"].as_str().expect("id_token"));
    assert_eq!(id_token.header["typ"], "JWT");
    assert_eq!(id_token.header["kid"], positive.header["kid"], "same key");
    assert_eq!(id_token.claims["iss"], issuer);
    assert!(names_audience(&id_token.claims["aud"], CLIENT_ID));
    assert!(!names_audience(&id_token.claims["aud"], AUDIENCE));
    assert_eq!(id_token.claims["sub"], "alice");
    assert!(id_token.claims.get("client_id").is_none());
    host.assert_refused(&id_token.raw, "type").await;

    let beside = Jwt::parse(resp["access_token"].as_str().expect("access_token"));
    assert_eq!(beside.header["typ"], "JWT");
    host.assert_refused(&beside.raw, "type").await;

    host.assert_admitted(&positive, "admitted").await;
}

#[tokio::test]
#[ignore = "needs PALI_TEST_OIDC_ISSUER (a mock OIDC issuer)"]
async fn wrong_aud_is_refused_on_audience() {
    let (_, token) = control_case("wrong-aud", &[], &["aud"], "audience").await;
    assert!(names_audience(&token.claims["aud"], "not-pali"));
    assert!(!names_audience(&token.claims["aud"], AUDIENCE));
}

#[tokio::test]
#[ignore = "needs PALI_TEST_OIDC_ISSUER (a mock OIDC issuer)"]
async fn typ_jwt_is_refused_as_not_an_access_token() {
    let (_, token) = control_case("typ-jwt", &["typ"], &[], "type").await;
    assert_eq!(token.header["typ"], "JWT");
}

#[tokio::test]
#[ignore = "needs PALI_TEST_OIDC_ISSUER (a mock OIDC issuer)"]
async fn wrong_iss_is_refused_on_issuer() {
    let (positive, token) = control_case("wrong-iss", &[], &["iss"], "issuer").await;
    let iss = positive.claims["iss"].as_str().unwrap();
    assert_eq!(token.claims["iss"], sibling(iss, "not-pali-test"));
    assert_eq!(token.header["kid"], positive.header["kid"], "same key");
}

#[tokio::test]
#[ignore = "needs PALI_TEST_OIDC_ISSUER (a mock OIDC issuer)"]
async fn expired_is_refused_as_expired() {
    let (_, token) = control_case("expired", &[], &["exp"], "expired").await;
    assert_eq!(token.claims["exp"], 946_684_800);
}

#[tokio::test]
#[ignore = "needs PALI_TEST_OIDC_ISSUER (a mock OIDC issuer)"]
async fn no_sub_is_refused_on_a_missing_claim() {
    let (_, token) = control_case("no-sub", &[], &["sub"], "subject").await;
    assert!(token.claims.get("sub").is_none());
}

/// The foreign-issuer attack shape: the positive request to another issuer
/// of the mock, signed by that issuer's own key. Refused at the key lookup,
/// which comes before the claims; its `iss` only stops the key set being
/// fetched again for it.
#[tokio::test]
#[ignore = "needs PALI_TEST_OIDC_ISSUER (a mock OIDC issuer)"]
async fn a_foreign_issuers_token_is_refused_at_the_key_lookup() {
    let issuer = oidc_issuer();
    let host = host(&issuer).await;
    let positive = positive(&issuer).await;
    let foreign = sibling(&issuer, "not-pali-test");
    let token = access_token(&foreign, None).await;
    assert_differs_only(&positive, &token, &["kid"], &["iss"]);
    assert_eq!(token.claims["iss"], foreign);
    host.assert_refused(&token.raw, "no_key").await;
    host.assert_admitted(&positive, "admitted").await;
}

/// The wrong-signature attack shape: signed by another issuer's key with
/// `iss` set to the trusted issuer. Refused at the key lookup as it comes,
/// and, with its `kid` rewritten to the trusted key's, on the signature.
#[tokio::test]
#[ignore = "needs PALI_TEST_OIDC_ISSUER (a mock OIDC issuer)"]
async fn a_token_signed_by_another_key_is_refused() {
    let issuer = oidc_issuer();
    let host = host(&issuer).await;
    let positive = positive(&issuer).await;
    let token = access_token(&sibling(&issuer, "pali-test-other-key"), None).await;
    assert_differs_only(&positive, &token, &["kid"], &[]);
    host.assert_refused(&token.raw, "no_key").await;
    let rewritten = token.with_kid(positive.header["kid"].as_str().unwrap());
    host.assert_refused(&rewritten, "signature").await;
    host.assert_admitted(&positive, "admitted").await;
}
