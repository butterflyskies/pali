//! The janiform auth plane, end to end through the router pali serves
//! (`pali::access::app_router`, the function `main` calls).
//!
//! Configured, these tests show: every route of the final `/mcp` subtree
//! refuses a request with no principal and admits one with a login session
//! or an RFC 9068 access token; an ID token is refused on the bearer path,
//! even beside a valid session cookie; an MCP session opened by one caller
//! cannot be used or ended by another; a write by cookie needs pali's own
//! `Origin`; the protected resource metadata is served to anyone; each refusal
//! is one line at `warn`; and a memory write whose audit record the sink
//! refuses has no effect.
//! Unconfigured, `/mcp` is served to anyone, as before the plane.
//!
//! Regressions that turn this red: the guard applied before the subtree is
//! assembled or outside janiform's layers, a bearer that falls back to the
//! cookie, a token accepted under a scheme other than `Bearer`, a check on
//! `typ` or `aud` that admits ID tokens, binding keyed by anything but the
//! caller's issuer and subject, a cookie write let through with no `Origin` or
//! another's, the metadata behind the guard, a write gate that reads only the
//! decision, runs after the write or audits the wrong action, or the
//! unconfigured router growing a layer.
//!
//! These build their own router and server factory, against a provider the
//! test serves on 127.0.0.1; that `pali serve` assembles the same plane is
//! shown by `auth_plane_serve.rs`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::body::Body;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ed25519_dalek::{Signer as _, SigningKey};
use http::{Method, Request, StatusCode};
use janiform::{
    AuditError, AuditPoint, AuditRecord, AuditSink, BoxFut, Config, IssuerId, Janiform,
    MemorySessionStore, ProviderConfig, SessionDigest, SessionId, SessionRecord, SessionStore,
    SubjectId,
};
use pali::session_cap::BoundedSessionManagerBuilder;
use pali::{
    access::{
        app_router, required_audit, AuthPlane, AuthPlaneError, AuthPlaneMode, AuthPlaneSettings,
        RawAuthPlaneSettings,
    },
    auth::AuthProvider,
    embedding::EmbeddingBackend,
    error::MemoryError,
    health::{healthz_handler, HealthRegistry},
    index::InMemoryStore,
    repo::MemoryRepo,
    server::MemoryServer,
    types::{AppState, Memory, MemoryMetadata, MemoryName, Scope},
};
use rmcp::transport::streamable_http_server::{
    session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;

const CLIENT_ID: &str = "pali-login";
const REDIRECT_URL: &str = "https://pali.example/auth/callback";
/// The origin of [`REDIRECT_URL`], which pali's own pages send.
const ORIGIN: &str = "https://pali.example";
const AUDIENCE: &str = "https://pali.example/mcp";
const COOKIE: &str = "__Host-janiform_session";

// ---------------------------------------------------------------------------
// The host under test
// ---------------------------------------------------------------------------

/// A deterministic embedding, so writes succeed and only the gate decides.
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

/// An audit sink that records what it is given and acknowledges it, or
/// refuses every write.
#[derive(Default)]
struct Sink {
    refuse: bool,
    records: Mutex<Vec<AuditRecord>>,
}

#[derive(Debug, thiserror::Error)]
#[error("sink refused")]
struct Refused;

impl AuditSink for Sink {
    fn write(&self, rec: AuditRecord) -> BoxFut<'_, Result<(), AuditError>> {
        self.records.lock().unwrap().push(rec);
        let answer = if self.refuse {
            Err(AuditError::Sink(Box::new(Refused)))
        } else {
            Ok(())
        };
        Box::pin(std::future::ready(answer))
    }
}

fn signing_key() -> SigningKey {
    SigningKey::from_bytes(&[11; 32])
}

/// A provider on 127.0.0.1 that serves discovery and a key set holding
/// [`signing_key`]; returns its issuer URL. It stops with the test's runtime.
async fn provider() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the provider");
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    let discovery = json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "jwks_uri": format!("{issuer}/jwks"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["EdDSA"],
    });
    let jwks = json!({ "keys": [{
        "kty": "OKP", "crv": "Ed25519", "use": "sig", "alg": "EdDSA", "kid": "k1",
        "x": URL_SAFE_NO_PAD.encode(signing_key().verifying_key().as_bytes()),
    }]});
    let app = axum::Router::new()
        .route(
            "/.well-known/openid-configuration",
            axum::routing::get(move || std::future::ready(axum::Json(discovery.clone()))),
        )
        .route(
            "/jwks",
            axum::routing::get(move || std::future::ready(axum::Json(jwks.clone()))),
        );
    tokio::spawn(async move { axum::serve(listener, app).await });
    issuer
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn sign(header: Value, claims: Value) -> String {
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let sig = signing_key().sign(input.as_bytes());
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig.to_bytes()))
}

struct Host {
    _tmp: tempfile::TempDir,
    issuer: String,
    state: Arc<AppState>,
    sessions: Arc<MemorySessionStore>,
    sink: Arc<Sink>,
    router: axum::Router,
}

enum Mode {
    /// rmcp's stateful mode, as `main` serves it.
    Stateful,
    /// One self-contained JSON request per tool call.
    StatelessJson,
}

fn state(tmp: &tempfile::TempDir) -> Arc<AppState> {
    let repo = MemoryRepo::init_or_open(tmp.path(), None).expect("repo init");
    Arc::new(AppState::new(
        Arc::new(repo),
        "main".to_string(),
        Box::new(UnitEmbedding),
        Box::new(InMemoryStore::new(4)),
        AuthProvider::new(),
        HealthRegistry::new(),
        None,
    ))
}

