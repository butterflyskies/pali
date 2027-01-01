//! `pali serve` assembles the auth plane itself.
//!
//! The other auth plane tests build their own router and MCP server
//! factory; these run the real binary, configured with
//! `PALI_AUTH_PLANE=janiform`, against an OpenID Connect stub the test
//! serves on 127.0.0.1: a discovery document and a key set holding one RSA
//! key, with which the test signs its own RFC 9068 (`typ` `at+jwt`, RS256)
//! access tokens. No network and no external issuer is needed. Like every
//! test that runs `pali serve` past startup, they load the embedding model
//! (from the Hugging Face cache, or downloaded on first run).
//!
//! The audit is observed from outside the process: the default sink emits
//! each record as an event on target `pali::audit`, which `pali serve`
//! writes to stderr.
//!
//! Regressions that turn this red: `main` not giving the plane to the
//! MCP server factory (writes then run unchecked and unaudited) or not to
//! the router (`/mcp` then open), the production audit sink refusing what it
//! should acknowledge, or acknowledging a record its subscriber would drop.

#[path = "common/subprocess.rs"]
mod subprocess_support;

use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use rsa::pkcs1v15::SigningKey;
use rsa::signature::{SignatureEncoding as _, Signer as _};
use rsa::traits::PublicKeyParts as _;
use rsa::RsaPrivateKey;
use serde_json::{json, Value};
use sha2::Sha256;
use tokio::io::{AsyncBufReadExt as _, BufReader};

const CLIENT_ID: &str = "pali-login";
const AUDIENCE: &str = "https://pali.example/mcp";
const KID: &str = "stub-rsa-1";

// ---------------------------------------------------------------------------
// The OpenID Connect stub
// ---------------------------------------------------------------------------

/// A provider on 127.0.0.1 that serves discovery and its key set, and the
/// key it signs with.
struct Issuer {
    url: String,
    key: SigningKey<Sha256>,
}

