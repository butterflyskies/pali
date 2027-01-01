//! The janiform auth plane (ADR-0047).
//!
//! Off unless configured. Unconfigured, [`app_router`] mounts the MCP
//! service exactly as before and no request is authenticated. Configured,
//! every request on the `/mcp` subtree must carry a principal, from a
//! janiform login session (cookie) or from a bearer access token under the
//! RFC 9068 profile, both verified by janiform; each MCP session is bound to
//! the principal that opened it; and each memory write is checked and
//! audited through janiform, and refused when the audit sink does not
//! acknowledge it.
//!
//! A configured plane never falls back to the unconfigured mode: incomplete
//! settings, an unsupported token profile or an unreachable provider stop
//! startup ([`AuthPlaneSettings::resolve`], [`AuthPlane::connect`]).

mod binding;

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::middleware::{from_fn, from_fn_with_state, Next};
use axum::response::{IntoResponse, Response};
use axum::Router;
use http::StatusCode;
use janiform::{
    Action, AuditError, AuditMode, AuditPoint, AuditRecord, AuditSink, BoxFut, CheckError, Config,
    Decision, Facts, Janiform, MemoryPolicyStore, MemorySessionStore, OidcError, OnAuditFailure,
    OnFail, Policies, PrincipalLayer, ProtectedResource, Resource, RoutesAt, SignInMode,
    SignInSetting, SignInSettings, SignInSettingsError, VerifiedPrincipal,
};
use rmcp::model::ErrorData;
use tower::ServiceBuilder;

/// Whether the auth plane is on. The default is [`AuthPlaneMode::None`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthPlaneMode {
    /// No authentication: pali behaves as it did before the auth plane.
    #[default]
    None,
    /// The janiform auth plane.
    Janiform,
}

impl std::str::FromStr for AuthPlaneMode {
    type Err = AuthPlaneError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "" | "none" => Ok(Self::None),
            "janiform" => Ok(Self::Janiform),
            other => Err(AuthPlaneError::Settings(format!(
                "unknown auth plane '{other}'; use 'none' or 'janiform'"
            ))),
        }
    }
}

/// How bearer access tokens are validated. Named explicitly in the
/// settings; there is no default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessTokenProfile {
    /// JWT access tokens under RFC 9068: `typ` `at+jwt`, the configured
    /// audience, signed with a key from the provider's key set.
    Rfc9068,
}

impl std::str::FromStr for AccessTokenProfile {
    type Err = AuthPlaneError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "rfc9068" => Ok(Self::Rfc9068),
            "rfc7662" | "introspection" => Err(AuthPlaneError::Settings(
                "access token profile 'introspection' (RFC 7662, opaque tokens) is not supported; \
                 the supported profile is 'rfc9068'"
                    .into(),
            )),
            other => Err(AuthPlaneError::Settings(format!(
                "unknown access token profile '{other}'; the supported profile is 'rfc9068'"
            ))),
        }
    }
}

/// The settings as given, before validation. Empty strings count as unset.
///
/// Public because the `pali` binary and the integration tests build it;
/// its `Debug` output redacts the client secret.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct RawAuthPlaneSettings {
    /// The OpenID Connect issuer URL.
    pub oidc_issuer: Option<String>,
    /// The login client's id at the provider.
    pub oidc_client_id: Option<String>,
    /// The login client's secret, if it is a confidential client. Never
    /// taken from a command-line argument (ADR-0004).
    pub oidc_client_secret: Option<String>,
    /// Where the provider sends the browser back: a URL whose path ends in
    /// `/callback`. janiform's routes are mounted at the path before it.
    pub oidc_redirect_url: Option<String>,
    /// The access token validation profile.
    pub access_token_profile: Option<String>,
    /// The audience an access token must name: this server's identifier, an
    /// `https` URL (or an `http` one on a loopback host) with no query or
    /// fragment, as [`ProtectedResource::new`] describes it.
    pub access_token_audience: Option<String>,
    /// How long a login session lasts, in seconds.
    pub session_ttl_secs: Option<u64>,
}

impl std::fmt::Debug for RawAuthPlaneSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RawAuthPlaneSettings")
            .field("oidc_issuer", &self.oidc_issuer)
            .field("oidc_client_id", &self.oidc_client_id)
            .field(
                "oidc_client_secret",
                &self.oidc_client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("oidc_redirect_url", &self.oidc_redirect_url)
            .field("access_token_profile", &self.access_token_profile)
            .field("access_token_audience", &self.access_token_audience)
            .field("session_ttl_secs", &self.session_ttl_secs)
            .finish()
    }
}

/// The environment variable pali reads `setting` from.
fn env_name(setting: SignInSetting) -> &'static str {
    match setting {
        SignInSetting::Issuer => "PALI_OIDC_ISSUER",
        SignInSetting::ClientId => "PALI_OIDC_CLIENT_ID",
        SignInSetting::ClientSecret => "PALI_OIDC_CLIENT_SECRET",
        SignInSetting::RedirectUrl => "PALI_OIDC_REDIRECT_URL",
        SignInSetting::Audience => "PALI_ACCESS_TOKEN_AUDIENCE",
        SignInSetting::SessionTtl => "PALI_AUTH_SESSION_TTL_SECS",
    }
}

