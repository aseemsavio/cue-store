# Configuration reference

All configuration is environment variables. Copy `.env.example` to `.env` for local
development. Production startup rejects `DISABLE_AUTH=true`, placeholder or short
`CURSOR_HMAC_SECRET` (<16 chars), missing `JWT_KEYS`, and `COOKIE_SECURE=false` on an
HTTPS origin.

## Core

| Variable | Default | Purpose |
|---|---|---|
| `DATABASE_URL` | `postgres://cue_store:cue_store@localhost:5432/cue_store` | Postgres connection string |
| `BIND_ADDR` | `0.0.0.0:3000` | Listen address |
| `PUBLIC_ORIGIN` | `http://localhost:3000` | Canonical external origin (no trailing slash). HTTPS enables production guards, HSTS, and secure cookie defaults |
| `APP_ENV` | `development` | Set `production` to enable strict startup checks even behind proxies. Legacy `ENVIRONMENT` fallback accepted |
| `DISABLE_AUTH` | `false` | Local dev bypass only; refused in production |
| `COOKIE_SECURE` | `true` when `PUBLIC_ORIGIN` is HTTPS | Secure cookies; `__Host-` for `Path=/`, `__Secure-` for `/auth`. HTTPS + `false` fails startup |

## OIDC web login

| Variable | Default | Purpose |
|---|---|---|
| `OIDC_ISSUER` | none | Browser-facing issuer URL (must match discovery `iss`) |
| `OIDC_ISSUER_INTERNAL` | none | In-cluster issuer URL for server-side calls, e.g. `http://zitadel:8080` in Compose |
| `OIDC_CLIENT_ID` | none | Client ID and expected token audience |
| `OIDC_CLIENT_SECRET` | none | Client secret |
| `OIDC_REDIRECT_URI` | `{PUBLIC_ORIGIN}/auth/callback` | Must exactly match a URI registered at the IdP |
| `OIDC_SCOPES` | `openid profile email offline_access` | Scopes requested at login |
| `OIDC_EXTRA_AUDIENCES` | none | Extra accepted token audiences, comma separated |
| `OIDC_ADMIN_ROLES` | `admin` | Exact role names granting admin, comma separated |
| `OIDC_ALLOW_UNVERIFIED_EMAIL` | `false` | Accept tokens without `email_verified=true`; not recommended |
| `OIDC_TENANT_CLAIM` | `tenant_id` | Claim carrying the tenant identifier |
| `OIDC_TENANT_FALLBACK_CLAIMS` | `org_id,urn:zitadel:iam:user:resourceowner:id,urn:zitadel:iam:org:id` | Fallback tenant claims, comma separated |
| `OIDC_PERMISSION_CLAIMS` | `scope,roles,permissions,groups,urn:zitadel:iam:org:project:roles` | Claims merged into the permission union |
| `OIDC_INTROSPECTION` | `true` | Allow opaque tokens via RFC 7662 introspection |

## JWT, sessions, and admins

| Variable | Default | Purpose |
|---|---|---|
| `JWT_KEYS` | none (ephemeral dev key) | JSON array of `{"kid":"...","private_key_pkcs8_pem":"-----BEGIN PRIVATE KEY-----..."}` Ed25519 keys. First signs, all verify. Required in production |
| `SESSION_ACCESS_MINUTES` | `30` | Browser access cookie/JWT lifetime (minutes, > 0) |
| `SESSION_IDLE_DAYS` | `30` | Refresh token sliding idle lifetime (days, > 0) |
| `SESSION_ABSOLUTE_DAYS` | `0` | Optional refresh family absolute lifetime cap (`0` disables) |
| `CURSOR_HMAC_SECRET` | dev placeholder | HMAC-SHA256 secret for pagination cursors. Production requires >= 16 non-placeholder characters |
| `ADMIN_EMAILS` | none | Comma-separated admin emails (case-insensitive) |
| `IMPERSONATION_ENABLED` | `false` | Opt-in admin impersonation (`X-Impersonate-*` headers and admin UI controls) |

Cookies are `HttpOnly; SameSite=Lax`; refresh cookie is `Path=/auth` and access cookie is
`Path=/`. When `COOKIE_SECURE=true`, the `Path=/` access cookie gets the `__Host-`
prefix and the `/auth`-scoped refresh/auth cookies get the `__Secure-` prefix.

## OAuth bridge (MCP clients)

| Variable | Default | Purpose |
|---|---|---|
| `OAUTH_ALLOWED_REDIRECT_ORIGINS` | none | Extra redirect origins for dynamic registration, comma separated (e.g. `https://cursor.example.com`). Loopback, custom schemes, and Claude's fixed callback are always allowed |
| `OAUTH_DCR_RATE_LIMIT_PER_HOUR` | `30` | Dynamic client registrations per IP per rolling hour (Postgres-backed; `0` disables) |
| `OAUTH_ACCESS_TOKEN_MINUTES` | `30` | OAuth bridge access token lifetime (minutes, > 0) |
| `OAUTH_REFRESH_IDLE_DAYS` | `30` | OAuth refresh token sliding idle lifetime (days, > 0) |
| `OAUTH_REFRESH_ABSOLUTE_DAYS` | `0` | Optional OAuth refresh family absolute cap (`0` disables) |

