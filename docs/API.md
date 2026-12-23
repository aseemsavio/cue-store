# API reference

cue-store serves a versioned REST API under `/v1`, a Streamable HTTP MCP endpoint at
`/mcp`, OIDC web auth under `/auth/*`, and an OAuth 2.1 bridge under `/oauth/*` and
`/.well-known/*`. The embedded React SPA is served at `/`.

All JSON request bodies reject unknown fields (`400 validation_error`). All errors —
REST, auth, OAuth, probe/readiness failures — use:

```json
{"error": "<code>", "error_description": "human-readable message"}
```

Every response carries `X-Request-Id` (supplied or generated) plus security headers.
API, MCP, auth, and token responses send `Cache-Control: no-store`. JSON request bodies
are capped at `MAX_DOC_BYTES + 1 MiB`.

## Authentication

Requests authenticate with either:

- `Authorization: Bearer <token>` — OIDC provider JWT, opaque token via RFC 7662
  introspection, or a cue-store OAuth bridge access token (`/mcp`), or
- the web access cookie from `/auth/callback` (or after `POST /auth/refresh`).

Browser mutations authenticated by cookie and without a Bearer token must send a
same-origin `Origin` or `Referer`. Foreign, `null`, or missing values return
`403 forbidden`. See [AUTH.md](AUTH.md).

### Error codes

| HTTP | `error` | Meaning |
|---|---|---|
| 400 | `validation_error` | Bad JSON, unknown field/parameter, invalid filter, bad cursor, `version` + `as_of` together |
| 401 | `unauthenticated` | Missing/invalid credentials or session; `WWW-Authenticate: Bearer realm="cue-store"` |
| 403 | `missing_tenant`, `insufficient_scope`, `forbidden` | No tenant claim, missing permission, non-admin admin route, cross-origin cookie mutation |
| 404 | `not_found` | Unknown or cross-tenant/cross-user resource or no version valid at `as_of` |
| 409 | `superseded`, `idempotency_mismatch` | Concurrent supersession/version conflict, or reused idempotency key with a different body |
| 413 | `payload_too_large` | Text/chunk/document/body exceeds configured limit |
| 429 | `rate_limited` | DCR per-IP hourly limit exceeded (`Retry-After` header) |
| 503 | `indexing_unavailable` | Embedding/store failure during a write, or draining server on `/v1/*` |
| 500 | `internal_error` | Unexpected server error (description is always `internal error`) |

`POST /v1/*` timeouts default to 30 seconds; `POST /v1/documents*` allow 300 seconds.

## Health and metadata

| Route | Response |
|---|---|
| `GET /healthz` | `200 text/plain` body `ok`; no dependency checks, always liveness |
| `GET /readyz` | `200`/`503` JSON `{"ready":bool,"checks":{"postgres":{...},"qdrant":{...},"dgraph":{...},"embedder":{...}}}`. Checks run in parallel with 1s timeouts and are cached 2s. Each check has `ok`, `latency_ms`, optional `skipped`/`error`. Returns `503` while draining |
| `GET /metrics` | Prometheus text. If `METRICS_TOKEN` is set, requires `Authorization: Bearer <token>` (or `X-Metrics-Token`), otherwise `401` |
| `GET /version` | `{"name":"cue-store","version":"...","git_sha"?:"...","public_origin":"..."}` |
| `GET /auth/config` | `{"oidc_enabled","disable_auth","impersonation_enabled","version","login_url"}` |
| `GET /.well-known/jwks.json` | Public EdDSA keys for cue-store-issued JWTs, `Cache-Control: public, max-age=300` |
| `GET /.well-known/oauth-protected-resource` and `/oauth-protected-resource/mcp` | `{"resource":"{PUBLIC_ORIGIN}/mcp","authorization_servers":["{PUBLIC_ORIGIN}"],"bearer_methods_supported":["header"],"scopes_supported":[...],"resource_name":"cue-store MCP"}` |
| `GET /.well-known/oauth-authorization-server` | OAuth bridge metadata (issuer, authorize/token/register/revoke endpoints, PKCE `S256`, auth methods, scopes) |

