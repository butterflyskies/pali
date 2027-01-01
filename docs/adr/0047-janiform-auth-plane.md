# ADR-0047: The janiform auth plane, off unless configured

## Status
Accepted.

ADR-0045 is Forgejo's release-tag authority, and ADR-0046 is used by the
straddle-removal branch, so this decision takes 0047.

## Context
Pali's MCP endpoint authenticates no one (docs/security.md). Janiform, the
Lacuna library for identity, sessions, Cedar checks and audit, now has the
two pieces a host needs to be safe by default: `require_principal()`, a
layer that refuses a whole subtree's requests that carry no principal
(janiform ADR-0009), and required audit that returns an Allow the sink did
not acknowledge as an error (janiform ADR-0007, amended).

Pali is janiform's first real host. The work comes in two increments. This
decision is the first, authentication: a principal on every `/mcp` request,
MCP sessions bound to it, writes that fail closed on audit, and bearer
tokens told apart by purpose. Authorization from pali's own records is
increment 2.

The maintainer set three limits on it. Pali keeps working in its current
mode when the plane is not configured. `sync` stays as it is today. The
bearer path is for general OpenID Connect providers, not one provider's
token format.

## Decision
- **An explicit switch, off by default.** `PALI_AUTH_PLANE=none` (the
  default) builds the same router as before: the MCP service nested at the
  MCP path, no layer. `PALI_AUTH_PLANE=janiform` turns the plane on.
- **No silent downgrade.** Settings given without the switch, a missing or
  invalid setting, an unsupported token profile, or a provider that cannot
  be discovered at startup stop the process. A configured plane never runs
  in the unconfigured mode.
- **The guard is applied last on the finished subtree.** The `/mcp`
  subtree is assembled (one `nest_service`), and one `route_layer` call
  then applies, outermost first: a note of whether the request has an
  `Authorization` header, janiform's principal layer (which removes that
  header), the log of requests left without a principal, janiform's
  `require_principal()`, the check that a write by cookie has an `Origin`,
  and the MCP session binding.
  Tests run against that final assembly. The guard
  covers the subtree's routes when it is applied; nothing here claims to
  cover a route added later.
- **Bearer tokens: one named profile, RFC 9068.** The token profile is a
  required setting with one supported value, `rfc9068`: `typ` must be
  `at+jwt` or `application/at+jwt` (RFC 9068 §2.1: required, never
  skipped), `aud` must name the configured audience, which may not equal
  the login client id, `iss` must equal the configured issuer, the
  signature must verify with an asymmetric key from the provider's key set,
  `exp` and `nbf` hold, and every claim §2.2 requires is present. An ID
  token fails on `typ`, and on audience. `introspection` (RFC 7662, opaque
  tokens) is named and refused as unsupported. janiform's resource server
  does the checking (its ADR-0010), and names a resource by URL, so the
  configured audience must be an `https` URL, or an `http` one on a loopback
  host, with no query or fragment; any other stops startup.
- **A bearer decides alone.** A request with an `Authorization` header is
  judged on it alone: an invalid bearer is 401 with an RFC 6750 challenge.
  The cookie beside it is not read, so the two never combine and an invalid
  bearer never falls back to the cookie. Only a request with no such header
  is judged on its session cookie. janiform makes that choice, in the one
  layer its `layer_or_session()` gives.
- **A write by cookie comes from pali's own origin.** A browser sends the
  session cookie by itself, also for a page on a sibling domain. So the
  cookie is not read when the request has an `Origin` other than pali's own,
  the origin of `PALI_OIDC_REDIRECT_URL`; `null` is another origin. That
  answers 401. janiform lets a missing `Origin` through, since a browser
  sends none on an ordinary `GET`, so pali answers 403 to a request that came
  by cookie, has no `Origin`, and is not a `GET`, `HEAD`, `OPTIONS` or
  `TRACE`. On the MCP path that covers `POST` and `DELETE`. A `GET` there
  opens or resumes an event stream of the caller's own session and runs no
  tool. A request with a bearer token needs no `Origin`: a browser does not
  send a token by itself.