/// janiform's refusal, with the names pali's operator knows the settings by.
fn refused(error: SignInSettingsError) -> AuthPlaneError {
    AuthPlaneError::Settings(match error {
        SignInSettingsError::Missing { setting } => format!("{} is required", env_name(setting)),
        SignInSettingsError::Invalid { setting, reason } => {
            format!("{}: {reason}", env_name(setting))
        }
        SignInSettingsError::AudienceIsClientId => {
            "PALI_ACCESS_TOKEN_AUDIENCE must not be the login client id: an ID token names the \
             client id as its audience"
                .into()
        }
        SignInSettingsError::SetWhileOff { settings }
        | SignInSettingsError::NotUsed { settings } => set_while_off(&settings, false),
    })
}

/// The refusal of settings given while the plane is off. `profile` says
/// whether the token profile, which janiform does not know, is among them.
fn set_while_off(settings: &[SignInSetting], profile: bool) -> String {
    let mut names: Vec<&str> = settings.iter().copied().map(env_name).collect();
    if profile {
        names.push("PALI_ACCESS_TOKEN_PROFILE");
    }
    format!(
        "auth plane settings are set ({}) but PALI_AUTH_PLANE is not 'janiform'; \
         set PALI_AUTH_PLANE=janiform or unset them",
        names.join(", ")
    )
}

/// Validated settings for a configured auth plane.
#[derive(Debug, Clone)]
pub struct AuthPlaneSettings {
    config: Config,
    resource: ProtectedResource,
    auth_base: String,
    profile: AccessTokenProfile,
}

impl AuthPlaneSettings {
    /// Resolves `mode` and `raw` into settings: `None` when the plane is
    /// off, the validated settings when it is on.
    ///
    /// # Errors
    ///
    /// [`AuthPlaneError::Settings`] when the plane is off but any of its
    /// settings is set (a half-configured plane must not run open), or when
    /// it is on and a required setting is missing or invalid, or the token
    /// profile is unsupported.
    pub fn resolve(
        mode: AuthPlaneMode,
        raw: RawAuthPlaneSettings,
    ) -> Result<Option<Self>, AuthPlaneError> {
        let profile = raw.access_token_profile.filter(|s| !s.is_empty());
        let given = SignInSettings {
            issuer: raw.oidc_issuer,
            client_id: raw.oidc_client_id,
            client_secret: raw.oidc_client_secret,
            redirect_url: raw.oidc_redirect_url,
            audience: raw.access_token_audience,
            session_ttl: raw.session_ttl_secs.map(Duration::from_secs),
        };
        if mode == AuthPlaneMode::None {
            return match given.check(SignInMode::Off) {
                Ok(_) if profile.is_none() => Ok(None),
                Ok(_) => Err(AuthPlaneError::Settings(set_while_off(&[], true))),
                Err(SignInSettingsError::SetWhileOff { settings }) => Err(
                    AuthPlaneError::Settings(set_while_off(&settings, profile.is_some())),
                ),
                Err(other) => Err(refused(other)),
            };
        }
        let profile = profile
            .ok_or_else(|| {
                AuthPlaneError::Settings("PALI_ACCESS_TOKEN_PROFILE is required".into())
            })?
            .parse()?;
        let sign_in = given
            .check(SignInMode::LoginAndTokens)
            .map_err(refused)?
            .expect("janiform gives settings back whenever sign-in is on");
        let RoutesAt::Nested(auth_base) = sign_in.routes_at else {
            return Err(AuthPlaneError::Settings(
                "PALI_OIDC_REDIRECT_URL must end in '/<path>/callback', for example \
                 https://pali.example/auth/callback"
                    .into(),
            ));
        };
        Ok(Some(Self {
            config: sign_in.config,
            resource: sign_in
                .resource
                .expect("janiform gives a resource back whenever it checks for tokens"),
            auth_base,
            profile,
        }))
    }

    /// The path janiform's login, callback and logout routes are mounted
    /// at.
    pub fn auth_base(&self) -> &str {
        &self.auth_base
    }
}

/// The auth plane could not be configured or started. A configured plane
/// that fails this way stops startup; it never falls back to running
/// unauthenticated.
#[derive(Debug, thiserror::Error)]
pub enum AuthPlaneError {
    /// A setting is missing, invalid, unsupported, or set while the plane
    /// is off.
    #[error("auth plane settings: {0}")]
    Settings(String),
    /// The provider could not be discovered, or its keys fetched.
    #[error("auth plane provider discovery failed: {0}")]
    Discovery(String),
}

