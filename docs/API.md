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
  introspection, a cue-store OAuth bridge access token (`/mcp`), or a cue-store API key
  (`csk_...`), or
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
| 409 | `superseded`, `idempotency_mismatch`, `conflict` | Concurrent supersession/version conflict, reused idempotency key with a different body, duplicate space name, Default space mutation, or cross-space supersession |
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
  "via": "oauth|bearer|cookie|dev|api_key",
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

### API keys

Session-authenticated only (cookie or local dev bypass; API keys and OAuth bearer tokens
get `403 forbidden`, and impersonating sessions are rejected).

- `POST /v1/api-keys` — body `{"name","permissions":[...],"expires_in_days"?:1..365}`.
  Permissions must be a non-empty, duplicate-free subset of the caller's permissions.
  Returns `201` once with the secret:

```json
{"api_key":{"id":"uuid","name":"ci","prefix":"csk_<id>","permissions":["memories:read"],"created_at":"RFC3339","last_used_at":null,"expires_at":null,"revoked_at":null},"secret":"csk_<id>_<secret>"}
```

- `GET /v1/api-keys` — caller's own keys (up to 200, newest first); never includes secrets.
- `DELETE /v1/api-keys/{id}` — revokes the caller's key and returns `{"api_key":{...}}`
  (`404 not_found` if unknown or already revoked).

Keys are non-admin, cannot impersonate, and authenticate `/v1/*` and `/mcp` as
`Authorization: Bearer csk_...`. See [AUTH.md](AUTH.md).

### Storage metrics

`GET /v1/stats` requires authentication and returns counts scoped to the caller's tenant
and user (including historical memories and superseded document versions). Pass optional
`?space_id=<uuid>` to scope every count to one space; omit it for all spaces:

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

`relations` counts graph relations (stored as triple memories), `entities` counts distinct
graph entity IDs referenced by those relations, and `vectors` is an exact count of Qdrant points
for the scope (falling back to `memories + chunks` if Qdrant is unavailable).

### Spaces

Spaces are per-user collections for memories, relations, and documents. Every user has an
immutable `Default` space, created automatically, which is the write target when `space_id`
is omitted. A virtual `Global` view (the absence of `space_id`) reads across all spaces.
Entities are user-global and may be referenced from relations in any space.

All read endpoints accept optional `?space_id=<uuid>` (or body `space_id` where noted) to
scope results; omitting it spans all spaces. All write endpoints accept optional `space_id`;
an explicit unknown or foreign ID returns `404 not_found`. Cursors bind the requested
space filter, so reusing a cursor under a different `space_id` returns `400 validation_error`.
Superseding a memory, relation, or document version in another space returns `409 conflict`.

Space JSON: `{"id","name","description","is_default","created_at","updated_at"}`.
Names are unique per user (case-insensitive, max 100 chars); `description` is optional
(max 500 chars); `Global` is reserved; `Default` cannot be edited or deleted.

| Route | Body | Response |
|---|---|---|
| `GET /v1/spaces` | — | `200 {"spaces":[...]}` ordered Default first, then oldest first |
| `POST /v1/spaces` | `{"name","description"?}` | `201 {"space":{...}}` (`409 conflict` on duplicate name) |
| `GET /v1/spaces/{id}` | — | `200 {"space":{...}}` |
| `PATCH /v1/spaces/{id}` | `{"name"?, "description"?}` (at least one) | `200 {"space":{...}}`; Default returns `409 conflict` |
| `DELETE /v1/spaces/{id}` | — | `204`; cascades memories, relations, documents/versions/chunks and cleans Qdrant and Dgraph; Default returns `409 conflict` |