fn public(state: &Arc<AppState>) -> axum::Router {
    axum::Router::new()
        .route("/healthz", axum::routing::get(healthz_handler))
        .with_state(Arc::clone(state))
}

/// The router `main` serves: `public` plus the MCP service at `/mcp`,
/// through `app_router` with `plane`.
fn serve(state: &Arc<AppState>, plane: Option<Arc<AuthPlane>>, mode: Mode) -> axum::Router {
    let ct = CancellationToken::new();
    let mut config = StreamableHttpServerConfig::default();
    config.cancellation_token = ct.child_token();
    std::mem::forget(ct);
    let factory = {
        let state = Arc::clone(state);
        let plane = plane.clone();
        move || {
            let server = MemoryServer::new(Arc::clone(&state));
            Ok(match &plane {
                Some(plane) => server.with_auth_plane(plane),
                None => server,
            })
        }
    };
    let public = public(state);
    match mode {
        Mode::Stateful => app_router(
            public,
            "/mcp",
            StreamableHttpService::new(
                factory,
                BoundedSessionManagerBuilder::new(10).build(),
                config,
            ),
            plane.as_deref(),
        ),
        Mode::StatelessJson => app_router(
            public,
            "/mcp",
            StreamableHttpService::new(
                factory,
                Arc::new(LocalSessionManager::default()),
                config
                    .with_legacy_session_mode(false)
                    .with_json_response(true),
            ),
            plane.as_deref(),
        ),
    }
}

/// Settings for a plane whose provider is `issuer` and whose bearer tokens
/// name `audience`.
fn settings(issuer: &str, audience: &str) -> AuthPlaneSettings {
    let mut raw = RawAuthPlaneSettings::default();
    raw.oidc_issuer = Some(issuer.into());
    raw.oidc_client_id = Some(CLIENT_ID.into());
    raw.oidc_redirect_url = Some(REDIRECT_URL.into());
    raw.access_token_profile = Some("rfc9068".into());
    raw.access_token_audience = Some(audience.into());
    AuthPlaneSettings::resolve(AuthPlaneMode::Janiform, raw)
        .expect("settings")
        .expect("a configured plane")
}

/// The configured host: janiform with an in-memory session store, required
/// audit to `sink`, a stub login route where janiform's routes go, and a
/// provider of its own.
async fn configured(mode: Mode, refuse_audit: bool) -> Host {
    let issuer = provider().await;
    let tmp = tempfile::tempdir().expect("temp dir");
    let state = state(&tmp);
    let sessions = Arc::new(MemorySessionStore::default());
    let sink = Arc::new(Sink {
        refuse: refuse_audit,
        ..Sink::default()
    });
    let jf = Janiform::new(
        Config {
            provider: ProviderConfig::new(&issuer, CLIENT_ID, REDIRECT_URL),
            session_ttl: Duration::from_secs(3600),
        },
        sessions.clone(),
        required_audit(sink.clone()),
    )
    .unwrap();
    // janiform's real routes send the browser to the provider; their mount
    // point is what is under test here.
    let auth_routes = axum::Router::new().route("/login", axum::routing::get(|| async { "login" }));
    let plane = AuthPlane::new(jf, auth_routes, &settings(&issuer, AUDIENCE), 10)
        .await
        .unwrap();
    let router = serve(&state, Some(Arc::new(plane)), mode);
    Host {
        _tmp: tmp,
        issuer,
        state,
        sessions,
        sink,
        router,
    }
}

impl Host {
    /// An RFC 9068 access token for `subject`, issued for pali.
    fn access_token(&self, subject: &str) -> String {
        sign(
            json!({ "alg": "EdDSA", "typ": "at+jwt", "kid": "k1" }),
            json!({
                "iss": self.issuer, "aud": AUDIENCE, "sub": subject, "client_id": "seat",
                "iat": now(), "exp": now() + 600, "jti": format!("jti-{subject}"),
            }),
        )
    }

    /// An OpenID Connect ID token for `subject` from the same issuer and
    /// key: audience the login client, `typ` `JWT`.
    fn id_token(&self, subject: &str) -> String {
        sign(
            json!({ "alg": "EdDSA", "typ": "JWT", "kid": "k1" }),
            json!({
                "iss": self.issuer, "aud": CLIENT_ID, "sub": subject,
                "iat": now(), "exp": now() + 600, "nonce": "n",
            }),
        )
    }

    /// A live login session for `subject`; returns its cookie value.
    async fn login(&self, subject: &str) -> String {
        self.login_at(&self.issuer, subject).await
    }

    /// A live login session for `subject` as vouched for by `issuer`.
    async fn login_at(&self, issuer: &str, subject: &str) -> String {
        let vouched = issuer.replace(|c: char| !c.is_ascii_alphanumeric(), "-");
        let id = format!("session-{subject}-{vouched}");
        self.sessions
            .save(
                SessionRecord {
                    digest: SessionDigest::of(&SessionId::new(id.clone())),
                    subject: SubjectId::new(subject),
                    issuer: IssuerId::new(issuer),
                    expires_at: SystemTime::now() + Duration::from_secs(3600),
                    auth_time: None,
                },
                SystemTime::now(),
            )
            .await
            .unwrap();
        id
    }

    async fn send(&self, req: Request<Body>) -> http::Response<Body> {
        self.router
            .clone()
            .oneshot(req)
            .await
            .expect("service call")
    }

    async fn tool(&self, cookie: &str, tool: &str, arguments: Value) -> Value {
        let resp = self
            .send(rpc(
                Method::POST,
                "/mcp",
                Cred::Cookie(cookie),
                None,
                json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": { "name": tool, "arguments": arguments },
                }),
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .state
            .repo
            .list_memories(None)
            .await
            .unwrap()
            .into_iter()
            .map(|m| format!("{}/{}", m.metadata.scope, m.name))
            .collect();
        names.sort();
        names
    }

