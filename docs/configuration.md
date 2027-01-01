# Configuration

Server options are available as command-line flags and environment variables.
Run `pali serve --help` against your installed version for the complete,
authoritative list.

Pali 0.19.0 replaces the former `MEMORY_MCP_*` prefix with `PALI_*` without
compatibility aliases. A process started with a known former variable exits
with an error naming its replacement instead of silently using a default;
unknown legacy-prefixed variables are reported only by count. Upgrade the
binary or container and its environment atomically. To roll back, restore both
the pre-0.19 artifact and its former environment names.

## Server

| Flag | Environment variable | Default | Purpose |
|---|---|---|---|
| `--bind` | `PALI_BIND` | `127.0.0.1:8080` | HTTP listener address |
| `--repo-path` | `PALI_REPO_PATH` | `~/.memory-mcp` | Git-backed memory repository |
| `--config` | `PALI_CONFIG` | `~/.config/memory-mcp/config.toml` | TOML config file for remote mapping and sibling-store topology; empty string disables config loading |
| `--mcp-path` | `PALI_PATH` | `/mcp` | Streamable HTTP MCP path |
| `--remote-url` | `PALI_REMOTE_URL` | unset | Git remote; omit for local-only mode |
| `--branch` | `PALI_BRANCH` | `main` | Branch used for push and pull |
| `--allowed-host` | `PALI_ALLOWED_HOST` | none | Additional accepted HTTP Host value; repeatable |
| `--require-remote-sync` | `PALI_REQUIRE_REMOTE_SYNC` | `false` | Make remote sync health affect readiness |
| `--recall-log-busy-timeout` | `PALI_RECALL_LOG_BUSY_TIMEOUT` | `5` | SQLite lock wait in seconds |
| `--health-stale-secs` | `PALI_HEALTH_STALE_SECS` | `0` | Mark inactive subsystems stale; 0 disables |

## Sessions and embedding work

| Flag | Environment variable | Default | Purpose |
|---|---|---|---|
| `--max-sessions` | `PALI_MAX_SESSIONS` | `100` | Maximum concurrent MCP sessions |
| `--session-rate-limit` | `PALI_SESSION_RATE_LIMIT` | `10` | New sessions per rate window; 0 disables |
| `--session-rate-window-secs` | `PALI_SESSION_RATE_WINDOW_SECS` | `60` | Session rate-limit window |
| `--idle-timeout-secs` | `PALI_IDLE_TIMEOUT_SECS` | `14400` | Session idle timeout; 0 disables |
| `--max-session-lifetime-secs` | `PALI_MAX_SESSION_LIFETIME_SECS` | `0` | Absolute session lifetime; 0 disables |
| `--embed-timeout-secs` | `PALI_EMBED_TIMEOUT_SECS` | `30` | Maximum time for one embedding call |
| `--embed-queue-size` | `PALI_EMBED_QUEUE_SIZE` | `64` | Bounded embedding-worker queue |

Builds with the `otlp` feature also expose `--otlp-required` and
`--otlp-optional` (and matching `PALI_*` variables) to select strict or
best-effort OTLP span export.

## Authentication

Authenticate to a private GitHub remote with the OAuth device flow:

```bash
pali auth login
pali auth status
```

Select storage explicitly when needed:

```bash
pali auth login --store keyring
pali auth login --store file
pali auth login --store stdout
```

Builds with the `k8s` feature also support `--store k8s-secret`.

At runtime, token resolution checks `PALI_GITHUB_TOKEN`, then the token
file, then the system keyring. Tokens are never accepted as CLI arguments.

This authentication config is for outbound Git synchronization. Federated
memory reads do not use it and never borrow a server credential.

## Auth plane