Space management requires only authentication (no extra permission beyond the caller's own
spaces). Creating, updating, and deleting spaces is audited.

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
  "valid_from": "2026-01-01T00:00:00Z",
  "valid_to": "2027-01-01T00:00:00Z",
  "supersedes": "uuid-of-previous-memory",
  "source": "runbook",
  "space_id": "uuid-of-space"
}
```

- `text` is required and must be non-empty; max `MAX_INLINE_TEXT_BYTES` (`413 payload_too_large`).
- Subject-predicate-object relations are written through the separate Graph API below.
- `space_id` defaults to the user's `Default` space when omitted.
- `supersedes` must be a visible memory in the same tenant/user and the same space. It is
  closed at the new memory's `valid_from` (`valid_to = valid_from`) and the new row links
  `supersedes_id`. If the previous memory was already superseded or has a conflicting
  validity window, returns `409 superseded`; a different space returns `409 conflict`.
- Supports `Idempotency-Key` (see below).
- Returns `201` with a memory detail object (all fields, including `history`).

Memory detail fields:

| Field | Description |
|---|---|
| `id` | UUID |
| `kind` | Memory kind |
| `text` | Inline/derived text |
| `valid_from`, `valid_to` | Half-open validity bounds (`valid_to` may be `null`) |
| `valid` | `{"from","to","as_of","is_valid"}` |
| `supersedes_id`, `superseded_by` | Supersession links (nullable UUIDs) |
| `source` | Optional source string |
| `space_id` | Space UUID |
| `created_at` | RFC 3339 timestamp |
| `history` | Array of `{id,kind,text,valid_from,valid_to,created_at,supersedes_id,superseded_by}` from oldest to newest in the chain |

#### List — `GET /v1/memories`

Query parameters: `kind`, `kinds` (comma separated), `source`, `space_id`, `as_of`, `limit`
(default 50, 1..100), `cursor`, `include`.

- Default `include` projects `kind,text,valid,superseded_by,source,created_at` plus
  `id,valid_from,valid_to,supersedes_id`; `history` is excluded unless explicitly included.
- Allowed `include`: `kind,text,valid,superseded_by,source,created_at,history`.
- Results are valid at `as_of`, filtered by tenant/user, ordered `created_at DESC, id DESC`.
- Cursors are opaque HMAC-signed values (`400 validation_error` if invalid/tampered).
- Returns `200 {"memories":[...],"next_cursor":"..."|null}`.

#### Get — `GET /v1/memories/{id}`

Query parameters: `include` (same allowed list, default all including `history`),
`as_of`, `space_id`. When `space_id` is supplied, a memory in another space returns `404`.
The memory row is returned regardless of current validity; `valid.is_valid`
reports validity at `as_of`, and `history` is the full supersession chain. `404` for
unknown or cross-tenant IDs.

#### Delete — `DELETE /v1/memories/{id}`

Optional query parameter `space_id` restricts deletion to that space (`404` otherwise).
Hard deletes the text memory from Postgres and Qdrant. Returns `204`. External store
failures roll back and return `503 indexing_unavailable`.

### Graph

Graph relations are stored in the same tenant/user-scoped temporal model as memories:
resolved entities and canonical predicates are stored in Postgres (`entities`, `predicates`,
`predicate_synonyms`) and mirrored to Dgraph. Relations are not returned by memory or query
endpoints. Permissions reuse `memories:read`, `memories:write`, `memories:delete`.

Entities are resolved by name (exact, alias, trigram >= 0.92) or created implicitly on
relation writes. Predicates are canonicalized through synonyms and auto-created when new.
`source` is optional (<= 256 chars), `valid_from` defaults to now, and validity is half-open
`[valid_from, valid_to)`.

#### Create relation — `POST /v1/graph/relations`

```json
{
  "subject": "Alice",
  "predicate": "works at",
  "object": {"id": "uuid-of-acme"},
  "valid_from": "2026-01-01T00:00:00Z",
  "valid_to": null,
  "supersedes": "uuid-of-previous-relation",
  "source": "crm",
  "space_id": "uuid-of-space"
}
```

`subject` and `object` accept a name string or `{"id": "uuid"}`. `space_id` defaults to
Default. Entities are user-global, so a relation in one space may reference an entity that
appears in another. `supersedes` closes the previous relation at the new `valid_from` and
returns `409 superseded` on conflicts (`409 conflict` when the previous relation is in a
different space). Supports `Idempotency-Key`. Returns `201`:

```json
{
  "id": "uuid",
  "subject": {"id": "uuid", "name": "Alice"},
  "predicate": "WORKS_AT",
  "object": {"id": "uuid", "name": "Acme"},
  "valid_from": "2026-01-01T00:00:00Z",
  "valid_to": null,
  "valid": {"from": "...", "to": null, "as_of": "...", "is_valid": true},
  "supersedes_id": null,
  "superseded_by": null,
  "source": "crm",
  "space_id": "uuid-of-space",
  "created_at": "..."
}
```

#### Batch create — `POST /v1/graph/relations/batch`

Body `{"relations": [ ... ], "space_id": "uuid"}` (1..100 items). The top-level `space_id`
is the fallback for items without their own; each item may override it. All-or-nothing: any
invalid item rejects the batch before durable writes. Embeds derived relation text, inserts rows, mirrors Qdrant and
Dgraph, and rolls back on index failure (`503 indexing_unavailable`). Supports
`Idempotency-Key`. Returns `201 {"relations":[...], "count": n}`.

#### List — `GET /v1/graph/relations`

Query parameters: `subject_id`, `object_id`, `predicate`, `source`, `space_id`, `as_of`,
`limit` (default 50, 1..100), `cursor`. Returns relations valid at `as_of`, ordered
`created_at DESC, id DESC`: `200 {"relations":[...], "next_cursor":"..."|null}`.

#### Delete — `DELETE /v1/graph/relations/{id}`

Optional query parameter `space_id` restricts deletion to that space. Hard deletes one
relation from Postgres, Qdrant, and Dgraph. Returns `204`; `404` for unknown or
cross-tenant/user IDs (or a different space); `503 indexing_unavailable` on external failure
with restore.

#### Batch delete — `POST /v1/graph/relations/batch-delete`

Body `{"ids": ["uuid", ...], "space_id": "uuid"?}` (1..100 unique IDs). Optional `space_id`
restricts deletion to that space. All-or-nothing; supports `Idempotency-Key`. Returns `200`:

```json
{
  "results": [{"index": 0, "id": "uuid", "status": "deleted"}],
  "batch_id": "uuid",
  "deleted": 1
}
```

#### Entities — `GET /v1/graph/entities`, `GET /v1/graph/entities/{id}`

List parameters: `q` (matches canonical name, display name, or aliases), `type`, `space_id`,
`limit` (default 50, 1..100), `cursor`, `semantic` (`true`/`false`, default `false`). With
`space_id`, only entities referenced by a relation in that space are listed. Returns
`{"entities":[{"id","type","canonical_name","display_name","aliases","created_at"}],"next_cursor"}`.
With `semantic=true`, `q` is searched via hybrid dense + sparse similarity over entity cards
(display name, aliases, type) instead of substring matching; results are score-ordered,
include a `score` field per entity (hybrid RRF fusion score), return `"next_cursor": null`
(cursors are rejected), and the response includes `"degraded": false|true` (true when the
query embedding fell back to sparse-only).
Entity vectors are stored in the tenant-scoped `entities_v1` collection and validated against
Postgres before returning, so stale/deleted points never surface. `semantic=true` requires
`q`; unknown or cross-tenant IDs return `404`. Get returns the entity plus `as_of` and active
`relations` for the caller (`space_id` scopes the relations; `limit` default 50, 1..100);
unknown or cross-tenant IDs return `404`.

#### Traverse — `POST /v1/graph/traverse`

```json
{
  "entity": "Alice",
  "depth": 1,
  "direction": "both",
  "predicate": "WORKS_AT",
  "as_of": "2026-06-01T00:00:00Z",
  "limit": 50,
  "space_id": "uuid-of-space",
  "semantic": false
}
```

`entity` accepts a name string or `{"id": "uuid"}`; `depth` is 1 or 2 (default 1),
`direction` is `out`, `in`, or `both` (default `both`), `limit` is 1..100. Traversal is
tenant/user and validity filtered via Dgraph; optional `space_id` limits traversal to
relations in that space. Returns
`{"entity":{"id","name"},"depth","direction","as_of","paths":[{"from","predicate","to","memory_id","kind","source","hops","direction","valid_from","valid_to"}]}`.

With `semantic: true`, `entity` must be a name string. The name is embedded and matched
against entity cards via hybrid dense + sparse search (top `ENTITY_SEARCH_LIMIT` seeds,
dense threshold `ENTITY_SEARCH_MIN_SCORE`), and traversal starts from all returned entity
seeds in score order. The response additionally includes
`"seeds":[{"id","name","score"}]` and `"degraded": false|true` (true when query embedding
fell back to sparse-only). `entity` is the top seed. If no entity matches, returns
`404 not_found`; IDs combined with `semantic: true` are rejected with `400`. Entity-card
vectors are indexed on entity creation through the outbox and backfilled for pre-existing
entities; deleted entities are removed from Qdrant and ghost points are filtered out.
Unknown entities return `404`; Dgraph failures return `503 indexing_unavailable`.

### Query — `POST /v1/query`

Permissions: `memories:read`; includes that ask for `chunks` (including the default
include set) additionally require `documents:read`.

```json
{
  "q": "deploy window",
  "filters": {
    "kinds": ["fact"],
    "ids": ["uuid"],
    "source": "runbook"
  },
  "temporal": {"as_of": "2026-06-01T00:00:00Z"},
  "include": ["memories", "chunks"],
  "limit": 20,
  "token_budget": 800,
  "cursor": "...",
  "space_id": "uuid-of-space"
}
```

- `q` optional; empty `q` is browse mode (recency-ordered, no external calls).
- `limit` default `20` (1..`MAX_QUERY_LIMIT`, default 100). `token_budget` default
  `DEFAULT_TOKEN_BUDGET` (800); estimate is `max(1, ceil(chars/4))`. The first ranked
  item is always included.
- `include` defaults to `memories` and `chunks`; projections are opt-in otherwise.
- `space_id` scopes retrieval to one space; omit it to search all spaces. A matching
  `filters.space_id` is also accepted, but a top-level `space_id` that disagrees with
  `filters.space_id` returns `400 validation_error`. Unknown/foreign spaces return `404`.
- Hybrid retrieval over text memories and document chunks: Qdrant dense + sparse BM25
  prefetch with RRF fusion (`RRF_K=60`), plus app-side lexical BM25 fused via RRF. Dense
  neighbors below `QUERY_MIN_SCORE` (default `0.55`) are excluded from fusion so unrelated
  queries can return empty lists; sparse BM25 and lexical matches are unaffected. Queries
  are tenant/user scoped and filter on `as_of` validity. Qdrant/embedding failures degrade
  gracefully (`"degraded":true`) rather than failing the request.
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
    {"id":"...","kind":"fact","text":"...","space_id":"...","valid":{"from":"...","to":null,"as_of":"...","is_valid":true},
     "superseded_by":null,"source":"...","created_at":"...","valid_from":"...","valid_to":null,"supersedes_id":null,"score":0.03}
  ],
  "chunks": [
    {"id":"...","chunk_id":"...","document_id":"...","doc_id":"...","version_id":"...","version":1,
     "chunk_no":0,"section":null,"title":"Runbook","text":"...","space_id":"...","valid_from":"...","valid_to":null,"score":0.02}
  ]
}
```

