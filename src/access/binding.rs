//! MCP sessions bound to the principal that opened them.
//!
//! rmcp keys an MCP session by its `Mcp-Session-Id` alone, so anyone who
//! learns the id can use or end the session. Under the auth plane, the
//! session an `initialize` response opens is bound to the caller's issuer
//! and subject. A later request naming that session is passed on only for
//! the same issuer and subject; any other caller gets 404, the answer rmcp
//! gives for a session it does not know, so the refusal does not reveal
//! that the session exists.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use http::{HeaderValue, Method, StatusCode};
use janiform::{Principal, VerifiedPrincipal};

/// The header rmcp carries the MCP session id in.
pub(crate) const MCP_SESSION_ID: &str = "mcp-session-id";

/// Who opened a session: the principal's issuer and subject. The janiform
/// session (or bearer token) the request came with is not part of it, so
/// the same user keeps the session across a new login or a new token.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Owner {
    issuer: String,
    subject: String,
}

impl Owner {
    fn of(principal: &Principal) -> Self {
        Self {
            issuer: principal.issuer.as_str().to_owned(),
            subject: principal.subject.as_str().to_owned(),
        }
    }
}

/// The bound sessions, oldest first. When `capacity` is reached the oldest
/// binding is dropped; its session then answers 404 to everyone, and the
/// client opens a new one. That fails closed.
///
/// "Oldest" is by creation, not by last use: a long-lived session that is
/// still in use is dropped before a newer idle one, and is refused while
/// rmcp still holds it. Its client has to open a new session.
pub(crate) struct SessionBindings {
    inner: Mutex<Bindings>,
    capacity: usize,
}

#[derive(Default)]
struct Bindings {
    owners: HashMap<String, Owner>,
    order: VecDeque<String>,
}

impl SessionBindings {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(Bindings::default()),
            capacity: capacity.max(1),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Bindings> {
        // Each critical section is a few map operations that cannot panic
        // midway, so a poisoned lock holds consistent data.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn owner(&self, id: &str) -> Option<Owner> {
        self.lock().owners.get(id).cloned()
    }

    fn bind(&self, id: String, owner: Owner) {
        let mut b = self.lock();
        if b.owners.contains_key(&id) {
            return;
        }
        while b.order.len() >= self.capacity {
            if let Some(oldest) = b.order.pop_front() {
                b.owners.remove(&oldest);
            }
        }
        b.order.push_back(id.clone());
        b.owners.insert(id, owner);
    }

    fn unbind(&self, id: &str) {
        let mut b = self.lock();
        b.owners.remove(id);
        b.order.retain(|x| x != id);
    }
}

fn session_id(value: &HeaderValue) -> Option<String> {
    value.to_str().ok().map(str::to_owned)
}

/// The answer to a request the binding does not pass on, logged at `warn`
/// (R-21). The caller learns only the status; the log says why. The session
/// id is left out of the log: it is what the caller should not have.
fn refuse(status: StatusCode, reason: &'static str, caller: Option<&Owner>) -> Response {
    tracing::warn!(
        status = status.as_u16(),
        reason,
        subject = caller.map(|c| c.subject.as_str()),
        issuer = caller.map(|c| c.issuer.as_str()),
        "request refused: MCP session"
    );
    status.into_response()
}