/// pali's Cedar schema for increment 1: one entity, the store, and one
/// action per memory-writing tool.
const SCHEMA: &str = r#"
namespace Pali {
    entity Store;
}
action remember, note, edit, move, forget appliesTo {
    principal: [Janiform::Principal],
    resource: [Pali::Store],
};
"#;

/// Increment 1 authorizes nothing new: every authenticated principal may
/// write, as every caller could before. The check exists so that each
/// write is audited, and refused when the audit is not acknowledged.
const POLICIES: &str = r#"
permit(principal, action, resource is Pali::Store);
"#;

/// The tools a check guards, which are also their Cedar actions.
const WRITE_TOOLS: [&str; 5] = ["remember", "note", "edit", "move", "forget"];

/// The one store resource the checks name.
const STORE_ID: &str = "pali";

/// An [`AuditSink`] that emits each record as a `tracing` event on target
/// `pali::audit`, at `INFO`, and acknowledges it.
///
/// This is the seam, not a durable destination: an acknowledgement means
/// only that the record was handed to the tracing subscriber. Where audit
/// records go durably is an open decision (ADR-0047).
///
/// When the current subscriber reports that event disabled, as under
/// `RUST_LOG=warn` or with no subscriber at all, the record would be
/// dropped before any layer saw it, so the sink refuses it instead and the
/// write it audits is refused.
#[derive(Debug, Default, Clone, Copy)]
pub struct TracingAuditSink;

/// The audit event is disabled in the current subscriber.
#[derive(Debug, thiserror::Error)]
#[error("audit events on target pali::audit at INFO are disabled by the tracing filter")]
struct AuditEventDisabled;

impl AuditSink for TracingAuditSink {
    fn write(&self, rec: AuditRecord) -> BoxFut<'_, Result<(), AuditError>> {
        if !tracing::event_enabled!(target: "pali::audit", tracing::Level::INFO) {
            return Box::pin(std::future::ready(Err(AuditError::Sink(Box::new(
                AuditEventDisabled,
            )))));
        }
        tracing::info!(
            target: "pali::audit",
            point = ?rec.point,
            outcome = ?rec.outcome,
            reason = rec.reason,
            subject = rec.subject.as_ref().map(|s| s.as_str()),
            issuer = rec.issuer.as_ref().map(|i| i.as_str()),
            decision = ?rec.decision,
            action = rec.action.as_ref().map(|a| a.name()),
            resource_type = rec.resource.as_ref().map(|r| r.type_name()),
            resource_id = rec.resource.as_ref().map(|r| r.id()),
            "audit record"
        );
        Box::pin(std::future::ready(Ok(())))
    }
}

/// At login, callback and logout, a failed audit write refuses the request
/// with 503.
struct RejectUnaudited;

impl OnAuditFailure for RejectUnaudited {
    fn decide(&self, _at: AuditPoint, _err: &AuditError) -> OnFail {
        OnFail::Reject(StatusCode::SERVICE_UNAVAILABLE)
    }
}

/// Required, acknowledged audit delivery to `sink`, refusing whatever the
/// sink does not acknowledge.
pub fn required_audit(sink: Arc<dyn AuditSink>) -> AuditMode {
    AuditMode::Required {
        sink,
        on_fail: Arc::new(RejectUnaudited),
    }
}

/// A running auth plane: janiform, its routes, its principal layer, the
/// protected resource metadata and the MCP session bindings.
pub struct AuthPlane {
    jf: Arc<Janiform>,
    auth_routes: Router,
    auth_base: String,
    issuer: String,
    /// The origin of the redirect URL, which a browser on pali's own pages
    /// sends as `Origin`.
    app_origin: Arc<str>,
    principals: PrincipalLayer,
    metadata: Router,
    bindings: Arc<binding::SessionBindings>,
}

impl AuthPlane {
    /// Starts the plane from `settings`: discovers the provider for login
    /// and for bearer tokens, with in-memory login sessions and `audit`.
    /// `max_sessions` bounds the MCP session bindings.
    ///
    /// # Errors
    ///
    /// [`AuthPlaneError`] when janiform cannot be built or the provider
    /// cannot be discovered. The caller stops startup.
    pub async fn connect(
        settings: &AuthPlaneSettings,
        audit: AuditMode,
        max_sessions: usize,
    ) -> Result<Self, AuthPlaneError> {
        let jf = Janiform::new(
            settings.config.clone(),
            Arc::new(MemorySessionStore::default()),
            audit,
        )
        .map_err(|e| AuthPlaneError::Settings(e.to_string()))?;
        let auth_routes = jf
            .routes()
            .await
            .map_err(|e| AuthPlaneError::Discovery(e.to_string()))?;
        Self::new(jf, auth_routes, settings, max_sessions).await
    }

