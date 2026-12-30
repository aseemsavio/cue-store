# AGENTS.md

Guidance for coding agents working in this repository.

## Architecture (do not change lightly)

- Single Rust crate/binary (`cue-store`, Axum) with `#![deny(clippy::unwrap_used, clippy::expect_used)]`.
  Serves the embedded React SPA at `/`, REST at `/v1/*`, MCP Streamable HTTP at `/mcp`,
  OIDC web auth at `/auth/*`, and the OAuth 2.1 bridge at `/oauth/*` and `/.well-known/*`.
- Frontend: React + Vite + Lucide in `web/`, embedded with `rust-embed` from `web/dist`
  at compile time. Build with `npm --prefix web run build`. Design: `DESIGN.md`
  (dark Spotify-inspired tokens, pill buttons, uppercase labels, no images, no em dashes).
- Storage: Postgres 16 (schema in `migrations/`, forward-only, idempotent), Qdrant v1.21.0
  (`memories_v1`: dense 384 Cosine + sparse `bm25` + payload indexes, Query API RRF prefetch;
  `entities_v1`: same shape for tenant-scoped entity cards), Dgraph v24.1.9 (entities + memory
  graph traversal), external TEI embedder
  (`BAAI/bge-small-en-v1.5`, app-side BM25 hashing 2^18, k1 1.2, b 0.75).
- Auth: OIDC only. Cookie session for web (EdDSA access cookie + rotating refresh family),
  Bearer for API/MCP, OAuth 2.1 bridge for MCP clients. No built-in passwords.
  `DISABLE_AUTH=true` is the only bypass and is refused in production.
- Stateless replicas: all state in Postgres/Qdrant/Dgraph; JWT keys in `JWT_KEYS`; cleanup
  via Postgres `FOR UPDATE SKIP LOCKED`; no Redis, no custom embedder crate.

## Hard constraints

- Do not break API response shapes, error codes, or MCP tool names/order:
  `remember`, `query`, `get_memory`, `list_memories`, `forget_memory`, `create_document`,
  `add_document_version`, `get_document`, `delete_document`. Additive changes only.
- All request DTOs use `deny_unknown_fields`; errors are
  `{"error":"<code>","error_description":"..."}` with `X-Request-Id`.
- Temporal validity is half-open `[valid_from, valid_to)`; supersession/versioning keeps
  history and returns conflicts (`409 superseded`). `as_of` and `version` are mutually
  exclusive on document detail.
- Query defaults: limit 20, token budget 800 (first item always included), include all
  projections when omitted, RRF k=60, HMAC-signed cursors. Memory list default limit 50 max
  100; document list default 50 max 100. Projections are opt-in via `include`.
- Tenant isolation: every Postgres query filters `tenant_id` and `user_id`; Qdrant filters
  tenant+user+validity; Dgraph filters tenant. Cross-tenant access returns 404.
- Admin impersonation: opt-in via `IMPERSONATION_ENABLED`, admin-only, resolves target in the
  admin's tenant, audits start/stop, ignored for non-admins. Non-admin `/v1/admin/users` -> 403.
- Never log tokens, cookies, passwords, secrets, or user identifiers in metric labels. Use
  matched route labels only. Never unwrap/expect/panic in request paths.
- Keep security headers, same-origin cookie mutation checks, `Cache-Control: no-store`,
  body limits, outbound HTTP timeouts, and parameterized SQL intact.

## Local commands

```bash
npm --prefix web ci && npm --prefix web run build   # web/dist is embedded at compile time
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --locked
docker compose up -d --build                        # app :3000, Zitadel :8081, TEI :8082, db :5432
curl http://localhost:3000/healthz
```

Smoke tests against a `DISABLE_AUTH=true` instance with mock embeddings:

```bash
docker build -t cue-store:local .
BASE_URL=http://localhost:3000 python3 tests/smoke.py
python3 tests/oauth_flow.py http://localhost:3000
```

E2E: `web/e2e/cue.spec.ts` (Playwright, desktop + mobile). Multi-replica:
`tests/test_multi_replica.py` against two or more base URLs.

## Verification bar

Run before declaring done: fmt, clippy, unit tests, web build, smoke, OAuth flow,
Playwright desktop + mobile, multi-replica check where available, and image size gate
(`<= 15 MiB` uncompressed). Validate compose config and k8s YAML. Fix and rerun.

## Docs map

- `README.md` overview, quickstart, feature tour
- `docs/CONFIGURATION.md` every environment variable and default
- `docs/PRODUCTION.md` TLS proxy, secrets, backups, scraping, OTEL, k8s
- `docs/AUTH.md` OIDC, permissions, roles, sessions, OAuth bridge
- `docs/API.md` REST + MCP + endpoint/schema reference