Off by default. `PALI_AUTH_PLANE` takes `none` or `janiform`; unset or empty
means `none`, and any other value stops startup. With `none`, Pali
authenticates no one, as before, and every setting below must be unset:
setting any of them to a non-empty value stops startup. A setting whose value
is the empty string counts as unset, in both modes, except
`PALI_AUTH_SESSION_TTL_SECS`: it must be a number when set, and an empty
value stops startup in both modes. A value that is not valid
UTF-8 stops startup in both modes. With `PALI_AUTH_PLANE=janiform`, all of the
required settings must be non-empty and valid and the provider reachable at
startup, or Pali does not start. See [security](security.md#the-janiform-auth-plane) for
what the plane does and does not promise.

| Variable | Flag | Required | Meaning |
|---|---|---|---|
| `PALI_AUTH_PLANE` | `--auth-plane` | | `none` (default; also when unset or empty) or `janiform` |
| `PALI_OIDC_ISSUER` | `--oidc-issuer` | yes | OpenID Connect issuer URL |
| `PALI_OIDC_CLIENT_ID` | `--oidc-client-id` | yes | the login client's id |
| `PALI_OIDC_CLIENT_SECRET` | (env only) | no | the login client's secret, for a confidential client |
| `PALI_OIDC_REDIRECT_URL` | `--oidc-redirect-url` | yes | an `https` URL, or an `http` one on a loopback host, that ends in `/<path>/callback`; login routes mount at `/<path>`. Write the path as a browser requests it: no `.` or `..` segment, no empty segment (`//`), none that begins with `:` or `*`, and no fragment |
| `PALI_ACCESS_TOKEN_PROFILE` | `--access-token-profile` | yes | `rfc9068`; `introspection` is not supported |
| `PALI_ACCESS_TOKEN_AUDIENCE` | `--access-token-audience` | yes | the audience bearer tokens must name, compared exactly: an `https` URL, or an `http` one on a loopback host, with no query or fragment; not the client id |
| `PALI_AUTH_SESSION_TTL_SECS` | `--auth-session-ttl-secs` | no | login session lifetime, default 28800 |

Browsers sign in at `/<path>/login` and receive a `__Host-` session cookie,
which requires HTTPS. A completed login or logout then sends the browser to
`/`, which Pali does not serve: the 404 there does not mean it failed.
Machine clients send `Authorization: Bearer <access token>` with each
request; the token must be an RFC 9068 JWT access token (`typ: at+jwt`)
issued for `PALI_ACCESS_TOKEN_AUDIENCE`.

A `POST` or `DELETE` on the MCP path that comes with the session cookie must
also have Pali's own `Origin`, the origin of `PALI_OIDC_REDIRECT_URL`, so that
URL must have the scheme, host and port people reach Pali at. A bearer request
needs no `Origin`.

Pali tells clients which provider to use in its protected resource metadata
(RFC 9728), at `/.well-known/oauth-protected-resource` followed by the path of
`PALI_ACCESS_TOKEN_AUDIENCE`: for `https://pali.example/mcp` it is
`https://pali.example/.well-known/oauth-protected-resource/mcp`. It needs no
credential. A gateway in front of Pali has to pass that path on.

## Federated sibling stores

Name this Pali instance and its trusted sibling MCP endpoints in the same TOML
file used for per-scope remotes:

```toml
store_id = "personal"
straddle_timeout_ms = 2000

[siblings]
fcc = "https://friends-collective-conscious.svc.echoes/mcp"
lcc = "https://collective-conscious.svc.echoes/mcp"
```

Then call `read` with `straddle: true` to query the local store and all
siblings concurrently. The response keeps each fragment under its `store_id`
and distinguishes `not_found`, `unreachable`, and `identity_unavailable`.
Ordinary `read` calls retain their existing response shape.

Sibling endpoints are topology, not authority. They must use HTTPS (except
loopback HTTP for tests) and cannot contain credentials, query parameters, or
fragments. A straddled request forwards the caller's inbound bearer token
opaquely to each configured sibling. Without that caller delegation, Pali
returns the local result, marks each sibling `identity_unavailable`, and makes
no sibling requests. With `PALI_AUTH_PLANE=janiform`, Pali never forwards a
caller's token and refuses `straddle: true` with an error.

## Embedding model

Pali computes embeddings locally with Candle and BGE-small-en-v1.5
(384 dimensions). Model files use the Hugging Face cache under `HF_HOME`.
`pali warmup` downloads them without starting the server.

A dedicated worker thread owns the embedding engine. The queue is bounded, and
a timed-out request does not permanently wedge the worker.

## Health endpoints

| Endpoint | Contract |
|---|---|
| `GET /healthz` | Liveness; returns 200 while the HTTP process is serving. |
| `GET /readyz` | Readiness; returns 200 or 503 with passive subsystem status. |
| `GET /version` | Build and version information. |

`/readyz` reports git, embedding, vector-index, and optional sync health without
performing I/O inside the probe handler. See [Deployment](deployment.md) for
Kubernetes manifests and operational guidance.