    /// Assembles a plane from a janiform handle whose sessions and audit the
    /// caller chose, janiform's routes, and the settings the handle was
    /// built from. It discovers the provider for bearer tokens. pali's write
    /// policies are attached here, replacing any the handle had.
    ///
    /// Cookie and bearer callers are both attributed to the handle's issuer.
    /// janiform does not give that issuer back, so it is not compared with
    /// the settings', which only [`AuthPlane::issuer`] reports.
    ///
    /// # Errors
    ///
    /// [`AuthPlaneError::Settings`] when pali's policies do not parse, the
    /// audience is not a URL janiform accepts for a resource or the redirect
    /// URL has no origin, and [`AuthPlaneError::Discovery`] when the provider
    /// cannot be discovered.
    pub async fn new(
        jf: Janiform,
        auth_routes: Router,
        settings: &AuthPlaneSettings,
        max_sessions: usize,
    ) -> Result<Self, AuthPlaneError> {
        let policies = Policies::parse(POLICIES, SCHEMA)
            .map_err(|e| AuthPlaneError::Settings(format!("pali's write policies: {e}")))?;
        let jf = jf.with_policies(Arc::new(MemoryPolicyStore::new(policies)));
        let resource_server = match settings.profile {
            AccessTokenProfile::Rfc9068 => jf
                .resource_server(&settings.resource)
                .await
                .map_err(resource_server_refused)?,
        };
        let principals = resource_server
            .layer_or_session()
            .map_err(resource_server_refused)?;
        let app_origin = reqwest::Url::parse(&settings.config.provider.redirect_url)
            .map_err(|e| AuthPlaneError::Settings(format!("PALI_OIDC_REDIRECT_URL: {e}")))?
            .origin()
            .ascii_serialization();
        Ok(Self {
            app_origin: app_origin.into(),
            principals,
            metadata: resource_server.metadata(),
            jf: Arc::new(jf),
            auth_routes,
            auth_base: settings.auth_base.clone(),
            issuer: settings.config.provider.issuer_url.clone(),
            // Room for every live session and as many again that rmcp has
            // already dropped (idle or evicted) but are still remembered.
            bindings: Arc::new(binding::SessionBindings::new(
                max_sessions.saturating_mul(2),
            )),
        })
    }

    /// The configured issuer.
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    pub(crate) fn write_gate(&self) -> WriteGate {
        WriteGate {
            jf: Arc::clone(&self.jf),
        }
    }
}

/// janiform's refusal to build the resource server or its layer, naming the
/// setting at fault where there is one.
fn resource_server_refused(error: OidcError) -> AuthPlaneError {
    match error {
        OidcError::InvalidUrl {
            field: "resource",
            reason,
        } => AuthPlaneError::Settings(format!("PALI_ACCESS_TOKEN_AUDIENCE: {reason}")),
        OidcError::InvalidUrl {
            field: "redirect_url",
            reason,
        } => AuthPlaneError::Settings(format!("PALI_OIDC_REDIRECT_URL: {reason}")),
        OidcError::CertificateBindingRequired => AuthPlaneError::Settings(error.to_string()),
        other => AuthPlaneError::Discovery(other.to_string()),
    }
}

/// Builds the HTTP router: `public` routes, with the MCP service `mcp`
/// mounted at `mcp_path`.
///
/// With no plane this is exactly the router pali served before the auth
/// plane: `public.nest_service(mcp_path, mcp)`.
///
/// With a plane, the `/mcp` subtree is assembled completely, and then one
/// `route_layer` call applies, outermost first: the note of whether the
/// request has an `Authorization` header, janiform's principal layer, the log
/// of requests that end up without a principal, janiform's
/// `require_principal()`, the refusal of a write by cookie with no `Origin`,
/// and the MCP session binding (ADR-0009: the guard is the last call on the
/// finished subtree). janiform's routes are nested at the plane's auth base,
/// and the protected resource metadata and the subtree are merged in. Routes
/// outside the subtree stay public: `/healthz`, for one, and the metadata,
/// which a client reads before it has a token.
///
/// The guard covers the routes on the subtree when it is applied. It makes
/// no promise about a route added to the returned router afterwards.
pub fn app_router<S>(public: Router, mcp_path: &str, mcp: S, plane: Option<&AuthPlane>) -> Router
where
    S: tower::Service<Request, Error = std::convert::Infallible> + Clone + Send + Sync + 'static,
    S::Response: IntoResponse,
    S::Future: Send + 'static,
{
    let Some(plane) = plane else {
        return public.nest_service(mcp_path, mcp);
    };
    let subtree = Router::new().nest_service(mcp_path, mcp).route_layer(
        ServiceBuilder::new()
            .layer(from_fn(note_authorization))
            .layer(plane.principals.clone())
            .layer(from_fn_with_state(
                Arc::clone(&plane.app_origin),
                log_unauthenticated,
            ))
            .layer(janiform::require_principal())
            .layer(from_fn(require_origin_on_cookie_writes))
            .layer(from_fn_with_state(
                Arc::clone(&plane.bindings),
                binding::bind_mcp_session,
            )),
    );
    public
        .nest(&plane.auth_base, plane.auth_routes.clone())
        .merge(plane.metadata.clone())
        .merge(subtree)
}