### Metrics

- `cue_store_build_info{version}`
- `process_resident_memory_bytes`, `process_cpu_seconds_total`
- `db_pool_connections{state="idle"|"size"}`
- `http_requests_total{method,route,status}`
- `http_request_errors_total{method,route,class}` (`4xx` or `5xx`)
- `http_probe_requests_total{route}` (`/healthz`, `/readyz`, `/metrics`)
- `http_request_duration_seconds_bucket/sum/count{method,route}`
- `auth_failures_total{reason}`
- `mcp_tool_calls_total{tool,status}`
- `memories_created_total`, `memories_deleted_total`, `queries_total`
- `documents_created_total`, `documents_deleted_total`
- `indexing_failures_total{store}` (`qdrant`, `dgraph`, `embedder`)
- `cleanup_failures_total`
- `embedder_requests_total{store,status}`

`route` is the matched Axum route pattern, never the raw path.

## `/v1` REST API

### Identity

`GET /v1/whoami` requires authentication (any valid token, no specific permission).

```json
{
  "user_id": "uuid",
  "actor_id": "uuid",
  "oidc_sub": "subject",
  "email": "you@example.com",
  "display_name": "You",
  "tenant_id": "tenant",
  "is_admin": false,
  "can_impersonate": false,
  "permissions": ["memories:read", "documents:read"],
  "via": "oauth|bearer|cookie|dev",
  "impersonating": null,
  "impersonating_email": null
}
```

When impersonating, `impersonating` is
`{"actor_id","actor_email","target_user_id","target_email"}`, `user_id`/`email` are the
target, and `impersonating_email` is the target email.

`GET /v1/admin/users?q=...` requires admin (`403 insufficient_scope` if the admin lacks
the admin grant/permission; non-admin gets `403 insufficient_scope`). `q` is optional
(<= 200 chars) and matches email, display name, or subject with `ILIKE`. Returns up to
100 users in the admin's tenant ordered `created_at DESC, id DESC`:

```json
{"users":[{"id":"uuid","email":"...","display_name":"...","oidc_sub":"...","tenant_id":"...","is_admin":true,"created_at":"RFC3339"}]}
```

### Storage metrics

`GET /v1/stats` requires authentication and returns counts scoped to the caller's tenant
and user (including historical memories and superseded document versions):

```json
{
  "memories": 12,
  "kinds": {"fact": 7, "preference": 2, "event": 1, "skill": 0, "note": 2},
  "relations": 4,
  "entities": 6,
  "documents": 3,
  "versions": 5,
  "chunks": 18,
  "vectors": 30
}
```

`relations` counts subject-predicate-object memories, `entities` counts distinct graph
entity IDs referenced by those memories, and `vectors` is an exact count of Qdrant points
for the scope (falling back to `memories + chunks` if Qdrant is unavailable).

### Memories

Permissions: `memories:read`, `memories:write`, `memories:delete`.

Kinds: `fact`, `preference`, `event`, `skill`, `note` (default `fact`). Temporal validity
is half-open `[valid_from, valid_to)`; `valid_from` defaults to now, `valid_to` is
optional (open-ended). `as_of` defaults to now.

#### Create — `POST /v1/memories`

```json
{
  "kind": "fact",
  "text": "The deploy window is Tuesday",
  "triple": {"subject": "deploy", "predicate": "window", "object": "Tuesday"},
  "valid_from": "2026-01-01T00:00:00Z",
  "valid_to": "2027-01-01T00:00:00Z",
  "supersedes": "uuid-of-previous-memory",
  "source": "runbook"
}
```