    async fn seed(&self, name: &str, content: &str) {
        let memory = Memory::new(
            name,
            content,
            MemoryMetadata::new(Scope::Root, vec![], None),
        )
        .unwrap();
        self.state.repo.save_memory(&memory).await.unwrap();
    }

    async fn content(&self, name: &str) -> Option<String> {
        self.state
            .repo
            .read_memory(&MemoryName::new(name).unwrap(), &Scope::Root)
            .await
            .ok()
            .map(|m| m.content)
    }

    fn check_records(&self) -> Vec<AuditRecord> {
        self.sink
            .records
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.point == AuditPoint::Check)
            .cloned()
            .collect()
    }
}

#[derive(Clone, Copy)]
enum Cred<'a> {
    None,
    Cookie(&'a str),
    Bearer(&'a str),
    Both { cookie: &'a str, bearer: &'a str },
}

/// A request to the MCP service with `cred`. One that carries the cookie has
/// the `Origin` a browser on pali's own page sends with it: [`ORIGIN`], and
/// none on a `GET`.
fn rpc(
    method: Method,
    uri: &str,
    cred: Cred<'_>,
    session: Option<&str>,
    body: Value,
) -> Request<Body> {
    let writes = !method.is_safe();
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(http::header::HOST, "localhost")
        .header(http::header::ACCEPT, "application/json, text/event-stream")
        .header(http::header::CONTENT_TYPE, "application/json");
    let (cookie, bearer) = match cred {
        Cred::None => (None, None),
        Cred::Cookie(c) => (Some(c), None),
        Cred::Bearer(b) => (None, Some(b)),
        Cred::Both { cookie, bearer } => (Some(cookie), Some(bearer)),
    };
    if let Some(c) = cookie {
        req = req.header(http::header::COOKIE, format!("{COOKIE}={c}"));
        if writes {
            req = req.header(http::header::ORIGIN, ORIGIN);
        }
    }
    if let Some(b) = bearer {
        req = req.header(http::header::AUTHORIZATION, format!("Bearer {b}"));
    }
    if let Some(s) = session {
        req = req.header("mcp-session-id", s);
    }
    req.body(Body::from(body.to_string())).unwrap()
}

/// `req` with `origin` as its one `Origin`, or with none.
fn from_origin(mut req: Request<Body>, origin: Option<&str>) -> Request<Body> {
    req.headers_mut().remove(http::header::ORIGIN);
    if let Some(origin) = origin {
        req.headers_mut()
            .insert(http::header::ORIGIN, origin.parse().unwrap());
    }
    req
}

/// A call of `remember` that writes the memory `name`.
fn remember(cred: Cred<'_>, name: &str) -> Request<Body> {
    rpc(
        Method::POST,
        "/mcp",
        cred,
        None,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "remember", "arguments": { "name": name, "content": "x" } },
        }),
    )
}

fn initialize() -> Value {
    json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" },
        },
    })
}

fn initialized() -> Value {
    json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
}

/// Opens an MCP session as `cred` and returns its id.
async fn open_session(host: &Host, cred: Cred<'_>) -> String {
    let resp = host
        .send(rpc(Method::POST, "/mcp", cred, None, initialize()))
        .await;
    assert_eq!(resp.status(), StatusCode::OK, "initialize");
    let id = resp
        .headers()
        .get("mcp-session-id")
        .expect("session id")
        .to_str()
        .unwrap()
        .to_owned();
    let ack = host
        .send(rpc(Method::POST, "/mcp", cred, Some(&id), initialized()))
        .await;
    assert_eq!(ack.status(), StatusCode::ACCEPTED, "initialized");
    id
}

// ---------------------------------------------------------------------------
// The guard over the final /mcp subtree
// ---------------------------------------------------------------------------