/// Marks a request that came with an `Authorization` header, whatever it
/// held. janiform's principal layer removes the header.
#[derive(Clone, Copy)]
struct CameWithAuthorization;

async fn note_authorization(mut req: Request, next: Next) -> Response {
    if req.headers().contains_key(http::header::AUTHORIZATION) {
        req.extensions_mut().insert(CameWithAuthorization);
    }
    next.run(req).await
}

/// Logs, at `warn`, each request `require_principal()` refuses, whether it
/// carried a bad credential or none (R-21). It sits between the principal
/// layer and that guard, so the principal is settled and the response is the
/// guard's.
///
/// janiform gives its own reason for refusing a credential only in a `debug`
/// event. What reaches pali is the challenge, which has an error code only
/// when a bearer token was verified and refused. A request with no
/// `Authorization` header was judged on its session cookie, which janiform
/// does not read when `Origin` is not `app_origin`.
async fn log_unauthenticated(
    State(app_origin): State<Arc<str>>,
    req: Request,
    next: Next,
) -> Response {
    if req.extensions().get::<VerifiedPrincipal>().is_some() {
        return next.run(req).await;
    }
    let authorization = req.extensions().get::<CameWithAuthorization>().is_some();
    let session_cookie = names_session_cookie(req.headers());
    let other_origin = req
        .headers()
        .get(http::header::ORIGIN)
        .is_some_and(|origin| origin.as_bytes() != app_origin.as_bytes());
    let response = next.run(req).await;
    let token_refused = response
        .headers()
        .get(http::header::WWW_AUTHENTICATE)
        .and_then(|challenge| challenge.to_str().ok())
        .is_some_and(|challenge| challenge.contains("error="));
    let reason = match (authorization, session_cookie) {
        (true, _) if token_refused => "bearer token refused",
        (true, _) => "Authorization header is not one bearer token",
        (false, true) if other_origin => "session cookie not read: Origin is not pali's own",
        (false, true) => "session cookie refused",
        (false, false) => "no credential",
    };
    tracing::warn!(
        status = response.status().as_u16(),
        reason,
        "request refused: no principal"
    );
    response
}

/// Refuses, with 403 and one line at `warn` (R-21), a request that came by
/// session cookie, has no `Origin` and is not by a safe method. A browser
/// sends the cookie by itself; janiform does not read it when `Origin` is
/// another's, but lets a missing one through. Only a caller who came by
/// cookie has a janiform session, so a bearer request passes.
async fn require_origin_on_cookie_writes(req: Request, next: Next) -> Response {
    let by_cookie = req
        .extensions()
        .get::<VerifiedPrincipal>()
        .map(VerifiedPrincipal::principal)
        .filter(|caller| caller.session.is_some());
    match by_cookie {
        Some(caller)
            if !req.method().is_safe() && !req.headers().contains_key(http::header::ORIGIN) =>
        {
            let status = StatusCode::FORBIDDEN;
            tracing::warn!(
                status = status.as_u16(),
                reason = "write by session cookie has no Origin",
                subject = caller.subject.as_str(),
                issuer = caller.issuer.as_str(),
                "request refused: origin"
            );
            status.into_response()
        }
        _ => next.run(req).await,
    }
}

/// Whether the request has a cookie by the name of janiform's session cookie,
/// whatever it holds.
fn names_session_cookie(headers: &http::HeaderMap) -> bool {
    headers
        .get_all(http::header::COOKIE)
        .iter()
        .flat_map(|value| value.as_bytes().split(|b| *b == b';'))
        .filter_map(|pair| pair.split(|b| *b == b'=').next())
        .any(|name| name.trim_ascii() == janiform::SESSION_COOKIE.as_bytes())
}

/// Checks and audits a memory write before it runs.
#[derive(Clone)]
pub(crate) struct WriteGate {
    jf: Arc<Janiform>,
}

impl WriteGate {
    /// Whether `tool` writes memory and so needs a check.
    pub(crate) fn guards(tool: &str) -> bool {
        WRITE_TOOLS.contains(&tool)
    }

