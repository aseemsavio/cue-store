# cue-store

A multi-tenant temporal memory database for AI agents. One static Rust binary serves a
React UI, a versioned REST API, a Streamable HTTP MCP server, and an OAuth 2.1 bridge
for MCP clients. All state lives in Postgres, Qdrant, and Dgraph; embeddings come from
an external Text Embeddings Inference (TEI) service. Identity comes from your own OIDC
provider. No Redis, no ORM, no local state.

## What it stores

- **Memories** (fact, preference, event, skill, note): inline text with half-open temporal
  validity `[valid_from, valid_to)`. Updating a memory creates a new row that supersedes the
  old one, preserving history.
- **Bulk writes and imports**: bounded atomic batch create/delete for memories and
  documents, plus resumable Postgres-backed async import jobs. Bulk writes commit
  Postgres rows and Qdrant outbox entries together; background workers index them.
- **Graph relations**: subject-predicate-object relations with temporal validity, exposed
  separately under `/v1/graph/*` and MCP graph tools. Entities and predicates are resolved
  implicitly; relations supersede and version like memories.
- **Documents**: versioned titles/content/chunks with temporal validity. Replacing a version
  closes the previous version and keeps every prior version queryable by version number or
  `as_of`.
- **Hybrid retrieval**: Qdrant dense vectors (384d, `BAAI/bge-small-en-v1.5`) plus sparse BM25
  prefetch and RRF fusion (`RRF_K=60`), combined with lexical BM25/ILIKE fallback. Queries are
  tenant+user scoped and validity-filtered at `as_of`. Graph traversal lives under
  `/v1/graph/traverse`.
- **Memory token budgets**: query responses default to an 800-token budget estimate
  and include HMAC-signed pagination cursors.

## Screens

- **Login**: redirects to `/auth/login` for OIDC PKCE sign-in; shows error hints.
- **Search** (default `/`): unified read-only recall across every stored type. The search
  bar is the default landing view. Press Enter or use the submit button to search; the
  query and current page stay in the URL for reloads and sharing. Results combine
  memories (facts, preferences, events, skills, notes), graph entities and relations, and
  document passages with highlighted matches and Previous/Next pagination. Use `/` or
  `Cmd/Ctrl+K` to focus search. Document upload and writes remain API/MCP surfaces.
- **Graph** (`/graph`): infinite, pan-and-zoom knowledge graph canvas reachable from the
  graph icon in the top bar. Entity cards and predicate-labeled relations are laid out
  automatically; as you pan or zoom, visible entities are lazily expanded via
  `POST /v1/graph/traverse` and new nodes are placed around their neighbors without
  moving what you are looking at. Includes entity search, click-to-inspect details, and
  edge selection with validity and source metadata. Press `Cmd/Ctrl+K` or `/` to find an
  entity.
- **Storage** (`/storage`): read-only storage metrics for memories by kind, knowledge
  graph, entities, vectors, documents, versions, and chunks. Reachable from the user menu;
  the Cue Store logo and `/` shortcut return to Search.
- **Admin**: searchable tenant user list, impersonate button when
  `IMPERSONATION_ENABLED=true`, sticky impersonation banner with Exit.
- **User menu**: identity, Storage, Admin Users, and logout.

The UI uses the dark design tokens in [DESIGN.md](DESIGN.md) (near-black surfaces,
Spotify green accent, pill buttons, uppercase labels, no images, no em dashes).

## Quickstart (Docker Compose)

```bash
cp .env.example .env    # edit OIDC_* and secrets for real use
docker compose up -d --build
curl http://localhost:3000/healthz
curl http://localhost:3000/readyz
```

Compose starts Postgres 16, Qdrant v1.21.0, Dgraph v24.1.9, Zitadel v3 with its Console
on `127.0.0.1:8081`, the external TEI embedder (`ghcr.io/huggingface/text-embeddings-inference:cpu-1.8.2`,
model `BAAI/bge-small-en-v1.5`, published on `127.0.0.1:8082`), and the app on
`127.0.0.1:3000`. All ports bind to loopback. The TEI image is amd64-only; on arm64 hosts
use `EMBEDDING_MOCK=true` for local verification, or point `EMBEDDING_BASE_URL` at a remote
TEI service.

Bootstrap Zitadel with `scripts/setup-zitadel.sh`, which waits for Zitadel and prints the
console steps (org `homelab`, project `cue-store`, app `cue-store-web`, callback
`http://localhost:3000/auth/callback`).

## Local development without Compose

```bash
# Start Postgres/Qdrant/Dgraph (or use compose services)
cargo build --release --locked
EMBEDDING_MOCK=true \
DATABASE_URL=postgres://cue_store:cue_store@localhost:5432/cue_store \
QDRANT_URL=http://localhost:6333 DGRAPH_URL=http://localhost:8080 \
DISABLE_AUTH=true \
  ./target/release/cue-store
```

`DISABLE_AUTH=true` is a local dev bypass only; startup refuses it in production
(`APP_ENV=production` or an HTTPS `PUBLIC_ORIGIN`).

Web UI build (embedded at compile time with `rust-embed` from `web/dist`):

```bash
npm --prefix web ci
npm --prefix web run build
```

## AI agents and MCP

Point any MCP client at `https://your-host/mcp`:

```bash
claude mcp add --transport http cue-store https://your-host/mcp
```