`memories` and `chunks` are present only when included. `next_cursor` advances offset-based pagination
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
  "valid_from": "2026-01-01T00:00:00Z",
  "space_id": "uuid-of-space"
}
```

- Provide exactly one of `content` or `chunks`. Content is automatically chunked
  (headings carry `section`); explicit chunks require unique non-negative `chunk_no`.
- `space_id` defaults to Default when omitted.
- Supports `Idempotency-Key`.
- Returns `201` with a document detail (version 1, `status: "current"`).

#### Add version — `POST /v1/documents/{doc_id}/versions`

Body fields: `content` or `chunks` (exactly one), optional `valid_from` and `space_id`.
Supplying `space_id` for a document in another space returns `409 conflict`. Supports
`Idempotency-Key`. Returns `201` with the document detail for the newly-created version
(`status: "current"` if it is the current version).

#### List — `GET /v1/documents`

Query parameters: `limit` (default 50, 1..100), `cursor`, `include` (validated against
document detail fields; list rows are fixed), `space_id`. Ordered `created_at DESC, id DESC`.
Returns:

```json
{
  "documents": [
    {"id":"uuid","title":"...","mime":"text/markdown","current_version":2,
     "created_at":"...","valid_from":"...","valid_to":null,"updated_at":"...","space_id":"..."}
  ],
  "next_cursor": null
}
```

#### Get — `GET /v1/documents/{doc_id}`

Query parameters: `version` (1+), `as_of` (RFC 3339), `include` (allowed:
`space_id,title,mime,current_version,version,status,valid,content,chunks,versions`), `space_id`
(mismatched space returns `404`). `version` and
`as_of` are mutually exclusive (`400 validation_error`). With neither, returns the
current version. With `as_of`, returns the version valid at that timestamp; if none,
`404`.

Response projections (all included unless `include` is supplied):

| Field | Description |
|---|---|
| `id` | Document UUID |
| `space_id` | Space UUID |
| `title`, `mime` | Version metadata |
| `current_version` | Latest version number |
| `version` | Selected version number |
| `status` | `current` if selected version == current version, else `historical` |
| `valid` | `{"from","to","as_of","is_valid"}` for the selected version |
| `content` | Selected version full content |
| `chunks` | `[{id,chunk_no,section,text,sha256}]` ordered by `chunk_no` |
| `versions` | `[{id,version,title,mime,valid_from,valid_to,created_at,current}]` ordered ascending |

#### Delete — `DELETE /v1/documents/{doc_id}`

Optional query parameter `space_id` restricts deletion to that space. Hard deletes the
document, all versions, chunks, and external index entries. Returns `204`; restores/returns
`503 indexing_unavailable` on external failure.

### Bulk writes

Bulk endpoints are synchronous, bounded, and atomic: every item is validated and embedded
before the Postgres transaction opens; rows, outbox entries, and the idempotency record
commit together. Search indexes converge shortly after commit via the outbox worker
(Postgres reads are immediately consistent). Above the sync caps, use async imports.

All bulk delete endpoints accept 1..100 unique IDs, return `404 not_found` if any ID is
missing or outside the caller's tenant/user, and return:

```json
{"results":[{"index":0,"id":"uuid","status":"deleted"}],"batch_id":"uuid","deleted":1}
```

#### Memories — `POST /v1/memories/batch`

Body `{"memories":[ ... ], "space_id": "uuid"?}` (1..100 items). Each item matches
`POST /v1/memories` (`text` required, no `triple`), with top-level `space_id` as the fallback
for items without their own. Embeds all texts, commits rows and Qdrant outbox entries in one
transaction, enforces the same space/supersession rules, and supports `Idempotency-Key`.
Returns `201 {"memories":[projection...], "count": n}`.

#### Documents — `POST /v1/documents/batch`

Body `{"documents":[ ... ], "space_id": "uuid"?}` (1..25 items, max 500 chunks total). Each
item matches `POST /v1/documents` (top-level `space_id` is the fallback) and creates version
1. Supports `Idempotency-Key`. Returns `201 {"documents":[document detail...], "count": n}`.

#### Document versions — `POST /v1/documents/{doc_id}/versions/batch`

Body `{"versions":[ ... ], "space_id": "uuid"?}` (1..25 items, max 500 chunks total). Each
item matches `POST /v1/documents/{doc_id}/versions`; a top-level `space_id` must match the
document's space (`409 conflict` otherwise). Versions apply in order and must have strictly
increasing `valid_from` (`409 superseded` otherwise; the whole batch rolls back).
Supports `Idempotency-Key`. Returns `201` with the document detail for the newest version.

#### Deletes — `POST /v1/memories/batch-delete`, `POST /v1/documents/batch-delete`

Body `{"ids":["uuid", ...], "space_id": "uuid"?}`. Optional `space_id` restricts deletion
to that space (`404` if any ID is outside it). Deletes rows atomically and enqueues Qdrant
cleanup in the same transaction. Supports `Idempotency-Key`.

### Async imports

Large loads use resumable Postgres-backed jobs processed by background workers with
per-item status and leases. Jobs are chunked per item, so a pod shutdown or crash resumes
unfinished items without duplicating completed ones.

#### Enqueue — `POST /v1/imports`

```json
{"kind": "memories", "memories": [ ... ], "space_id": "uuid-of-space"}
```
or
```json
{"kind": "documents", "documents": [ ... ], "space_id": "uuid-of-space"}
```

Provide exactly the array matching `kind` (1..5000 items). Optional top-level `space_id` is
validated and used as the fallback space for each item (items may carry their own). Requires `memories:write` for
`memories` jobs or `documents:write` for `documents` jobs. Supports `Idempotency-Key`.
Returns `202`:

```json
{"id":"uuid","kind":"memories","status":"queued","total":2,"processed":0,"failed":0,
 "created_at":"...","updated_at":"..."}