- Provide exactly one of `text` or `triple`. A triple also stores a derived text form.
- `text` / derived text max `MAX_INLINE_TEXT_BYTES` (`413 payload_too_large`).
- `supersedes` must be a visible memory in the same tenant/user. It is closed at the new
  memory's `valid_from` (`valid_to = valid_from`) and the new row links `supersedes_id`.
  If the previous memory was already superseded or has a conflicting validity window,
  returns `409 superseded`.
- Supports `Idempotency-Key` (see below).
- Returns `201` with a memory detail object (all fields, including `history`).

Memory detail fields:

| Field | Description |
|---|---|
| `id` | UUID |
| `kind` | Memory kind |
| `text` | Inline/derived text |
| `triple` | `{"subject","predicate","object","subject_id","object_id"}` or `null` |
| `valid_from`, `valid_to` | Half-open validity bounds (`valid_to` may be `null`) |
| `valid` | `{"from","to","as_of","is_valid"}` |
| `supersedes_id`, `superseded_by` | Supersession links (nullable UUIDs) |
| `source` | Optional source string |
| `created_at` | RFC 3339 timestamp |
| `history` | Array of `{id,kind,text,valid_from,valid_to,created_at,supersedes_id,superseded_by}` from oldest to newest in the chain |

#### List — `GET /v1/memories`

Query parameters: `kind`, `kinds` (comma separated), `predicate`, `entity` (entity name,
canonical text, or UUID), `source`, `as_of`, `limit` (default 50, 1..100), `cursor`,
`include`.

- Default `include` projects `kind,text,triple,valid,superseded_by,source,created_at` plus
  `id,valid_from,valid_to,supersedes_id`; `history` is excluded unless explicitly included.
- Allowed `include`: `kind,text,triple,valid,superseded_by,source,created_at,history`.
- Results are valid at `as_of`, filtered by tenant/user, ordered `created_at DESC, id DESC`.
- Cursors are opaque HMAC-signed values (`400 validation_error` if invalid/tampered).
- Returns `200 {"memories":[...],"next_cursor":"..."|null}`.

#### Get — `GET /v1/memories/{id}`

Query parameters: `include` (same allowed list, default all including `history`),
`as_of`. The memory row is returned regardless of current validity; `valid.is_valid`
reports validity at `as_of`, and `history` is the full supersession chain. `404` for
unknown or cross-tenant IDs.

#### Delete — `DELETE /v1/memories/{id}`

Hard deletes the memory from Postgres, Qdrant, and Dgraph. Returns `204`. External store
failures roll back and return `503 indexing_unavailable`.

### Query — `POST /v1/query`

Permissions: `memories:read`; includes that ask for `chunks` (including the default
include set) additionally require `documents:read`.

```json
{
  "q": "deploy window",
  "filters": {
    "entity": "deploy",
    "predicate": "window",
    "kinds": ["fact"],
    "ids": ["uuid"],
    "source": "runbook"
  },
  "temporal": {"as_of": "2026-06-01T00:00:00Z"},
  "include": ["memories", "triples", "paths", "chunks"],
  "limit": 20,
  "token_budget": 800,
  "cursor": "..."
}
```

- `q` optional; empty `q` is browse mode (recency-ordered, no external calls).
- `limit` default `20` (1..`MAX_QUERY_LIMIT`, default 100). `token_budget` default
  `DEFAULT_TOKEN_BUDGET` (800); estimate is `max(1, ceil(chars/4))`. The first ranked
  item is always included.
- `include` defaults to all of `memories`, `triples`, `paths`, `chunks`; projections are
  opt-in otherwise.
- Hybrid retrieval: Qdrant dense + sparse BM25 prefetch with RRF fusion (`RRF_K=60`),
  plus app-side lexical BM25 fused via RRF. Queries are tenant/user scoped and filter on
  `as_of` validity. Qdrant/graph/embedding failures degrade gracefully (`"degraded":true`)
  rather than failing the request.
- Response:

```json
{
  "query": "deploy window",
  "as_of": "RFC3339",
  "limit": 20,
  "token_budget": 800,
  "estimated_tokens": 42,
  "degraded": false,
  "truncated": false,
  "next_cursor": "..." ,
  "memories": [
    {"id":"...","kind":"fact","text":"...","triple":null,"valid":{"from":"...","to":null,"as_of":"...","is_valid":true},
     "superseded_by":null,"source":"...","created_at":"...","valid_from":"...","valid_to":null,"supersedes_id":null,"score":0.03}
  ],
  "triples": [
    {"memory_id":"...","subject":"deploy","predicate":"window","object":"Tuesday","kind":"fact"}
  ],
  "paths": [{"..." : "Dgraph traversal paths (up to 2 hops)"}],
  "chunks": [
    {"id":"...","chunk_id":"...","document_id":"...","doc_id":"...","version_id":"...","version":1,
     "chunk_no":0,"section":null,"title":"Runbook","text":"...","valid_from":"...","valid_to":null,"score":0.02}
  ]
}
```

`memories` is present only when included. `next_cursor` advances offset-based pagination
when more candidates exist. `truncated` is true when the token budget or `limit` cut
results off.

### Documents

Permissions: `documents:read`, `documents:write`, `documents:delete`.

Documents have versions with half-open temporal validity `[valid_from, valid_to)`.
Adding a version closes the previous version at the new version's `valid_from` and keeps
all prior versions/chunks. Content defaults to MIME `text/markdown`, is capped by
`MAX_DOC_BYTES`, chunks by `MAX_CHUNKS` and `MAX_CHUNK_BYTES`.

cue-store does not upload or parse binary office/PDF formats in the UI. Callers provide
either UTF-8 text content (chunked as plain text/Markdown) or explicit pre-chunked
`chunks`; `mime` is stored as version metadata. The web UI is read/delete only and lists
documents created through the API or MCP.

#### Create — `POST /v1/documents`

```json
{
  "title": "Runbook",
  "mime": "text/markdown",
  "content": "# Heading\n\nMarkdown content",
  "chunks": [{"chunk_no": 0, "text": "...", "section": "Intro"}],
  "valid_from": "2026-01-01T00:00:00Z"
}
```

- Provide exactly one of `content` or `chunks`. Content is automatically chunked
  (headings carry `section`); explicit chunks require unique non-negative `chunk_no`.
- Supports `Idempotency-Key`.
- Returns `201` with a document detail (version 1, `status: "current"`).

#### Add version — `POST /v1/documents/{doc_id}/versions`

Body fields: `content` or `chunks` (exactly one), optional `valid_from`. Supports
`Idempotency-Key`. Returns `201` with the document detail for the newly-created version
(`status: "current"` if it is the current version).

#### List — `GET /v1/documents`

Query parameters: `limit` (default 50, 1..100), `cursor`, `include` (validated against
document detail fields; list rows are fixed). Ordered `created_at DESC, id DESC`.
Returns:

```json
{
  "documents": [
    {"id":"uuid","title":"...","mime":"text/markdown","current_version":2,
     "created_at":"...","valid_from":"...","valid_to":null,"updated_at":"..."}
  ],
  "next_cursor": null
}
```

#### Get — `GET /v1/documents/{doc_id}`

Query parameters: `version` (1+), `as_of` (RFC 3339), `include` (allowed:
`title,mime,current_version,version,status,valid,content,chunks,versions`). `version` and
`as_of` are mutually exclusive (`400 validation_error`). With neither, returns the
current version. With `as_of`, returns the version valid at that timestamp; if none,
`404`.

Response projections (all included unless `include` is supplied):

| Field | Description |
|---|---|
| `id` | Document UUID |
| `title`, `mime` | Version metadata |
| `current_version` | Latest version number |
| `version` | Selected version number |
| `status` | `current` if selected version == current version, else `historical` |
| `valid` | `{"from","to","as_of","is_valid"}` for the selected version |
| `content` | Selected version full content |
| `chunks` | `[{id,chunk_no,section,text,sha256}]` ordered by `chunk_no` |
| `versions` | `[{id,version,title,mime,valid_from,valid_to,created_at,current}]` ordered ascending |