    /// Asks janiform whether the request's principal may run `tool`. Only
    /// an Allow whose audit record the sink acknowledged lets the write
    /// run; a Deny, an unacknowledged Allow and a failed check are refused.
    pub(crate) async fn admit(
        &self,
        tool: &str,
        parts: Option<&http::request::Parts>,
    ) -> Result<(), ErrorData> {
        let caller = parts
            .and_then(|parts| parts.extensions.get::<VerifiedPrincipal>())
            .ok_or_else(|| {
                tracing::warn!(tool, "write refused: the request carries no principal");
                ErrorData::invalid_request("refused: the request carries no principal", None)
            })?;
        let checked = self
            .jf
            .check(
                caller,
                &Action::new(tool),
                &Resource::new("Pali::Store", STORE_ID),
                &Facts::new(),
            )
            .await;
        match checked {
            Ok(c) if c.decision == Decision::Allow => Ok(()),
            Ok(_) => {
                let principal = caller.principal();
                tracing::warn!(
                    tool,
                    subject = principal.subject.as_str(),
                    issuer = principal.issuer.as_str(),
                    "write refused: not permitted by policy"
                );
                Err(ErrorData::invalid_request(
                    "refused: not permitted by policy",
                    None,
                ))
            }
            Err(CheckError::AuditUnacknowledged { .. }) => {
                tracing::warn!(tool, "write refused: audit record not acknowledged");
                Err(ErrorData::internal_error(
                    "refused: the audit record for this write was not acknowledged",
                    None,
                ))
            }
            Err(err) => {
                tracing::warn!(tool, error = %err, "write refused: policy check failed");
                Err(ErrorData::internal_error(
                    "refused: the policy check for this write failed",
                    None,
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete() -> RawAuthPlaneSettings {
        RawAuthPlaneSettings {
            oidc_issuer: Some("https://idp.example".into()),
            oidc_client_id: Some("pali-login".into()),
            oidc_client_secret: None,
            oidc_redirect_url: Some("https://pali.example/auth/callback".into()),
            access_token_profile: Some("rfc9068".into()),
            access_token_audience: Some("https://pali.example/mcp".into()),
            session_ttl_secs: None,
        }
    }

    fn settings_error(mode: AuthPlaneMode, raw: RawAuthPlaneSettings) -> String {
        match AuthPlaneSettings::resolve(mode, raw) {
            Err(AuthPlaneError::Settings(msg)) => msg,
            other => panic!("expected a settings error, got {other:?}"),
        }
    }

    #[test]
    fn off_with_nothing_set_is_off() {
        assert!(
            AuthPlaneSettings::resolve(AuthPlaneMode::None, RawAuthPlaneSettings::default())
                .unwrap()
                .is_none()
        );
        let empty = RawAuthPlaneSettings {
            oidc_issuer: Some(String::new()),
            ..Default::default()
        };
        assert!(AuthPlaneSettings::resolve(AuthPlaneMode::None, empty)
            .unwrap()
            .is_none());
    }

    /// A setting given without the switch is a half-configured plane: it
    /// stops startup instead of running unauthenticated.
    #[test]
    fn off_with_any_setting_is_an_error() {
        let msg = settings_error(AuthPlaneMode::None, complete());
        assert!(msg.contains("PALI_OIDC_ISSUER"), "{msg}");
        let only_secret = RawAuthPlaneSettings {
            oidc_client_secret: Some("s".into()),
            ..Default::default()
        };
        assert!(
            settings_error(AuthPlaneMode::None, only_secret).contains("PALI_OIDC_CLIENT_SECRET")
        );
    }

    #[test]
    fn on_with_complete_settings_resolves() {
        let s = AuthPlaneSettings::resolve(AuthPlaneMode::Janiform, complete())
            .unwrap()
            .unwrap();
        assert_eq!(s.auth_base(), "/auth");
        assert_eq!(s.config.session_ttl, janiform::DEFAULT_SESSION_TTL);
        assert_eq!(s.profile, AccessTokenProfile::Rfc9068);
    }

    #[test]
    fn on_with_a_missing_setting_is_an_error() {
        type Unset = fn(&mut RawAuthPlaneSettings);
        let cases: [(&str, Unset); 5] = [
            ("PALI_OIDC_ISSUER", |r| r.oidc_issuer = None),
            ("PALI_OIDC_CLIENT_ID", |r| {
                r.oidc_client_id = Some(String::new())
            }),
            ("PALI_OIDC_REDIRECT_URL", |r| r.oidc_redirect_url = None),
            ("PALI_ACCESS_TOKEN_PROFILE", |r| {
                r.access_token_profile = None
            }),
            ("PALI_ACCESS_TOKEN_AUDIENCE", |r| {
                r.access_token_audience = None
            }),
        ];
        for (name, unset) in cases {
            let mut raw = complete();
            unset(&mut raw);
            let msg = settings_error(AuthPlaneMode::Janiform, raw);
            assert!(msg.contains(name), "{name}: {msg}");
        }
    }

    #[test]
    fn introspection_and_unknown_profiles_are_refused() {
        for profile in ["introspection", "rfc7662"] {
            let raw = RawAuthPlaneSettings {
                access_token_profile: Some(profile.into()),
                ..complete()
            };
            assert!(settings_error(AuthPlaneMode::Janiform, raw).contains("not supported"));
        }
        let raw = RawAuthPlaneSettings {
            access_token_profile: Some("jwt".into()),
            ..complete()
        };
        assert!(settings_error(AuthPlaneMode::Janiform, raw).contains("unknown"));
    }

    #[test]
    fn the_redirect_url_must_end_in_a_callback_under_a_base_path() {
        for url in [
            "https://pali.example/callback",
            "https://pali.example/auth/return",
            "not a url",
        ] {
            let raw = RawAuthPlaneSettings {
                oidc_redirect_url: Some(url.into()),
                ..complete()
            };
            settings_error(AuthPlaneMode::Janiform, raw);
        }
    }

    #[test]
    fn the_audience_may_not_be_the_client_id() {
        let raw = RawAuthPlaneSettings {
            access_token_audience: Some("pali-login".into()),
            ..complete()
        };
        assert!(settings_error(AuthPlaneMode::Janiform, raw).contains("client id"));
    }

    #[test]
    fn a_zero_session_ttl_is_refused() {
        let raw = RawAuthPlaneSettings {
            session_ttl_secs: Some(0),
            ..complete()
        };
        settings_error(AuthPlaneMode::Janiform, raw);
    }

    #[test]
    fn mode_parses_and_rejects_unknown_values() {
        assert_eq!(
            "none".parse::<AuthPlaneMode>().unwrap(),
            AuthPlaneMode::None
        );
        assert_eq!("".parse::<AuthPlaneMode>().unwrap(), AuthPlaneMode::None);
        assert_eq!(
            "janiform".parse::<AuthPlaneMode>().unwrap(),
            AuthPlaneMode::Janiform
        );
        assert!("Janiform".parse::<AuthPlaneMode>().is_err());
    }

    /// A resource server that cannot be built is a settings error that names
    /// the setting, not a failed discovery.
    #[test]
    fn a_resource_server_refusal_names_the_setting() {
        let invalid = |field| OidcError::InvalidUrl {
            field,
            reason: "why".into(),
        };
        for (error, names) in [
            (invalid("resource"), "PALI_ACCESS_TOKEN_AUDIENCE: why"),
            (invalid("redirect_url"), "PALI_OIDC_REDIRECT_URL: why"),
            (OidcError::CertificateBindingRequired, "certificate"),
        ] {
            match resource_server_refused(error) {
                AuthPlaneError::Settings(msg) => assert!(msg.contains(names), "{names}: {msg}"),
                other => panic!("expected a settings error, got {other:?}"),
            }
        }
    }

    #[test]
    fn the_write_policies_parse_against_the_schema() {
        Policies::parse(POLICIES, SCHEMA).unwrap();
    }

    #[test]
    fn the_settings_debug_output_redacts_the_secret() {
        let raw = RawAuthPlaneSettings {
            oidc_client_secret: Some("hunter2".into()),
            ..complete()
        };
        let s = AuthPlaneSettings::resolve(AuthPlaneMode::Janiform, raw)
            .unwrap()
            .unwrap();
        assert!(!format!("{s:?}").contains("hunter2"));
    }

    #[test]
    fn the_raw_settings_debug_output_redacts_the_secret() {
        let raw = RawAuthPlaneSettings {
            oidc_client_secret: Some("hunter2".into()),
            ..complete()
        };
        let debug = format!("{raw:?}");
        assert!(!debug.contains("hunter2"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
        assert!(debug.contains("https://idp.example"), "{debug}");
    }

    /// Each setting on its own, without the switch, stops startup and is
    /// named: none of them is silently ignored in the unconfigured mode.
    #[test]
    fn each_setting_alone_without_the_switch_is_an_error() {
        type Set = fn(&mut RawAuthPlaneSettings);
        let cases: [(&str, Set); 7] = [
            ("PALI_OIDC_ISSUER", |r| r.oidc_issuer = Some("i".into())),
            ("PALI_OIDC_CLIENT_ID", |r| {
                r.oidc_client_id = Some("c".into())
            }),
            ("PALI_OIDC_CLIENT_SECRET", |r| {
                r.oidc_client_secret = Some("s".into())
            }),
            ("PALI_OIDC_REDIRECT_URL", |r| {
                r.oidc_redirect_url = Some("u".into())
            }),
            ("PALI_ACCESS_TOKEN_PROFILE", |r| {
                r.access_token_profile = Some("rfc9068".into())
            }),
            ("PALI_ACCESS_TOKEN_AUDIENCE", |r| {
                r.access_token_audience = Some("a".into())
            }),
            ("PALI_AUTH_SESSION_TTL_SECS", |r| {
                r.session_ttl_secs = Some(60)
            }),
        ];
        for (name, set) in cases {
            let mut raw = RawAuthPlaneSettings::default();
            set(&mut raw);
            let msg = settings_error(AuthPlaneMode::None, raw);
            assert!(msg.contains(name), "{name}: {msg}");
        }
    }

    /// A write the policies deny is one line at `warn` naming the tool and
    /// the caller. pali's own policy denies no one yet, so the gate here is
    /// given one that denies everyone.
    #[test]
    fn a_write_denied_by_policy_is_logged_once_at_warn() {
        use axum::body::Body;
        use janiform::{SessionDigest, SessionId, SessionRecord, SessionStore as _};
        use tower::ServiceExt as _;

        async fn refused_write() {
            let logins = Arc::new(MemorySessionStore::default());
            let now = std::time::SystemTime::now();
            let login = SessionRecord {
                digest: SessionDigest::of(&SessionId::new("alice-login")),
                subject: janiform::SubjectId::new("alice"),
                issuer: janiform::IssuerId::new("https://idp.example"),
                expires_at: now + Duration::from_secs(3600),
                auth_time: None,
            };
            logins.save(login, now).await.unwrap();
            let policies = Policies::parse("forbid(principal, action, resource);", SCHEMA).unwrap();
            let jf = Janiform::new(
                Config {
                    provider: janiform::ProviderConfig::new(
                        "https://idp.example",
                        "pali-login",
                        "https://pali.example/auth/callback",
                    ),
                    session_ttl: Duration::from_secs(3600),
                },
                logins,
                required_audit(Arc::new(TracingAuditSink)),
            )
            .unwrap()
            .with_policies(Arc::new(MemoryPolicyStore::new(policies)));
            let principals = jf.layer();
            let gate = WriteGate { jf: Arc::new(jf) };
            let app = Router::new()
                .route(
                    "/",
                    axum::routing::get(move |req: Request| async move {
                        let (parts, _) = req.into_parts();
                        match gate.admit("remember", Some(&parts)).await {
                            Ok(()) => "admitted".to_owned(),
                            Err(refused) => refused.message.into_owned(),
                        }
                    }),
                )
                .layer(principals);
            let cookie = format!("{}=alice-login", janiform::SESSION_COOKIE);
            let req = Request::get("/")
                .header(http::header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap();
            let body = app.oneshot(req).await.unwrap().into_body();
            let answer = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            assert_eq!(answer, "refused: not permitted by policy");
        }

        let logs = crate::test_log::capture_logs("pali=info,warn", || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(refused_write());
        });
        let warnings: Vec<&str> = logs.lines().filter(|l| l.contains(" WARN ")).collect();
        assert_eq!(warnings.len(), 1, "{logs}");
        for field in [
            "write refused: not permitted by policy",
            "tool=\"remember\"",
            "subject=\"alice\"",
            "issuer=\"https://idp.example\"",
        ] {
            assert!(warnings[0].contains(field), "{field} in {}", warnings[0]);
        }
        assert!(!logs.contains("alice-login"), "{logs}");
    }

    /// What the tracing sink answers for one record under a subscriber
    /// filtered by `filter`, or under no subscriber.
    async fn tracing_sink_answer(filter: Option<&str>) -> Result<(), AuditError> {
        use tracing_subscriber::layer::SubscriberExt as _;
        let _guard = match filter {
            Some(filter) => tracing::subscriber::set_default(
                tracing_subscriber::registry().with(tracing_subscriber::EnvFilter::new(filter)),
            ),
            None => tracing::subscriber::set_default(tracing::subscriber::NoSubscriber::default()),
        };
        let record = AuditRecord::new(
            AuditPoint::Check,
            janiform::AuditOutcome::Ok,
            std::time::SystemTime::now(),
        );
        TracingAuditSink.write(record).await
    }

    /// ADR-0047: a write's record names the caller, the tool and the store.
    #[test]
    fn the_tracing_sink_emits_the_caller_the_tool_and_the_store() {
        let mut record = AuditRecord::new(
            AuditPoint::Check,
            janiform::AuditOutcome::Ok,
            std::time::SystemTime::now(),
        );
        record.subject = Some(janiform::SubjectId::new("alice"));
        record.issuer = Some(janiform::IssuerId::new("https://idp.example"));
        record.decision = Some(Decision::Allow);
        record.action = Some(Action::new("remember"));
        record.resource = Some(Resource::new("Pali::Store", STORE_ID));
        let logs = crate::test_log::capture_logs("pali=info,warn", || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(TracingAuditSink.write(record))
                .unwrap();
        });
        for field in [
            "point=Check",
            "outcome=Ok",
            "subject=\"alice\"",
            "issuer=\"https://idp.example\"",
            "decision=Some(Allow)",
            "action=\"remember\"",
            "resource_type=\"Pali::Store\"",
            "resource_id=\"pali\"",
        ] {
            assert!(logs.contains(field), "{field} in {logs}");
        }
    }

    #[tokio::test]
    async fn the_tracing_sink_acknowledges_when_its_event_is_enabled() {
        for filter in ["pali=info,warn", "warn,pali::audit=info"] {
            assert!(tracing_sink_answer(Some(filter)).await.is_ok(), "{filter}");
        }
    }

    /// The sink cannot hand a record to a subscriber that would drop it, so
    /// it does not acknowledge it: the write it audits is refused.
    #[tokio::test]
    async fn the_tracing_sink_refuses_when_its_event_is_filtered_out() {
        for filter in [Some("warn"), Some("info,pali::audit=off"), None] {
            assert!(tracing_sink_answer(filter).await.is_err(), "{filter:?}");
        }
    }
}