/// The middleware. It runs inside `require_principal()`, which refuses a
/// request without a principal; it does not repeat that answer, so the
/// guard's tests test the guard. A request without a principal matches no
/// bound session and binds none.
pub(crate) async fn bind_mcp_session(
    State(bindings): State<Arc<SessionBindings>>,
    req: Request,
    next: Next,
) -> Response {
    let owner = req
        .extensions()
        .get::<VerifiedPrincipal>()
        .map(|caller| Owner::of(caller.principal()));
    let mut named = req.headers().get_all(MCP_SESSION_ID).iter();
    let (first, second) = (named.next(), named.next());
    if second.is_some() {
        return refuse(
            StatusCode::BAD_REQUEST,
            "more than one session id",
            owner.as_ref(),
        );
    }
    match first {
        Some(value) => {
            let Some(id) = session_id(value) else {
                return refuse(
                    StatusCode::NOT_FOUND,
                    "session id is not text",
                    owner.as_ref(),
                );
            };
            let bound = bindings.owner(&id);
            if owner.is_none() || bound != owner {
                let reason = if bound.is_some() {
                    "session is bound to another caller"
                } else {
                    "session is not bound"
                };
                return refuse(StatusCode::NOT_FOUND, reason, owner.as_ref());
            }
            let ends_session = req.method() == Method::DELETE;
            let response = next.run(req).await;
            if ends_session && response.status().is_success() {
                bindings.unbind(&id);
            }
            response
        }
        None => {
            let response = next.run(req).await;
            if let (Some(owner), Some(id)) = (
                owner,
                response.headers().get(MCP_SESSION_ID).and_then(session_id),
            ) {
                bindings.bind(id, owner);
            }
            response
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use axum::body::Body;
    use axum::middleware::from_fn_with_state;
    use axum::routing::post;
    use axum::Router;
    use http::HeaderMap;
    use janiform::{
        Config, Janiform, MemorySessionStore, ProviderConfig, SessionDigest, SessionRecord,
        SessionStore as _,
    };
    use tower::{ServiceBuilder, ServiceExt as _};

    use super::*;

    fn owner(subject: &str) -> Owner {
        Owner {
            issuer: "https://idp.example".into(),
            subject: subject.into(),
        }
    }

    #[test]
    fn a_session_keeps_its_first_owner() {
        let b = SessionBindings::new(4);
        b.bind("s1".into(), owner("alice"));
        b.bind("s1".into(), owner("bob"));
        assert_eq!(b.owner("s1"), Some(owner("alice")));
    }

    #[test]
    fn the_oldest_binding_goes_at_capacity() {
        let b = SessionBindings::new(2);
        b.bind("s1".into(), owner("a"));
        b.bind("s2".into(), owner("b"));
        b.bind("s3".into(), owner("c"));
        assert_eq!(b.owner("s1"), None);
        assert_eq!(b.owner("s2"), Some(owner("b")));
        assert_eq!(b.owner("s3"), Some(owner("c")));
    }

    #[test]
    fn unbind_forgets_the_session() {
        let b = SessionBindings::new(2);
        b.bind("s1".into(), owner("a"));
        b.unbind("s1");
        assert_eq!(b.owner("s1"), None);
        b.bind("s2".into(), owner("b"));
        b.bind("s3".into(), owner("c"));
        assert_eq!(b.owner("s2"), Some(owner("b")));
    }

    /// Unbinding takes the session out of the eviction order as well as
    /// the owners: an entry left there would later evict the id's next
    /// binding before its turn.
    #[test]
    fn unbind_also_takes_the_session_out_of_the_eviction_order() {
        let b = SessionBindings::new(2);
        b.bind("s1".into(), owner("a"));
        b.unbind("s1");
        assert!(b.lock().order.is_empty());
        b.bind("s1".into(), owner("a"));
        b.bind("s2".into(), owner("b"));
        assert_eq!(b.owner("s1"), Some(owner("a")));
        assert_eq!(b.owner("s2"), Some(owner("b")));
    }

    fn principal(issuer: &str, subject: &str, session: Option<&str>) -> Principal {
        Principal {
            subject: janiform::SubjectId::new(subject),
            issuer: janiform::IssuerId::new(issuer),
            session: session.map(janiform::SessionId::new),
        }
    }

    /// A session's owner is the issuer and the subject together: the same
    /// subject from another issuer is someone else. The janiform session the
    /// request came with, which a bearer token has none of, is not part of it.
    #[test]
    fn the_owner_is_the_issuer_and_the_subject() {
        let alice = Owner::of(&principal("https://idp.example", "alice", Some("s1")));
        assert_ne!(
            alice,
            Owner::of(&principal("https://other.example", "alice", Some("s1")))
        );
        assert_ne!(
            alice,
            Owner::of(&principal("https://idp.example", "bob", Some("s1")))
        );
        assert_eq!(
            alice,
            Owner::of(&principal("https://idp.example", "alice", None))
        );
    }

    /// One pali over the shared login sessions and bindings, whose janiform
    /// handle is configured for `issuer`. In place of the MCP service, a stub
    /// opens the session `opens` for a request that names none and accepts
    /// every request that names one, so a 404 can only be the binding's.
    fn pali_for(
        issuer: &str,
        opens: &'static str,
        logins: &Arc<MemorySessionStore>,
        bindings: &Arc<SessionBindings>,
    ) -> Router {
        let jf = Janiform::new(
            Config {
                provider: ProviderConfig::new(
                    issuer,
                    "pali-login",
                    "https://pali.example/auth/callback",
                ),
                session_ttl: Duration::from_secs(3600),
            },
            logins.clone(),
            crate::access::required_audit(Arc::new(crate::access::TracingAuditSink)),
        )
        .unwrap();
        let mcp = move |headers: HeaderMap| async move {
            if headers.contains_key(MCP_SESSION_ID) {
                StatusCode::ACCEPTED.into_response()
            } else {
                [(MCP_SESSION_ID, opens)].into_response()
            }
        };
        Router::new().route("/mcp", post(mcp)).route_layer(
            ServiceBuilder::new()
                .layer(jf.layer())
                .layer(janiform::require_principal())
                .layer(from_fn_with_state(Arc::clone(bindings), bind_mcp_session)),
        )
    }

    /// The status `pali` answers the login `cookie` with, naming `session`.
    async fn answer(pali: &Router, cookie: &str, session: Option<&str>) -> StatusCode {
        let mut req = Request::post("/mcp").header(
            http::header::COOKIE,
            format!("{}={cookie}", janiform::SESSION_COOKIE),
        );
        if let Some(id) = session {
            req = req.header(MCP_SESSION_ID, id);
        }
        let req = req.body(Body::empty()).unwrap();
        pali.clone().oneshot(req).await.unwrap().status()
    }

    /// Two providers each vouch for an "alice", and each login is a verified
    /// caller of the handle configured for its provider. Neither reaches the
    /// other's MCP session. Red if the binding compares the subject alone.
    ///
    /// The two handles share one binding table: with a table each, the other
    /// session would be unknown and answered 404 whatever the rule is.
    #[tokio::test]
    async fn the_same_subject_from_another_issuer_is_another_owner() {
        let logins = Arc::new(MemorySessionStore::default());
        for (cookie, issuer) in [
            ("alice-here", "https://idp.example"),
            ("alice-there", "https://other.example"),
        ] {
            let now = SystemTime::now();
            let login = SessionRecord {
                digest: SessionDigest::of(&janiform::SessionId::new(cookie)),
                subject: janiform::SubjectId::new("alice"),
                issuer: janiform::IssuerId::new(issuer),
                expires_at: now + Duration::from_secs(3600),
                auth_time: None,
            };
            logins.save(login, now).await.unwrap();
        }
        let bindings = Arc::new(SessionBindings::new(4));
        let here = pali_for("https://idp.example", "s-here", &logins, &bindings);
        let there = pali_for("https://other.example", "s-there", &logins, &bindings);

        assert_eq!(answer(&here, "alice-here", None).await, StatusCode::OK);
        assert_eq!(answer(&there, "alice-there", None).await, StatusCode::OK);
        for (pali, cookie, own, other) in [
            (&here, "alice-here", "s-here", "s-there"),
            (&there, "alice-there", "s-there", "s-here"),
        ] {
            assert_eq!(
                answer(pali, cookie, Some(own)).await,
                StatusCode::ACCEPTED,
                "{cookie} in its own session"
            );
            assert_eq!(
                answer(pali, cookie, Some(other)).await,
                StatusCode::NOT_FOUND,
                "{cookie} in the other issuer's session"
            );
        }
    }
}