#### Delete — `DELETE /v1/documents/{doc_id}`

Hard deletes the document, all versions, chunks, and external index entries. Returns
`204`; restores/returns `503 indexing_unavailable` on external failure.

### Idempotency

`POST /v1/memories`, `POST /v1/documents`, and `POST /v1/documents/{doc_id}/versions`
honor `Idempotency-Key` (non-empty, <= 255 chars, no control characters). Keys are stored
in Postgres for 24 hours per tenant with a SHA-256 hash of the canonical JSON body.
Replaying the same key + body returns the stored status/body with header
`Idempotency-Replayed: true`. Reusing a key with a different body returns
`409 idempotency_mismatch`.

## MCP — `/mcp`

Streamable HTTP JSON-RPC 2.0 endpoint. `GET /mcp` returns a public discovery summary:

```json
{"name":"cue-store","version":"...","protocol":"streamable-http","protocolVersion":"2025-03-26",
 "tools":["remember","query","get_memory","list_memories","forget_memory","create_document","add_document_version","get_document","delete_document"],
 "protected_resource_metadata":"{PUBLIC_ORIGIN}/.well-known/oauth-protected-resource"}
```

`POST /mcp` requires Bearer auth (bridge token, OIDC token, or opaque token). Missing or
invalid credentials return `401` with
`WWW-Authenticate: Bearer resource_metadata="{PUBLIC_ORIGIN}/.well-known/oauth-protected-resource"`.
Supported JSON-RPC methods: `initialize`, `ping`, `tools/list`, `tools/call`; notifications
(`notifications/initialized`, `notifications/cancelled`, `notifications/progress`) return
`202`. Unknown tools return JSON-RPC error `-32602`; tool failures return a result with
`isError: true` and `structuredContent` containing the standard error body. Successful
calls include pretty-printed JSON text in `content[0].text` and the parsed object in
`structuredContent`.

Tool order and argument contracts (all reject unknown fields):

1. `remember` — same fields as create memory (requires `memories:write`). Returns memory detail.
2. `query` — same fields as `POST /v1/query` (requires `memories:read`, plus `documents:read` if chunks included).
3. `get_memory` — `{id, include?, as_of?}` (requires `memories:read`).
4. `list_memories` — `{kind?, kinds?, predicate?, entity?, source?, as_of?, limit?, cursor?, include?}` (requires `memories:read`).
5. `forget_memory` — `{id}` (requires `memories:delete`); returns `{"deleted":true,"id":"..."}`.
6. `create_document` — `{title, mime?, content?, chunks?, valid_from?}` (requires `documents:write`).
7. `add_document_version` — `{doc_id, content?, chunks?, valid_from?}` (requires `documents:write`).
8. `get_document` — `{doc_id, version?, as_of?, include?}` (requires `documents:read`).
9. `delete_document` — `{doc_id}` (requires `documents:delete`); returns `{"deleted":true,"id":"..."}`.

## Auth and OAuth routes

See [AUTH.md](AUTH.md) for full flows. Route summary:

- `GET /auth/login?return_to=/...` → redirect to OIDC authorization endpoint
- `GET /auth/callback` → OIDC callback, sets access/refresh cookies
- `POST /auth/refresh` → rotate refresh token and access cookie
- `POST /auth/logout` → revoke session family, clear cookies (`204`)
- `POST /oauth/register`, `GET/POST /oauth/authorize`, `POST /oauth/token`,
  `POST /oauth/revoke`

Static assets are served from `/`; unknown `/v1/*`, `/auth/*`, `/oauth/*`,
`/.well-known/*` paths and `/mcp` return JSON `404`.
