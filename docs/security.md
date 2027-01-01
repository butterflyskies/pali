# Security

## Security boundaries

Pali keeps inference and derived search indexes local. Memories remain
plaintext Markdown in the managed git repository, and their content leaves the
machine only when an operator deliberately configures and invokes GitHub sync.

Namespace scopes organize retrieval; they are not access-control boundaries.

By default (`PALI_AUTH_PLANE=none`) the MCP HTTP endpoint does not
authenticate clients, so keep the default loopback binding or place a
remotely exposed endpoint behind an authenticated TLS gateway and appropriate
network policy.

## The janiform auth plane

With `PALI_AUTH_PLANE=janiform` (ADR-0047, settings in
[configuration](configuration.md#auth-plane)):

- **Every request under the MCP path needs a principal**: a janiform login
  session (cookie), or a bearer access token valid under RFC 9068 (`typ`
  `at+jwt`, the configured audience, the configured issuer, a signature from
  the provider's key set, unexpired). An OpenID Connect ID token is refused.
  A request carrying a bearer is judged on it alone: an invalid bearer is
  401 even beside a valid session cookie. A login from a provider other than
  the configured one is no principal. `/healthz`, `/readyz`, `/version`,
  the login routes and the protected resource metadata stay public.
- **A write by session cookie needs Pali's own `Origin`**, the origin of
  `PALI_OIDC_REDIRECT_URL`. A browser sends the cookie by itself, also for a
  page on a sibling domain. With another `Origin`, or `null`, the cookie is
  not read and the answer is 401. With no `Origin`, a `POST` or `DELETE` by
  cookie is 403; a `GET` is let through, and only opens or resumes an event
  stream of the caller's own session. A request with a bearer token needs no
  `Origin`.
- **Clients can find the provider.** Pali serves its protected resource
  metadata (RFC 9728), which names the audience and the issuer, to anyone.
  A 401 on the MCP path names its URL in `WWW-Authenticate`.
- **An MCP session is bound to the caller that opened it** (issuer and
  subject). Another caller naming its `Mcp-Session-Id` gets 404, as for an
  unknown session, and cannot use or end it. The binding table holds twice
  `--max-sessions` entries and drops the oldest by creation, not by use, so
  a long-lived session still in use can lose its binding and answer 404;
  its client opens a new session. That fails closed.
- **Each memory write is checked and audited** (`remember`, `note`, `edit`,
  `move`, `forget`): the write runs only after the audit sink acknowledged
  the check's Allow. A refused or failed audit write refuses the operation.
- **Each refusal is logged at `warn`**, so the default log filter shows it: a
  request with a bad credential or none, a write by cookie with no `Origin`,
  a session id that is not the caller's, and a write that policy or audit
  refused. The line says why, and never holds the token, the cookie or the
  session id. For a bearer it says only that the token was refused; janiform
  says which check failed, at `debug`
  (`RUST_LOG=pali=info,janiform=debug,warn`).
- **A configured plane never runs open.** Missing or invalid settings, an
  unsupported token profile, settings given without the switch, or a
  provider that cannot be discovered stop startup.

**Rolling back is not covered.** A Pali release from before the auth plane
does not know `PALI_AUTH_PLANE` or the settings beside it: run with them
still set, it ignores them and serves the MCP path to anyone. Nothing in the
new release can prevent that. After any deploy or rollback of a deployment
that sets `PALI_AUTH_PLANE=janiform`, check that a request to the MCP path
with no credential answers 401, for example:

```sh
curl -s -o /dev/null -w '%{http_code}\n' -X POST https://pali.example/mcp
# 401
```

What it does **not** promise yet:

- **Isolation of memory content.** Any authenticated caller can still read,
  recall, list and write every scope, as every caller could before. The
  plane proves MCP-session isolation only: not isolation in recall snippets,
  the combined recall index, list cursors or logs.
- **`sync`** is a cross-scope exception: it pushes and pulls every scope with
  the server's one credential, for any authenticated caller, and is not
  checked or audited by the plane (pali#390).
- **Reads and recall feedback** (`read`, `recall`, `list`, `mark_applied`,
  `batch_mark_applied`, `recall_stats`) are authenticated, not checked or
  audited.
- **Durable audit.** The default sink emits each record as a `tracing`
  event on target `pali::audit` at `INFO`; its acknowledgement means the
  record was handed to the subscriber, not stored. When the log filter
  disables that event (for example `RUST_LOG=warn`), the sink refuses the
  record instead, so every write is refused: keep `pali::audit` at `INFO`
  or finer. Where audit records go durably is open.
- **Revocation.** Logout ends that login session at once. A bearer access
  token stays valid until it expires; stopping new tokens is the provider's
  job. Policy is checked per request, so an operation already running is not
  stopped by a later change.
- **Bearer access through a long provider outage.** When the provider's keys
  cannot be fetched for 15 minutes, every bearer token is refused until they
  can.
- **Sessions do not survive a restart**; login sessions are kept in memory.

## Credentials and local files

GitHub tokens are resolved from `PALI_GITHUB_TOKEN`, an owner-readable
token file, or the system keyring. Kubernetes deployments can inject a token
from a Secret through the environment variable. The CLI does not accept tokens
as arguments, and credentials are not written to the memory repository. On
Unix, the file store creates its directory with mode `0o700` and token file
with mode `0o600`; Pali also sets process umask `0o077` before creating
files so group and other permissions are masked off by default.

## Input and repository safety

Memory names, content size, and nesting depth are validated at input
boundaries. Content is capped at 1 MiB and names at three path components.
Repository access rejects path traversal and symlink-based escapes, including
no-follow file opens on supported Unix targets. These checks protect the
managed repository; they do not turn scopes into authorization policy.

## Container hardening

The provided image runs as the non-root `pali` user (UID 1000). The
provided Kubernetes deployment adds controls that the image alone cannot
enforce: `runAsNonRoot`, a read-only root filesystem, disabled privilege
escalation, all Linux capabilities dropped, the `RuntimeDefault` seccomp
profile, and separate runtime and token-bootstrap service accounts. Review and
preserve those settings when adapting the manifests.

The persistent memory repository and any writable caches still need writable
volumes with deployment-appropriate access controls. See
[Deployment](deployment.md) for the concrete manifests and operational notes.

## Supply-chain evidence and audit

External GitHub Actions used by the repository are pinned to full commit SHAs.
CI-published GHCR images are accompanied by BuildKit provenance in the SLSA
predicate format and by SBOM attestations; this does not claim a particular
SLSA level, and local `docker build` output is not attested. Treat those
attestations as evidence to verify, not as a substitute for registry policy or
image-signature enforcement.

CI runs `cargo deny check` against RustSec advisories and the repository's
license, ban, and source policies. Release binaries are built with
`cargo-auditable`, embedding dependency metadata for later inspection. The
implementing controls are visible in the
[CI workflow](../.github/workflows/build.yml),
[image publishing workflow](../.github/workflows/publish-image.yml), and
[`deny.toml`](../deny.toml).

## Known limits

Without the auth plane, Pali has no application-layer client
authentication, authorization policy, or security audit log. With it, see
what [the auth plane](#the-janiform-auth-plane) does not promise yet. Recall feedback is local retrieval
telemetry, not an audit trail. Protect the endpoint, plaintext repository,
token, and remote using deployment controls appropriate to their sensitivity.