- **Clients can find the provider.** Pali serves janiform's protected
  resource metadata (RFC 9728), which names the audience and the issuer. It
  is merged at the root, outside the guard, because a client reads it before
  it has a token. Every 401 to a request without a principal names its URL
  in `WWW-Authenticate`.
- **MCP sessions are bound to issuer and subject.** The session an
  `initialize` opens is bound to its caller; another caller naming the
  session id gets 404, the answer rmcp gives for an unknown session. The
  binding table holds twice `--max-sessions` entries and drops the oldest
  by creation, not by last use; a dropped binding makes its session answer
  404, even one still in use that rmcp still holds, and the client opens a
  new one. That fails closed.
- **Writes are checked, so they are audited.** Before a memory-writing tool
  (`remember`, `note`, `edit`, `move`, `forget`) runs, pali asks janiform's
  `check()` whether the caller may perform it on the store, under
  `AuditMode::Required`. Only an acknowledged Allow lets it run. The policy
  permits every principal: increment 1 authorizes nothing new, and the check
  exists for its audit record. The record names the caller, the tool and the
  store, nothing from the request's arguments.
- **The sink is a seam.** The default sink emits a `tracing` event on target
  `pali::audit` and acknowledges it, or refuses it when the log filter
  disables that event, since the record would then reach no one. Where
  records go durably is an open decision; any `janiform::AuditSink` fits
  the seam. Login, callback and logout refuse with 503 when the sink
  refuses.
- **Janiform comes from crates.io, without its default feature.** That
  feature is an embedded SQLite store. Pali keeps logins in memory and does
  not use it, and the `libsqlite3-sys` it takes through sqlx would limit
  which `rusqlite` pali can take, since a build links only one.

### Alternatives considered
- **On whenever settings are present.** Simpler, but a typo in one variable
  name would leave a deployment that meant to be protected running open.
- **A bearer verifier in pali.** Rejected: janiform's `check()` takes only a
  caller janiform verified itself, and one verifier is easier to keep right
  than two.
- **Telling tokens apart by Dex's claims.** Rejected: the plane is for any
  OpenID Connect provider. A provider that does not mint `at+jwt` access
  tokens is not supported by this profile.
- **Audit without a check.** Writing records outside janiform would
  duplicate its audit contract; going through `check()` gets janiform's
  fail-closed rule for free and leaves increment 2 only the policy to
  change.

## Consequences
- Unconfigured, behaviour is unchanged: the access fixture (#408, #409)
  replays without a changed case through the same router builder `main`
  uses.
- Configured, every caller needs a login session or an RFC 9068 access
  token. Construct seats need a provider that issues `at+jwt` access tokens
  for pali's audience; one that does not cannot use the bearer path.
- Proved: MCP-session isolation. Not proved: isolation of memory content
  in reads, recall snippets, the combined index, list cursors or logs; any
  authenticated caller can still read and write every scope. `sync` is a
  cross-scope exception, not checked or audited (pali#390). Reads and recall
  feedback are authenticated, not audited.
- The metadata URL is on the audience's origin, at
  `/.well-known/oauth-protected-resource` followed by the audience's path. A
  gateway in front of pali has to pass that path on, without asking for a
  credential.
- A client that is not a browser and uses a session cookie has to send
  pali's own `Origin` with each `POST` and `DELETE`.
- The provider's keys are fetched again once they are 5 minutes old. If that
  keeps failing until they are 15 minutes old, every bearer token is refused
  until a fetch succeeds. Login sessions are not affected.
- Login sessions and MCP session bindings are in memory and do not survive
  a restart.
- Policy is checked per request; an operation already running is not
  stopped by a later change. Bearer tokens stay valid until they expire.