```

#### Status — `GET /v1/imports/{id}`

Requires the read permission for the job kind; unknown/cross-tenant IDs return `404`.
`status` is `queued`, `running`, `completed`, or `completed_with_errors`. Returns
processed/failed counts and up to 50 per-item `errors` (`{"index","error"}`). Created
records are visible through the normal memory/document endpoints.

### Idempotency

`POST /v1/memories`, `POST /v1/documents`, `POST /v1/documents/{doc_id}/versions`,
`POST /v1/memories/batch`, `POST /v1/memories/batch-delete`, `POST /v1/documents/batch`,
`POST /v1/documents/{doc_id}/versions/batch`, `POST /v1/documents/batch-delete`,
`POST /v1/imports`, `POST /v1/graph/relations`, `POST /v1/graph/relations/batch`, and
`POST /v1/graph/relations/batch-delete` honor `Idempotency-Key` (non-empty, <= 255 chars, no control characters). Keys are stored
in Postgres for 24 hours per tenant with a SHA-256 hash of the canonical JSON body.
Replaying the same key + body returns the stored status/body with header
`Idempotency-Replayed: true`. Reusing a key with a different body returns
`409 idempotency_mismatch`.

## MCP — `/mcp`

Streamable HTTP JSON-RPC 2.0 endpoint. `GET /mcp` returns a public discovery summary:

```json
{"name":"cue-store","version":"...","protocol":"streamable-http","protocolVersion":"2025-03-26",
 "tools":["remember","query","get_memory","list_memories","forget_memory","create_document","add_document_version","get_document","delete_document","remember_relations","query_graph","forget_relations","remember_memories","forget_memories","create_documents","add_document_versions","create_space","list_spaces","update_space","delete_space"],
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

All existing tools accept an optional `space_id` argument with the same semantics as REST
(omitted reads span all spaces; omitted writes target Default; item-level `space_id` takes
precedence over batch-level `space_id`). Relations accept `space_id` at the tool level and
use the same same-space supersession rules.

1. `remember` — same fields as create memory (text only; requires `memories:write`) plus optional `space_id`. Returns memory detail.
2. `query` — same fields as `POST /v1/query` (requires `memories:read`, plus `documents:read` if chunks included) including optional `space_id`.
3. `get_memory` — `{id, include?, as_of?, space_id?}` (requires `memories:read`).
4. `list_memories` — `{kind?, kinds?, source?, as_of?, limit?, cursor?, include?, space_id?}` (requires `memories:read`).
5. `forget_memory` — `{id, space_id?}` (requires `memories:delete`); returns `{"deleted":true,"id":"..."}`.
6. `create_document` — `{title, mime?, content?, chunks?, valid_from?, space_id?}` (requires `documents:write`).
7. `add_document_version` — `{doc_id, content?, chunks?, valid_from?, space_id?}` (requires `documents:write`).
8. `get_document` — `{doc_id, version?, as_of?, include?, space_id?}` (requires `documents:read`).
9. `delete_document` — `{doc_id, space_id?}` (requires `documents:delete`); returns `{"deleted":true,"id":"..."}`.
10. `remember_relations` — `{relations:[{subject, predicate, object, valid_from?, valid_to?, supersedes?, source?, space_id?}], space_id?}` (1..100, requires `memories:write`). `subject`/`object` accept a name string or `{"id"}`; returns `{"relations":[...], "count":n}`.
11. `query_graph` — `{entity, depth?, direction?, predicate?, as_of?, limit?, space_id?, semantic?}` (requires `memories:read`); same semantics and response as `POST /v1/graph/traverse`.
12. `forget_relations` — `{ids:[uuid], space_id?}` (1..100, requires `memories:delete`); returns `{"deleted":[...], "count":n}`; missing/cross-user IDs reject the whole call.
13. `remember_memories` — `{memories:[{kind?, text, valid_from?, valid_to?, supersedes?, source?, space_id?}], space_id?}` (1..100, requires `memories:write`); same semantics as `POST /v1/memories/batch`.
14. `forget_memories` — `{ids:[uuid], space_id?}` (1..100, requires `memories:delete`); same semantics as `POST /v1/memories/batch-delete`.
15. `create_documents` — `{documents:[{title, mime?, content?, chunks?, valid_from?, space_id?}], space_id?}` (1..25, requires `documents:write`); same semantics as `POST /v1/documents/batch`.
16. `add_document_versions` — `{doc_id, versions:[{content?, chunks?, valid_from?, space_id?}], space_id?}` (1..25, requires `documents:write`); same semantics as `POST /v1/documents/{doc_id}/versions/batch`.
17. `create_space` — `{name, description?}` (requires authentication only); returns `{"space":{...}}`.
18. `list_spaces` — `{}`; returns `{"spaces":[...]}`.
19. `update_space` — `{id, name?, description?}` (at least one; Default returns error); returns `{"space":{...}}`.
20. `delete_space` — `{id}`; cascades and cleans all stores; Default returns error; returns `{"deleted":true,"id":"..."}`.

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