## Stores

| Variable | Default | Purpose |
|---|---|---|
| `QDRANT_URL` | `http://localhost:6333` | Qdrant HTTP endpoint |
| `QDRANT_API_KEY` | none | Optional `api-key` header |
| `QDRANT_COLLECTION` | `memories_v1` | Memories/chunks collection created on startup (dense 384 Cosine + sparse `bm25` + payload indexes) |
| `QDRANT_ENTITIES_COLLECTION` | `entities_v1` | Entity-card collection created on startup (dense 384 Cosine + sparse `bm25` + `tenant_id`/`entity_type`/`kind` indexes) |
| `DGRAPH_URL` | `http://localhost:8080` | Dgraph HTTP endpoint (Alpha `/alter`, `/mutate?commitNow=true`, `/query`) |
| `DGRAPH_AUTH_TOKEN` | none | Optional `X-Dgraph-AuthToken` header |
| `PG_MAX_CONNECTIONS` | `10` | Maximum Postgres pool connections per replica |

## Embedder

The app calls an external Text Embeddings Inference server (pinned image
`ghcr.io/huggingface/text-embeddings-inference:cpu-1.8.2`, model `BAAI/bge-small-en-v1.5`).

| Variable | Default | Purpose |
|---|---|---|
| `EMBEDDING_BASE_URL` | `http://localhost:8081` | TEI base URL (Compose uses `http://embedder:80`) |
| `EMBEDDING_MODEL` | `BAAI/bge-small-en-v1.5` | Model id sent to TEI `/embed` |
| `EMBEDDING_DIM` | `384` | Expected embedding dimension (1..4096) |
| `EMBEDDING_TIMEOUT_MS` | `10000` | Per-batch embedding timeout |
| `EMBED_BATCH` | `64` | Embedding batch size (1..64) |
| `EMBEDDING_MOCK` | `false` | Use deterministic hashed local embeddings; for tests without TEI |
| `READYZ_REQUIRE_EMBEDDER` | `true` | Include embedder `/health` in `/readyz`; set `false` only for local/mock setups |

Writes that need embeddings (`POST /v1/memories`, document create/version) return
`503 indexing_unavailable` if embedding fails. Queries degrade to lexical/sparse search
and report `"degraded": true`.

## Limits and retrieval

| Variable | Default | Purpose |
|---|---|---|
| `MAX_INLINE_TEXT_BYTES` | `8192` | Max inline memory text/derived triple text bytes |
| `MAX_DOC_BYTES` | `5242880` (5 MiB) | Max document content bytes; HTTP body limit is this plus 1 MiB |
| `MAX_CHUNKS` | `2000` | Max chunks per document version |
| `MAX_CHUNK_BYTES` | `32768` | Max chunk text bytes |
| `MAX_QUERY_LIMIT` | `100` | Max query `limit` (query default limit is `20`) |
| `RRF_K` | `60` | Reciprocal rank fusion constant |
| `QUERY_MIN_SCORE` | `0.55` | Minimum dense cosine score for Qdrant neighbors to enter hybrid fusion; lexical/sparse matches are unaffected |
| `ENTITY_SEARCH_LIMIT` | `5` | Maximum semantic entity seeds used by `POST /v1/graph/traverse` with `semantic: true` (1..20) |
| `ENTITY_SEARCH_MIN_SCORE` | `0.45` | Minimum dense cosine score for entity-name neighbors to enter hybrid fusion (0..1) |
| `DEFAULT_TOKEN_BUDGET` | `800` | Default query token budget estimate (`ceil(chars/4)`, min 1) |

List limits: memories and documents default `50`, maximum `100`. Cursors are HMAC-signed
and bound to the configured secret.

## Observability

| Variable | Default | Purpose |
|---|---|---|
| `LOG_FORMAT` | `json` | `json` or `pretty` |
| `LOG_LEVEL` | `info` | Tracing filter (`RUST_LOG` also honored) |
| `METRICS_TOKEN` | none | If set, `/metrics` requires `Authorization: Bearer <token>`. Unset leaves `/metrics` open |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | none | Enables OTLP trace export when non-empty |
| `OTEL_EXPORTER_OTLP_PROTOCOL` | `http/protobuf` | `grpc` selects tonic; otherwise HTTP |
| `OTEL_SERVICE_NAME` | `cue-store` | OTLP `service.name` |
| `OTEL_RESOURCE_ATTRIBUTES` | none | Extra `k=v,k2=v2` resource attributes |
| `OTEL_TRACES_SAMPLER` | `parentbased_always_on` | `always_on`, `always_off`, `traceidratio`, `parentbased_traceidratio` |
| `OTEL_TRACES_SAMPLER_ARG` | `1.0` | Sampler ratio argument |
| `CUE_STORE_VERSION` | build-time tag / crate version | Runtime override for UI, `/version`, `/metrics`, MCP version |
| `CUE_STORE_GIT_SHA` | none | Compile-time commit stamp |

## Zitadel local bootstrap

`ZITADEL_MASTERKEY` in `.env` is a local-dev-only value used by the bundled Zitadel
service in `docker-compose.yml`. Do not reuse it in production.