fn b64_json(value: &Value) -> String {
    URL_SAFE_NO_PAD.encode(value.to_string())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

async fn stub_issuer() -> Issuer {
    let key = RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).expect("RSA key");
    let public = key.to_public_key();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the stub");
    let url = format!("http://{}", listener.local_addr().unwrap());
    // What janiform needs for login as well as for bearer tokens: a token
    // endpoint and PKCE S256, besides the key set.
    let discovery = json!({
        "issuer": url,
        "authorization_endpoint": format!("{url}/authorize"),
        "token_endpoint": format!("{url}/token"),
        "jwks_uri": format!("{url}/jwks"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["RS256"],
        "code_challenge_methods_supported": ["S256"],
    });
    let jwks = json!({ "keys": [{
        "kty": "RSA", "use": "sig", "alg": "RS256", "kid": KID,
        "n": URL_SAFE_NO_PAD.encode(public.n().to_bytes_be()),
        "e": URL_SAFE_NO_PAD.encode(public.e().to_bytes_be()),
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
    Issuer {
        url,
        key: SigningKey::<Sha256>::new(key),
    }
}

impl Issuer {
    /// An RFC 9068 access token for `subject`, issued for pali.
    fn access_token(&self, subject: &str) -> String {
        self.access_token_for(subject, AUDIENCE)
    }

    /// The same token, issued for `audience`.
    fn access_token_for(&self, subject: &str, audience: &str) -> String {
        let header = json!({ "alg": "RS256", "typ": "at+jwt", "kid": KID });
        let claims = json!({
            "iss": self.url, "aud": audience, "sub": subject, "client_id": "seat",
            "iat": now(), "exp": now() + 600, "jti": format!("jti-{subject}"),
        });
        let input = format!("{}.{}", b64_json(&header), b64_json(&claims));
        let signature = self.key.sign(input.as_bytes());
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature.to_bytes()))
    }
}

// ---------------------------------------------------------------------------
// pali serve
// ---------------------------------------------------------------------------

struct Served {
    _child: tokio::process::Child,
    _repo: tempfile::TempDir,
    base: String,
    stderr: Arc<Mutex<String>>,
    http: reqwest::Client,
}

/// Starts `pali serve` with the plane configured against `issuer` and
/// `rust_log` as its filter (`None` leaves `RUST_LOG` unset), and waits until
/// it answers `/healthz`.
async fn serve(issuer: &Issuer, rust_log: Option<&str>) -> Served {
    let repo = tempfile::tempdir().expect("tempdir");
    let port = portpicker::pick_unused_port().expect("no free port");
    let mut command = subprocess_support::pali_command();
    command
        .args([
            "serve",
            "--repo-path",
            repo.path().to_str().expect("utf8 temp path"),
        ])
        .env("PALI_BIND", format!("127.0.0.1:{port}"))
        .env("PALI_CONFIG", "")
        .env("PALI_AUTH_PLANE", "janiform")
        .env("PALI_OIDC_ISSUER", &issuer.url)
        .env("PALI_OIDC_CLIENT_ID", CLIENT_ID)
        .env(
            "PALI_OIDC_REDIRECT_URL",
            "https://pali.example/auth/callback",
        )
        .env("PALI_ACCESS_TOKEN_PROFILE", "rfc9068")
        .env("PALI_ACCESS_TOKEN_AUDIENCE", AUDIENCE)
        .env_remove("RUST_LOG")
        .envs(rust_log.map(|filter| ("RUST_LOG", filter)))
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().expect("failed to run pali serve");
    let pipe = child.stderr.take().expect("piped stderr");
    let stderr = Arc::new(Mutex::new(String::new()));
    {
        let stderr = Arc::clone(&stderr);
        tokio::spawn(async move {
            let mut lines = BufReader::new(pipe).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut log = stderr.lock().unwrap();
                log.push_str(&line);
                log.push('\n');
            }
        });
    }
    let base = format!("http://127.0.0.1:{port}");
    let http = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if let Some(status) = child.try_wait().expect("child status") {
            panic!("pali serve exited ({status}): {}", stderr.lock().unwrap());
        }
        let up = http
            .get(format!("{base}/healthz"))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if up {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "pali serve did not come up: {}",
            stderr.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Served {
        _child: child,
        _repo: repo,
        base,
        stderr,
        http,
    }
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

impl Served {
    async fn post(
        &self,
        bearer: Option<&str>,
        session: Option<&str>,
        body: Value,
    ) -> reqwest::Response {
        let mut req = self
            .http
            .post(format!("{}/mcp", self.base))
            .header(http::header::ACCEPT, "application/json, text/event-stream")
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(body.to_string());
        if let Some(bearer) = bearer {
            req = req.bearer_auth(bearer);
        }
        if let Some(session) = session {
            req = req.header("mcp-session-id", session);
        }
        req.send().await.expect("request to pali serve")
    }

    /// Opens an MCP session with `bearer`; returns its id.
    async fn open_session(&self, bearer: &str) -> String {
        let resp = self.post(Some(bearer), None, initialize()).await;
        assert_eq!(resp.status(), 200, "initialize: {}", self.log());
        let id = resp
            .headers()
            .get("mcp-session-id")
            .expect("session id")
            .to_str()
            .unwrap()
            .to_owned();
        response(resp, 1).await;
        let ack = self
            .post(
                Some(bearer),
                Some(&id),
                json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            )
            .await;
        assert_eq!(ack.status(), 202, "initialized");
        id
    }

    /// Calls `tool` in `session` with `bearer`; returns the JSON-RPC
    /// response.
    async fn tool(&self, bearer: &str, session: &str, tool: &str, arguments: Value) -> Value {
        let resp = self
            .post(
                Some(bearer),
                Some(session),
                json!({
                    "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": { "name": tool, "arguments": arguments },
                }),
            )
            .await;
        assert_eq!(resp.status(), 200, "tools/call");
        response(resp, 2).await
    }

    fn log(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    /// The `pali::audit` lines for checks, once at least `n` are there or
    /// a few seconds have passed.
    async fn check_records(&self, n: usize) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let lines: Vec<String> = self
                .log()
                .lines()
                .filter(|l| {
                    l.contains("pali::audit")
                        && l.contains("audit record")
                        && l.contains("point=Check")
                })
                .map(str::to_owned)
                .collect();
            if lines.len() >= n || Instant::now() >= deadline {
                return lines;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// The JSON-RPC response with `id` in `resp`'s body, which rmcp sends as
/// JSON or as server-sent events.
async fn response(mut resp: reqwest::Response, id: u64) -> Value {
    let mut body = String::new();
    loop {
        let chunk = tokio::time::timeout(Duration::from_secs(60), resp.chunk())
            .await
            .expect("response within a minute")
            .expect("response body");
        if let Some(chunk) = &chunk {
            body.push_str(&String::from_utf8_lossy(chunk));
        }
        let found = body
            .lines()
            .map(|l| l.strip_prefix("data:").unwrap_or(l).trim())
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|v| v["id"] == id);
        if let Some(found) = found {
            return found;
        }
        assert!(chunk.is_some(), "no response {id} in: {body}");
    }
}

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

// ---------------------------------------------------------------------------
// The cases
// ---------------------------------------------------------------------------

/// Configured, `pali serve` refuses `/mcp` without a credential, admits a
/// valid RS256 access token, and runs a write only after the audit record
/// of its check, naming the caller and the tool, reached the log.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pali_serve_refuses_no_credential_and_audits_a_bearer_write() {
    let issuer = stub_issuer().await;
    let served = serve(&issuer, Some("pali=info,warn")).await;

    let refused = served.post(None, None, initialize()).await;
    assert_eq!(refused.status(), 401, "/mcp without a credential");

    let token = issuer.access_token("alice");
    let session = served.open_session(&token).await;
    let resp = served
        .tool(
            &token,
            &session,
            "remember",
            json!({ "name": "audited", "content": "hello" }),
        )
        .await;
    assert_eq!(tool_error(&resp), None, "{resp}\n{}", served.log());

    let records = served.check_records(1).await;
    assert_eq!(records.len(), 1, "one check audited: {}", served.log());
    let record = &records[0];
    for field in [
        "action=\"remember\"".to_owned(),
        "subject=\"alice\"".to_owned(),
        format!("issuer=\"{}\"", issuer.url),
        "decision=Some(Allow)".to_owned(),
    ] {
        assert!(record.contains(&field), "{field} in {record}");
    }

    let read = served
        .tool(&token, &session, "read", json!({ "name": "audited" }))
        .await;
    assert_eq!(tool_error(&read), None, "{read}");
    assert!(
        read.to_string().contains("hello"),
        "the write landed: {read}"
    );
}

/// A token of the same issuer, for the same subject and signed with the same
/// key, is refused when it was issued for another resource. The control
/// differs from it in `aud` alone, and is admitted by the same server both
/// before the refusals, when the issuer's keys are then known, and after.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pali_serve_refuses_a_token_for_another_audience() {
    let issuer = stub_issuer().await;
    let served = serve(&issuer, Some("pali=info,warn")).await;
    let good = issuer.access_token("alice");
    let before = served.post(Some(&good), None, initialize()).await;
    assert_eq!(before.status(), 200, "before: {}", served.log());
    for audience in [
        "https://other.example/mcp",
        "https://pali.example/",
        "https://pali.example/mcp/",
    ] {
        let token = issuer.access_token_for("alice", audience);
        let refused = served.post(Some(&token), None, initialize()).await;
        assert_eq!(refused.status(), 401, "{audience}");
        assert!(refused.headers().get("mcp-session-id").is_none());
        let challenge = refused.headers()[http::header::WWW_AUTHENTICATE]
            .to_str()
            .unwrap();
        assert!(challenge.contains("error=\"invalid_token\""), "{challenge}");
    }
    let after = served.post(Some(&good), None, initialize()).await;
    assert_eq!(after.status(), 200, "after: {}", served.log());
}

/// With no `RUST_LOG`, under the filter `main` falls back to, a refused token
/// is one line at `warn`, without the token.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pali_serve_logs_a_refused_token_by_default() {
    let issuer = stub_issuer().await;
    let served = serve(&issuer, None).await;
    let token = issuer.access_token_for("alice", "https://other.example/mcp");
    let refused = served.post(Some(&token), None, initialize()).await;
    assert_eq!(refused.status(), 401);

    let deadline = Instant::now() + Duration::from_secs(5);
    while !served.log().contains("request refused") && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let log = served.log();
    let lines: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("request refused"))
        .collect();
    assert_eq!(lines.len(), 1, "{log}");
    assert!(lines[0].contains("WARN"), "{}", lines[0]);
    assert!(lines[0].contains("bearer token refused"), "{}", lines[0]);
    assert!(!log.contains(&token), "{log}");
}

/// With the audit target filtered out (`RUST_LOG=warn`), the sink cannot
/// hand the record to the subscriber, so it does not acknowledge it and
/// the write is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pali_serve_refuses_writes_when_audit_events_are_filtered_out() {
    let issuer = stub_issuer().await;
    let served = serve(&issuer, Some("warn")).await;

    let token = issuer.access_token("alice");
    let session = served.open_session(&token).await;
    let resp = served
        .tool(
            &token,
            &session,
            "remember",
            json!({ "name": "unaudited", "content": "hello" }),
        )
        .await;
    let error = tool_error(&resp).unwrap_or_else(|| panic!("not refused: {resp}"));
    assert!(error.contains("not acknowledged"), "{error}");
    assert!(
        served
            .log()
            .contains("write refused: audit record not acknowledged"),
        "{}",
        served.log()
    );

    let read = served
        .tool(&token, &session, "read", json!({ "name": "unaudited" }))
        .await;
    assert!(
        tool_error(&read).is_some(),
        "the write did not land: {read}"
    );
}