/// Every route the assembled subtree has (`/mcp` and everything under it,
/// as `nest_service` mounts it), by every method rmcp serves, refuses a
/// request with no principal.
#[tokio::test]
async fn every_mcp_route_refuses_a_request_without_a_principal() {
    let host = configured(Mode::Stateful, false).await;
    for uri in ["/mcp", "/mcp/", "/mcp/anything", "/mcp/a/b"] {
        for method in [Method::GET, Method::POST, Method::DELETE, Method::PUT] {
            let resp = host
                .send(rpc(method.clone(), uri, Cred::None, None, initialize()))
                .await;
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }
    // A session id alone is not a credential.
    let resp = host
        .send(rpc(
            Method::POST,
            "/mcp",
            Cred::None,
            Some("guess"),
            initialized(),
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_login_session_is_admitted() {
    let host = configured(Mode::Stateful, false).await;
    let alice = host.login("alice").await;
    open_session(&host, Cred::Cookie(&alice)).await;
}

#[tokio::test]
async fn an_unknown_or_expired_session_cookie_is_refused() {
    let host = configured(Mode::Stateful, false).await;
    host.sessions
        .save(
            SessionRecord {
                digest: SessionDigest::of(&SessionId::new("stale")),
                subject: SubjectId::new("alice"),
                issuer: IssuerId::new(&host.issuer),
                expires_at: SystemTime::now() - Duration::from_secs(1),
                auth_time: None,
            },
            SystemTime::now(),
        )
        .await
        .unwrap();
    for cookie in ["stale", "never-issued"] {
        let resp = host
            .send(rpc(
                Method::POST,
                "/mcp",
                Cred::Cookie(cookie),
                None,
                initialize(),
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{cookie}");
    }
}

#[tokio::test]
async fn routes_outside_the_subtree_stay_public() {
    let host = configured(Mode::Stateful, false).await;
    let resp = host
        .send(Request::get("/healthz").body(Body::empty()).unwrap())
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = host
        .send(Request::get("/auth/login").body(Body::empty()).unwrap())
        .await;
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "janiform's routes at the auth base"
    );
}

// ---------------------------------------------------------------------------
// Token purpose
// ---------------------------------------------------------------------------

/// The token-purpose pair: from the same issuer and key, the access token
/// is admitted and the ID token is refused.
#[tokio::test]
async fn an_access_token_is_admitted_and_an_id_token_refused() {
    let host = configured(Mode::Stateful, false).await;
    open_session(&host, Cred::Bearer(&host.access_token("alice"))).await;
    let resp = host
        .send(rpc(
            Method::POST,
            "/mcp",
            Cred::Bearer(&host.id_token("alice")),
            None,
            initialize(),
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        resp.headers().get(http::header::WWW_AUTHENTICATE).unwrap(),
        "Bearer resource_metadata=\"https://pali.example/.well-known/oauth-protected-resource/mcp\", \
         error=\"invalid_token\""
    );
}

/// A request is judged on its bearer alone: a refused token is not rescued
/// by a valid session cookie riding along.
#[tokio::test]
async fn an_invalid_bearer_does_not_fall_back_to_the_cookie() {
    let host = configured(Mode::Stateful, false).await;
    let alice = host.login("alice").await;
    for bearer in [host.id_token("alice"), "not-a-jwt".to_string()] {
        let resp = host
            .send(rpc(
                Method::POST,
                "/mcp",
                Cred::Both {
                    cookie: &alice,
                    bearer: &bearer,
                },
                None,
                initialize(),
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    let basic = Request::post("/mcp")
        .header(http::header::HOST, "localhost")
        .header(http::header::COOKIE, format!("{COOKIE}={alice}"))
        .header(http::header::ORIGIN, ORIGIN)
        .header(http::header::AUTHORIZATION, "Basic YWxpY2U6cHc=")
        .body(Body::from(initialize().to_string()))
        .unwrap();
    assert_eq!(host.send(basic).await.status(), StatusCode::UNAUTHORIZED);
}

/// Two `Authorization` headers are ambiguous: even two copies of a valid
/// token are refused, and the cookie beside them is not read.
#[tokio::test]
async fn a_duplicated_authorization_header_is_refused() {
    let host = configured(Mode::Stateful, false).await;
    let alice = host.login("alice").await;
    let token = host.access_token("alice");
    let mut req = rpc(
        Method::POST,
        "/mcp",
        Cred::Both {
            cookie: &alice,
            bearer: &token,
        },
        None,
        initialize(),
    );
    let copy = req.headers()[http::header::AUTHORIZATION].clone();
    req.headers_mut().append(http::header::AUTHORIZATION, copy);
    assert_eq!(host.send(req).await.status(), StatusCode::UNAUTHORIZED);
}

/// Only the `Bearer` scheme carries an access token: a valid token under
/// any other scheme is refused, not verified as if it were a bearer.
#[tokio::test]
async fn a_valid_token_under_another_scheme_is_refused() {
    let host = configured(Mode::Stateful, false).await;
    let token = host.access_token("alice");
    for scheme in ["Basic", "Token", "DPoP", "Bearerx"] {
        let req = Request::post("/mcp")
            .header(http::header::HOST, "localhost")
            .header(http::header::ACCEPT, "application/json, text/event-stream")
            .header(http::header::CONTENT_TYPE, "application/json")
            .header(http::header::AUTHORIZATION, format!("{scheme} {token}"))
            .body(Body::from(initialize().to_string()))
            .unwrap();
        assert_eq!(
            host.send(req).await.status(),
            StatusCode::UNAUTHORIZED,
            "{scheme}"
        );
    }
    // The scheme name is case-insensitive (RFC 9110 §11.1).
    let req = Request::post("/mcp")
        .header(http::header::HOST, "localhost")
        .header(http::header::ACCEPT, "application/json, text/event-stream")
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(http::header::AUTHORIZATION, format!("bearer {token}"))
        .body(Body::from(initialize().to_string()))
        .unwrap();
    assert_eq!(host.send(req).await.status(), StatusCode::OK);
}

/// A valid bearer decides alone too: beside Alice's valid session cookie,
/// Bob's access token makes the request Bob's, and Alice's principal is
/// dropped. Shown through the session binding: the session the mixed
/// request opens is Bob's, not Alice's.
#[tokio::test]
async fn a_valid_bearer_wins_over_a_valid_cookie() {
    let host = configured(Mode::Stateful, false).await;
    let alice = host.login("alice").await;
    let bob_token = host.access_token("bob");
    let session = open_session(
        &host,
        Cred::Both {
            cookie: &alice,
            bearer: &bob_token,
        },
    )
    .await;

    let as_alice = host
        .send(rpc(
            Method::POST,
            "/mcp",
            Cred::Cookie(&alice),
            Some(&session),
            initialized(),
        ))
        .await;
    assert_eq!(
        as_alice.status(),
        StatusCode::NOT_FOUND,
        "the session is not Alice's"
    );
    let as_bob = host
        .send(rpc(
            Method::POST,
            "/mcp",
            Cred::Bearer(&bob_token),
            Some(&session),
            initialized(),
        ))
        .await;
    assert_eq!(
        as_bob.status(),
        StatusCode::ACCEPTED,
        "the session is Bob's"
    );
}

/// The same through the audit record of a write: the mixed request is
/// checked as Bob.
#[tokio::test]
async fn a_write_with_bob_bearer_and_alice_cookie_is_bobs() {
    let host = configured(Mode::StatelessJson, false).await;
    let alice = host.login("alice").await;
    let resp = host
        .send(rpc(
            Method::POST,
            "/mcp",
            Cred::Both {
                cookie: &alice,
                bearer: &host.access_token("bob"),
            },
            None,
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": "remember", "arguments": { "name": "m", "content": "x" } },
            }),
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let records = host.check_records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].subject.as_ref().unwrap().as_str(), "bob");
}

// ---------------------------------------------------------------------------
// Cookie writes and their Origin
// ---------------------------------------------------------------------------

/// A live session cookie is not enough for a write: with no `Origin` it is
/// 403, has no effect, and is one line at `warn` without the cookie. The
/// control is the same request from pali's own origin.
#[tokio::test]
async fn a_cookie_write_without_an_origin_is_refused() {
    let host = configured(Mode::StatelessJson, false).await;
    let alice = host.login("alice").await;
    let write = || remember(Cred::Cookie(&alice), "m");

    let log = Log::start();
    let refused = host.send(from_origin(write(), None)).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let warnings = log.warnings();
    assert_eq!(warnings.len(), 1, "{}", log.text());
    for field in [
        "pali::access",
        "status=403",
        "reason=\"write by session cookie has no Origin\"",
        "subject=\"alice\"",
    ] {
        assert!(warnings[0].contains(field), "{field} in {}", warnings[0]);
    }
    assert!(!log.text().contains(&alice), "{}", log.text());
    assert_eq!(host.content("m").await, None);
    assert!(host.check_records().is_empty(), "refused before the check");

    let admitted = host.send(from_origin(write(), Some(ORIGIN))).await;
    assert_eq!(admitted.status(), StatusCode::OK);
    assert_eq!(host.content("m").await.as_deref(), Some("x"));
}

#[tokio::test]
async fn a_cookie_delete_without_an_origin_does_not_end_the_session() {
    let host = configured(Mode::Stateful, false).await;
    let alice = host.login("alice").await;
    let session = open_session(&host, Cred::Cookie(&alice)).await;
    let as_alice = |method, body| rpc(method, "/mcp", Cred::Cookie(&alice), Some(&session), body);
    let refused = host
        .send(from_origin(as_alice(Method::DELETE, json!({})), None))
        .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let still = host.send(as_alice(Method::POST, initialized())).await;
    assert_eq!(still.status(), StatusCode::ACCEPTED);
}

/// A cookie is not read on a request from another origin, a sibling domain,
/// another scheme or port, and `null` among them: the caller is no one, so
/// 401 with the challenge for a missing credential.
#[tokio::test]
async fn a_cookie_write_from_another_origin_is_unauthenticated() {
    let host = configured(Mode::StatelessJson, false).await;
    let alice = host.login("alice").await;
    for origin in [
        "https://other.example",
        "https://blog.pali.example",
        "http://pali.example",
        "https://pali.example:8443",
        "null",
    ] {
        let write = remember(Cred::Cookie(&alice), "m");
        let refused = host.send(from_origin(write, Some(origin))).await;
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED, "{origin}");
        assert_eq!(
            refused.headers()[http::header::WWW_AUTHENTICATE],
            "Bearer resource_metadata=\"https://pali.example/.well-known/oauth-protected-resource/mcp\"",
            "{origin}"
        );
        assert_eq!(host.content("m").await, None, "{origin}");
    }
}

/// A browser sends no `Origin` on an ordinary `GET`, so the event stream of
/// the caller's session opens without one.
#[tokio::test]
async fn a_cookie_get_without_an_origin_is_admitted() {
    let host = configured(Mode::Stateful, false).await;
    let alice = host.login("alice").await;
    let session = open_session(&host, Cred::Cookie(&alice)).await;
    let get = rpc(
        Method::GET,
        "/mcp",
        Cred::Cookie(&alice),
        Some(&session),
        json!({}),
    );
    assert!(!get.headers().contains_key(http::header::ORIGIN));
    let resp = host.send(get).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()[http::header::CONTENT_TYPE],
        "text/event-stream"
    );
}

#[tokio::test]
async fn a_bearer_write_needs_no_origin() {
    let host = configured(Mode::StatelessJson, false).await;
    let token = host.access_token("alice");
    let write = remember(Cred::Bearer(&token), "m");
    assert!(!write.headers().contains_key(http::header::ORIGIN));
    assert_eq!(host.send(write).await.status(), StatusCode::OK);
    assert_eq!(host.content("m").await.as_deref(), Some("x"));
}

// ---------------------------------------------------------------------------
// Protected resource metadata
// ---------------------------------------------------------------------------

/// A client with no credential reads, at the URL its refusal names, which
/// provider to get a token from and for which audience.
#[tokio::test]
async fn the_metadata_the_challenge_names_is_served_to_anyone() {
    let host = configured(Mode::Stateful, false).await;
    let refused = host
        .send(rpc(Method::POST, "/mcp", Cred::None, None, initialize()))
        .await;
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    let challenge = refused.headers()[http::header::WWW_AUTHENTICATE]
        .to_str()
        .unwrap();
    let path = challenge
        .strip_prefix("Bearer resource_metadata=\"")
        .and_then(|rest| rest.strip_suffix('"'))
        .and_then(|url| url.strip_prefix(ORIGIN))
        .unwrap_or_else(|| panic!("{challenge}"));

    let resp = host
        .send(Request::get(path).body(Body::empty()).unwrap())
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let document: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(document["resource"], AUDIENCE);
    assert_eq!(document["authorization_servers"], json!([host.issuer]));
}

// ---------------------------------------------------------------------------
// MCP sessions bound to their caller
// ---------------------------------------------------------------------------

#[tokio::test]
async fn another_caller_cannot_use_or_end_a_session() {
    let host = configured(Mode::Stateful, false).await;
    let alice = host.login("alice").await;
    let bob = host.login("bob").await;
    let session = open_session(&host, Cred::Cookie(&alice)).await;

    let used = host
        .send(rpc(
            Method::POST,
            "/mcp",
            Cred::Cookie(&bob),
            Some(&session),
            initialized(),
        ))
        .await;
    assert_eq!(used.status(), StatusCode::NOT_FOUND);
    let ended = host
        .send(rpc(
            Method::DELETE,
            "/mcp",
            Cred::Cookie(&bob),
            Some(&session),
            json!({}),
        ))
        .await;
    assert_eq!(ended.status(), StatusCode::NOT_FOUND);
    let by_token = host
        .send(rpc(
            Method::POST,
            "/mcp",
            Cred::Bearer(&host.access_token("bob")),
            Some(&session),
            initialized(),
        ))
        .await;
    assert_eq!(by_token.status(), StatusCode::NOT_FOUND);

    // Alice's session survived Bob's attempts.
    let still = host
        .send(rpc(
            Method::POST,
            "/mcp",
            Cred::Cookie(&alice),
            Some(&session),
            initialized(),
        ))
        .await;
    assert_eq!(still.status(), StatusCode::ACCEPTED);
}

/// A login vouched for by a provider other than the configured one is no
/// caller here: janiform attaches no principal for it, so the guard refuses
/// it before the session binding is asked. That the binding itself tells the
/// two issuers apart is shown in `src/access/binding.rs`, over handles
/// configured for each.
#[tokio::test]
async fn the_same_subject_from_another_issuer_cannot_use_a_session() {
    let host = configured(Mode::Stateful, false).await;
    let alice = host.login("alice").await;
    let other_alice = host.login_at("https://other.example", "alice").await;
    let session = open_session(&host, Cred::Cookie(&alice)).await;
    let used = host
        .send(rpc(
            Method::POST,
            "/mcp",
            Cred::Cookie(&other_alice),
            Some(&session),
            initialized(),
        ))
        .await;
    assert_eq!(used.status(), StatusCode::UNAUTHORIZED);
}

/// The binding is to the caller, not the credential: Alice's access token
/// reaches the session her login opened.
#[tokio::test]
async fn the_same_caller_reaches_its_session_by_either_credential() {
    let host = configured(Mode::Stateful, false).await;
    let alice = host.login("alice").await;
    let session = open_session(&host, Cred::Cookie(&alice)).await;
    let resp = host
        .send(rpc(
            Method::POST,
            "/mcp",
            Cred::Bearer(&host.access_token("alice")),
            Some(&session),
            initialized(),
        ))
        .await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn an_ended_session_is_unbound() {
    let host = configured(Mode::Stateful, false).await;
    let alice = host.login("alice").await;
    let session = open_session(&host, Cred::Cookie(&alice)).await;
    let ended = host
        .send(rpc(
            Method::DELETE,
            "/mcp",
            Cred::Cookie(&alice),
            Some(&session),
            json!({}),
        ))
        .await;
    assert!(ended.status().is_success(), "{}", ended.status());
    let after = host
        .send(rpc(
            Method::POST,
            "/mcp",
            Cred::Cookie(&alice),
            Some(&session),
            initialized(),
        ))
        .await;
    assert_eq!(after.status(), StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------
// Refusals in the log
// ---------------------------------------------------------------------------

/// What the current thread logs under the filter `main` sets when `RUST_LOG`
/// is unset, from [`Log::start`] until it is dropped.
struct Log {
    output: Arc<Mutex<Vec<u8>>>,
    _guard: tracing::subscriber::DefaultGuard,
}

struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn start() -> Self {
        use tracing_subscriber::layer::SubscriberExt as _;
        // Without a global default, a test on another thread that reaches an
        // event first can have it cached as disabled for this one too.
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
        let output = Arc::new(Mutex::new(Vec::new()));
        let writer = Arc::clone(&output);
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new("pali=info,warn"))
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(move || LogWriter(Arc::clone(&writer))),
            );
        Self {
            output,
            _guard: tracing::subscriber::set_default(subscriber),
        }
    }

    fn text(&self) -> String {
        String::from_utf8(self.output.lock().unwrap().clone()).unwrap()
    }

    /// The lines at `warn`, from any crate.
    fn warnings(&self) -> Vec<String> {
        self.text()
            .lines()
            .filter(|l| l.contains(" WARN "))
            .map(str::to_owned)
            .collect()
    }
}

/// A request to `/mcp` whose `Authorization` header is `value`.
fn authorized_as(value: &str) -> Request<Body> {
    let mut req = rpc(Method::POST, "/mcp", Cred::None, None, initialize());
    req.headers_mut()
        .insert(http::header::AUTHORIZATION, value.parse().unwrap());
    req
}

/// Each request the guard refuses, whatever it carried, is one line at
/// `warn` that says why and does not repeat the credential. Red if the only
/// record of a refusal is janiform's `debug` event.
#[tokio::test]
async fn each_request_without_a_principal_is_logged_once_at_warn() {
    let host = configured(Mode::Stateful, false).await;
    let id_token = host.id_token("alice");
    let access_token = host.access_token("alice");
    let cookie = "never-issued";
    let live_cookie = host.login("alice").await;
    let cases = [
        (
            authorized_as(&format!("Bearer {id_token}")),
            "bearer token refused",
            Some(id_token.as_str()),
        ),
        (
            authorized_as(&format!("Basic {access_token}")),
            "Authorization header is not one bearer token",
            Some(access_token.as_str()),
        ),
        (
            rpc(
                Method::POST,
                "/mcp",
                Cred::Cookie(cookie),
                None,
                initialize(),
            ),
            "session cookie refused",
            Some(cookie),
        ),
        (
            from_origin(
                rpc(
                    Method::POST,
                    "/mcp",
                    Cred::Cookie(&live_cookie),
                    None,
                    initialize(),
                ),
                Some("https://other.example"),
            ),
            "session cookie not read: Origin is not pali's own",
            Some(live_cookie.as_str()),
        ),
        (
            rpc(
                Method::POST,
                "/mcp",
                Cred::Both {
                    cookie: &live_cookie,
                    bearer: "two words",
                },
                None,
                initialize(),
            ),
            "Authorization header is not one bearer token",
            Some(live_cookie.as_str()),
        ),
        (
            rpc(Method::POST, "/mcp", Cred::None, None, initialize()),
            "no credential",
            None,
        ),
    ];
    for (req, reason, secret) in cases {
        let log = Log::start();
        let status = host.send(req).await.status();
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{reason}");
        let warnings = log.warnings();
        assert_eq!(warnings.len(), 1, "{reason}: {}", log.text());
        for field in [
            "pali::access",
            "status=401",
            &format!("reason=\"{reason}\""),
        ] {
            assert!(warnings[0].contains(field), "{field} in {}", warnings[0]);
        }
        if let Some(secret) = secret {
            assert!(!log.text().contains(secret), "{reason}: {}", log.text());
        }
    }
}

/// A refusal is logged each time, not only the first.
#[tokio::test]
async fn two_refusals_in_a_row_are_two_lines() {
    let host = configured(Mode::Stateful, false).await;
    let token = host.id_token("alice");
    let log = Log::start();
    for _ in 0..2 {
        let resp = host.send(authorized_as(&format!("Bearer {token}"))).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(log.warnings().len(), 2, "{}", log.text());
}

/// A session id that is not the caller's is one line at `warn`, naming the
/// caller and whether the session is someone else's. The caller cannot tell
/// the two apart: both answers are 404.
#[tokio::test]
async fn a_session_that_is_not_the_callers_is_logged_once_at_warn() {
    let host = configured(Mode::Stateful, false).await;
    let alice = host.login("alice").await;
    let bob = host.login("bob").await;
    let session = open_session(&host, Cred::Cookie(&alice)).await;
    for (id, reason) in [
        (session.as_str(), "session is bound to another caller"),
        ("no-such-session", "session is not bound"),
    ] {
        let log = Log::start();
        let resp = host
            .send(rpc(
                Method::POST,
                "/mcp",
                Cred::Cookie(&bob),
                Some(id),
                initialized(),
            ))
            .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{reason}");
        let warnings = log.warnings();
        assert_eq!(warnings.len(), 1, "{reason}: {}", log.text());
        for field in [
            "pali::access",
            "status=404",
            "subject=\"bob\"",
            &format!("reason=\"{reason}\""),
        ] {
            assert!(warnings[0].contains(field), "{field} in {}", warnings[0]);
        }
        for secret in [id, bob.as_str()] {
            assert!(!log.text().contains(secret), "{reason}: {}", log.text());
        }
    }
}

/// Two session ids on one request are refused before either is looked up,
/// and that is logged too.
#[tokio::test]
async fn a_duplicated_session_id_is_logged_once_at_warn() {
    let host = configured(Mode::Stateful, false).await;
    let alice = host.login("alice").await;
    let session = open_session(&host, Cred::Cookie(&alice)).await;
    let mut req = rpc(
        Method::POST,
        "/mcp",
        Cred::Cookie(&alice),
        Some(&session),
        initialized(),
    );
    let copy = req.headers()["mcp-session-id"].clone();
    req.headers_mut().append("mcp-session-id", copy);
    let log = Log::start();
    assert_eq!(host.send(req).await.status(), StatusCode::BAD_REQUEST);
    let warnings = log.warnings();
    assert_eq!(warnings.len(), 1, "{}", log.text());
    assert!(
        warnings[0].contains("reason=\"more than one session id\""),
        "{}",
        warnings[0]
    );
}

/// An admitted request, by either credential, logs no refusal and not its
/// credential.
#[tokio::test]
async fn an_accepted_request_logs_no_refusal() {
    let host = configured(Mode::Stateful, false).await;
    let alice = host.login("alice").await;
    let token = host.access_token("alice");
    let log = Log::start();
    open_session(&host, Cred::Cookie(&alice)).await;
    open_session(&host, Cred::Bearer(&token)).await;
    let text = log.text();
    assert!(text.contains("session created"), "the log is on: {text}");
    assert!(
        !log.warnings().iter().any(|l| l.contains("pali::access")),
        "{text}"
    );
    for secret in [&alice, &token] {
        assert!(!text.contains(secret.as_str()), "{text}");
    }
}

// ---------------------------------------------------------------------------
// Audit fails closed
// ---------------------------------------------------------------------------

fn tool_error(response: &Value) -> Option<String> {
    if let Some(error) = response.get("error") {
        return Some(error["message"].as_str().unwrap_or_default().to_owned());
    }
    (response["result"]["isError"] == true).then(|| {
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    })
}

/// The control: with an acknowledging sink, a write lands and its check is
/// audited under the caller's identity.
#[tokio::test]
async fn an_audited_write_takes_effect() {
    let host = configured(Mode::StatelessJson, false).await;
    let alice = host.login("alice").await;
    let resp = host
        .tool(
            &alice,
            "remember",
            json!({ "name": "kept", "content": "hello" }),
        )
        .await;
    assert_eq!(tool_error(&resp), None, "{resp}");
    assert_eq!(host.content("kept").await.as_deref(), Some("hello"));
    let records = host.check_records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].subject.as_ref().unwrap().as_str(), "alice");
    assert_eq!(records[0].action.as_ref().unwrap().name(), "remember");
}

/// Each memory-writing tool is checked, and audited, as its own action,
/// not as some one action for every write.
#[tokio::test]
async fn each_write_is_audited_as_its_own_action() {
    let host = configured(Mode::StatelessJson, false).await;
    let alice = host.login("alice").await;
    host.seed("existing", "original").await;
    let calls = [
        ("remember", json!({ "name": "new-one", "content": "x" })),
        ("note", json!({ "name": "new-two", "content": "x" })),
        ("edit", json!({ "name": "existing", "content": "changed" })),
        (
            "move",
            json!({ "name": "existing", "to_scope": "elsewhere" }),
        ),
        ("forget", json!({ "name": "new-one" })),
    ];
    for (tool, args) in &calls {
        let resp = host.tool(&alice, tool, args.clone()).await;
        assert_eq!(tool_error(&resp), None, "{tool}: {resp}");
    }
    let actions: Vec<String> = host
        .check_records()
        .iter()
        .map(|r| r.action.as_ref().unwrap().name().to_owned())
        .collect();
    let tools: Vec<&str> = calls.iter().map(|(tool, _)| *tool).collect();
    assert_eq!(actions, tools);
}

/// The acceptance case: when the sink refuses the record, no write takes
/// effect, for every memory-writing tool.
#[tokio::test]
async fn no_write_takes_effect_when_the_sink_refuses() {
    let host = configured(Mode::StatelessJson, true).await;
    let alice = host.login("alice").await;
    host.seed("existing", "original").await;
    let before = host.names().await;
    let head = host.state.repo.head_sha().await;

    let calls = [
        ("remember", json!({ "name": "new-one", "content": "x" })),
        ("note", json!({ "name": "new-two", "content": "x" })),
        ("edit", json!({ "name": "existing", "content": "changed" })),
        (
            "move",
            json!({ "name": "existing", "to_scope": "elsewhere" }),
        ),
        ("forget", json!({ "name": "existing" })),
    ];
    for (tool, args) in calls {
        let resp = host.tool(&alice, tool, args).await;
        let error = tool_error(&resp).unwrap_or_else(|| panic!("{tool} was not refused: {resp}"));
        assert!(error.contains("not acknowledged"), "{tool}: {error}");
    }

    assert_eq!(host.names().await, before);
    assert_eq!(host.content("existing").await.as_deref(), Some("original"));
    assert_eq!(host.state.repo.head_sha().await, head, "no commit was made");
    assert_eq!(host.check_records().len(), 5, "each write was checked once");
}

/// Reads are authenticated but not checked in this increment, so a
/// refusing sink does not stop them.
#[tokio::test]
async fn reads_do_not_go_through_the_write_check() {
    let host = configured(Mode::StatelessJson, true).await;
    let alice = host.login("alice").await;
    host.seed("existing", "original").await;
    let resp = host
        .tool(&alice, "read", json!({ "name": "existing" }))
        .await;
    assert_eq!(tool_error(&resp), None, "{resp}");
    assert!(host.check_records().is_empty());
}

/// Under the plane, a caller's access token is never passed on to sibling
/// stores, so a straddled read is refused (until #381 removes straddled
/// reads altogether).
#[tokio::test]
async fn a_straddled_read_is_refused_under_the_plane() {
    let host = configured(Mode::StatelessJson, false).await;
    let alice = host.login("alice").await;
    host.seed("existing", "original").await;
    let resp = host
        .tool(
            &alice,
            "read",
            json!({ "name": "existing", "straddle": true }),
        )
        .await;
    let error = tool_error(&resp).unwrap_or_else(|| panic!("not refused: {resp}"));
    assert!(error.contains("straddled reads"), "{error}");
}

// ---------------------------------------------------------------------------
// Settings janiform refuses
// ---------------------------------------------------------------------------

/// janiform names a resource by URL, so an audience that is not one stops
/// startup, naming the setting, rather than refusing every token later.
#[tokio::test]
async fn an_audience_that_is_not_a_url_is_refused() {
    let issuer = provider().await;
    let jf = Janiform::new(
        Config {
            provider: ProviderConfig::new(&issuer, CLIENT_ID, REDIRECT_URL),
            session_ttl: Duration::from_secs(3600),
        },
        Arc::new(MemorySessionStore::default()),
        required_audit(Arc::new(Sink::default())),
    )
    .unwrap();
    match AuthPlane::new(jf, axum::Router::new(), &settings(&issuer, "pali"), 10).await {
        Err(AuthPlaneError::Settings(msg)) => {
            assert!(msg.contains("PALI_ACCESS_TOKEN_AUDIENCE"), "{msg}");
        }
        Err(other) => panic!("expected a settings error, got {other:?}"),
        Ok(_) => panic!("the audience was accepted"),
    }
}

// ---------------------------------------------------------------------------
// Unconfigured: as before
// ---------------------------------------------------------------------------

/// Without the plane, `/mcp` is served to a request with no credential,
/// and a bearer header is not looked at.
#[tokio::test]
async fn unconfigured_mcp_is_served_without_credentials() {
    let tmp = tempfile::tempdir().unwrap();
    let state = state(&tmp);
    let router = serve(&state, None, Mode::Stateful);
    for cred in [Cred::None, Cred::Bearer("anything")] {
        let resp = router
            .clone()
            .oneshot(rpc(Method::POST, "/mcp", cred, None, initialize()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}