```json
{
  "mcpServers": {
    "cue-store": { "url": "https://your-host/mcp" }
  }
}
```

```json
{
  "mcp": {
    "cue-store": { "type": "remote", "url": "https://your-host/mcp" }
  }
}
```

Tools (16): `remember`, `query`, `get_memory`, `list_memories`, `forget_memory`,
`create_document`, `add_document_version`, `get_document`, `delete_document`,
`remember_relations`, `query_graph`, `forget_relations`, `remember_memories`,
`forget_memories`, `create_documents`, `add_document_versions`.

MCP clients authenticate through the built-in OAuth 2.1 bridge: dynamic client
registration, PKCE S256, a browser consent screen, EdDSA access tokens, and rotating refresh
tokens. Unauthenticated `/mcp` calls return `401` with `WWW-Authenticate` pointing at
`/.well-known/oauth-protected-resource`. IdP Bearer tokens (JWT or RFC 7662 opaque) also
work directly. Pre-register a client with an exact callback using
`cue-store oauth-client add --name ... --redirect-uri ...`.

## Security

- OIDC token validation: EdDSA/RS256/ES256/PS256 via provider JWKS (refresh on unknown
  `kid`), issuer, expiry/nbf with 60s leeway, audience allowlist, `email_verified` required
  by default, tenant claim and permission/role union. See [docs/AUTH.md](docs/AUTH.md).
- Browser sessions: short-lived EdDSA access cookie plus rotating opaque refresh token
  family, `HttpOnly; Secure` (HTTPS, `__Host-` prefix for `Path=/` and `__Secure-` for
  `/auth`) `SameSite=Lax`, 30-day sliding idle
  with reuse detection that revokes the whole family and audits `session.reuse_detected`.
- Own signing keys: `JWT_KEYS` JSON array of `{kid, private_key_pkcs8_pem}` Ed25519 keys;
  first signs, all verify; `/.well-known/jwks.json` publishes public keys. Production
  requires `JWT_KEYS`; dev falls back to a persisted-file-free ephemeral dev key.
- Admin impersonation is opt-in (`IMPERSONATION_ENABLED=false` by default), admin-only,
  tenant-scoped, audited on start/stop, and ignored for non-admins.
- Security headers on every response; cookie-authenticated mutations require a same-origin
  `Origin`/`Referer`; `Cache-Control: no-store` on API/MCP/auth/OAuth responses; secrets and
  tokens are never logged. Error bodies always use `{"error","error_description"}`.

## Configuration

All configuration is environment variables. See [docs/CONFIGURATION.md](docs/CONFIGURATION.md)
for every variable, defaults, and limits. Core variables:

| Variable | Default | Purpose |
|---|---|---|
| `DATABASE_URL` | `postgres://cue_store:cue_store@localhost:5432/cue_store` | Postgres connection |
| `BIND_ADDR` | `0.0.0.0:3000` | Listen address |
| `PUBLIC_ORIGIN` | `http://localhost:3000` | Canonical origin; HTTPS enables production guards/HSTS/secure cookies |
| `APP_ENV` | `development` | `production` enables strict startup checks |
| `DISABLE_AUTH` | `false` | Local smoke bypass only; refused in production |
| `QDRANT_URL` / `QDRANT_COLLECTION` | `http://localhost:6333` / `memories_v1` | Qdrant endpoint/collection |
| `DGRAPH_URL` | `http://localhost:8080` | Dgraph HTTP endpoint |
| `EMBEDDING_BASE_URL` / `EMBEDDING_MODEL` / `EMBEDDING_DIM` | `http://localhost:8081` / `BAAI/bge-small-en-v1.5` / `384` | TEI embedder |
| `EMBEDDING_MOCK` | `false` | Deterministic local embeddings without TEI |
| `JWT_KEYS` | none (ephemeral dev key) | Ed25519 signing/verification keys JSON |
| `CURSOR_HMAC_SECRET` | dev placeholder | Signs pagination cursors; >=16 random chars in production |
| `ADMIN_EMAILS`, `OIDC_ADMIN_ROLES` | none / `admin` | Admin grants |
| `IMPERSONATION_ENABLED` | `false` | Opt-in admin impersonation |
| `METRICS_TOKEN` | none | Optional Bearer token for `/metrics` |

## Operations

cue-store is stateless: replicas share Postgres, Qdrant, and Dgraph, verify tokens with
`JWT_KEYS`, and coordinate cleanup work through Postgres
`FOR UPDATE SKIP LOCKED` jobs. `/healthz` is liveness with no dependency checks;
`/readyz` checks Postgres, Qdrant `/readyz`, Dgraph `/health`, and embedder `/health`
in parallel with a 2s cache and returns `503` while draining on SIGTERM. Request timeouts
default to 30s (300s for `POST /v1/documents*`); JSON bodies are capped by
`MAX_DOC_BYTES` plus 1 MiB.

More documentation:

- [API reference](docs/API.md)
- [Authentication and OAuth bridge](docs/AUTH.md)
- [Configuration reference](docs/CONFIGURATION.md)
- [Production deployment](docs/PRODUCTION.md)
- [Kubernetes manifests](deploy/k8s/NOTES.md)
- [Security policy](SECURITY.md)
- [Contributing](AGENTS.md) and [design system](DESIGN.md)

License: MIT ([LICENSE](LICENSE)).
