# cue-store

**Cloud memory store for AI agents. Bring your own pipeline.**

Cue Store is a headless, multi-tenant memory store for AI agents. It stores temporal
memories, versioned documents, and a knowledge graph behind one API, exposed over **MCP**
and **REST**. It ships without an opinionated ingestion or agent-memory pipeline: your
coding agent, framework, or service decides what to extract, link, consolidate, and recall.

Most memory products bundle a pipeline with the store, leaving less room to customize.
Cue Store gives you the store, so agents keep full control while connecting over MCP with
a browser OAuth flow or REST with scoped API keys.

## Screenshots

One query blends memories, graph relations, and document passages:

![Cue Store unified search](docs/screenshots/search.png)

Temporal knowledge graph in the Global view across spaces, with entity inspection, focus mode, and lazy traversal:

![Cue Store knowledge graph](docs/screenshots/graph.png)

Storage dashboard with counts for memories, graph, entities, vectors, documents, and chunks:

![Cue Store storage dashboard](docs/screenshots/storage.png)

## Features

- **Spaces**: per-user spaces for memories, relations, and documents with an immutable
  Default space and a Global view across all spaces. Full CRUD in the web space selector,
  REST, and MCP; deleting a space cascades and cleans all stores.
- **MCP with OAuth 2.1**: Streamable HTTP at `/mcp`; 20 tools for memories, documents,
  graph relations, spaces, and batch writes. Built-in browser OAuth flow with dynamic client
  registration, PKCE S256, consent, EdDSA tokens, and rotating refresh tokens.
- **REST API with API keys**: `/v1/*` for tools and services. Scoped `csk_...` keys are
  non-admin, revocable, and expiring. OIDC bearer tokens work directly too.
- **Headless by design**: no bundled extraction, consolidation, or recall pipeline. Your
  agent owns the pipeline; Cue Store handles durable storage, temporal modeling, hybrid
  retrieval, and access.
- **Temporal primitives**: half-open `[valid_from, valid_to)` validity, supersession
  history, `as_of` queries, and versioned documents queryable by `version` or `as_of`.
- **Hybrid retrieval**: Qdrant dense vectors plus sparse BM25 with RRF fusion, lexical
  fallback, validity filtering, tenant and user isolation, token budgets, and HMAC-signed
  pagination cursors.
- **Knowledge graph**: subject-predicate-object relations with temporal validity and
  implicit entity resolution, vector-indexed entity cards for semantic entity search
  and graph entry, exposed by API, MCP, traversal, and interactive canvas.
- **Cloud-ready**: one static Rust binary with an embedded React UI. Stateless replicas,
  Postgres + Qdrant + Dgraph, external TEI embedder, Prometheus metrics, OpenTelemetry,
  no Redis, no ORM.
- **OIDC only**: no built-in passwords. Identity comes from your OIDC provider; claims
  and roles map to tenants, permissions, and admins.

## Quickstart (Docker Compose)

```bash
cp .env.example .env    # set OIDC_* and secrets for real use
docker compose up -d --build
curl http://localhost:3000/healthz
curl http://localhost:3000/readyz
```

Compose starts the app (`:3000`), Postgres 16, Qdrant, Dgraph, Zitadel (`:8081`), and TEI
(`:8082`) on loopback. Bootstrap Zitadel with `scripts/setup-zitadel.sh`, which prints the
console steps for org `homelab`, project `cue-store`, app `cue-store-web`, callback
`http://localhost:3000/auth/callback`.

The TEI image is amd64-only. On arm64 hosts, point `EMBEDDING_BASE_URL` at a remote TEI
service or set `EMBEDDING_MOCK=true` for local checks.

### Local development

```bash
npm --prefix web ci && npm --prefix web run build   # embedded at compile time
cargo build --release --locked

EMBEDDING_MOCK=true \
DATABASE_URL=postgres://cue_store:cue_store@localhost:5432/cue_store \
QDRANT_URL=http://localhost:6333 DGRAPH_URL=http://localhost:8080 \
DISABLE_AUTH=true ./target/release/cue-store
```

`DISABLE_AUTH=true` is a local dev bypass only; startup refuses it in production
(`APP_ENV=production` or an HTTPS `PUBLIC_ORIGIN`).

## Connect an agent (MCP)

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

MCP clients authenticate through the built-in OAuth 2.1 bridge: dynamic client
registration, PKCE S256, a browser consent screen, EdDSA access tokens, and rotating
refresh tokens. Unauthenticated `/mcp` calls return `401` with `WWW-Authenticate` pointing
at `/.well-known/oauth-protected-resource`. IdP bearer tokens also work, and clients can
be pre-registered with:

```bash
cue-store oauth-client add --name ... --redirect-uri ...
```

Tools (20): `remember`, `query`, `get_memory`, `list_memories`, `forget_memory`,
`create_document`, `add_document_version`, `get_document`, `delete_document`,
`remember_relations`, `query_graph`, `forget_relations`, `remember_memories`,
`forget_memories`, `create_documents`, `add_document_versions`, `create_space`,
`list_spaces`, `update_space`, `delete_space`.

## Use the API

```bash
curl -X POST "$CUE_STORE/v1/memories" \
  -H "Authorization: Bearer csk_..." \
  -H "Content-Type: application/json" \
  -d '{"kind":"fact","text":"The deploy window is Tuesday","source":"runbook"}'

curl -X POST "$CUE_STORE/v1/query" \
  -H "Authorization: Bearer csk_..." \
  -H "Content-Type: application/json" \
  -d '{"q":"deploy window","limit":5}'
```

Create API keys from a signed-in browser session with `POST /v1/api-keys`. Each key is
bound to your user and tenant, scoped to a subset of your permissions, non-admin, and
optionally expiring. The secret is shown once. Errors are always
`{"error","error_description"}` with `X-Request-Id`.

## Authentication

Authentication is **OIDC only**; cue-store has no password database.

- **Web**: Authorization Code + PKCE against your OIDC provider, short-lived EdDSA access
  cookie, rotating refresh token family with reuse detection.
- **MCP**: OAuth 2.1 bridge with browser consent and dynamic client registration; IdP
  bearer tokens accepted directly.
- **API**: scoped API keys (`csk_...`) or OIDC bearer tokens.
- **Admin**: opt-in impersonation is admin-only, tenant-scoped, and audited.

See [docs/AUTH.md](docs/AUTH.md) for claims, roles, sessions, and the OAuth bridge.

## Configuration

All configuration is environment variables; see
[docs/CONFIGURATION.md](docs/CONFIGURATION.md) for every variable, default, and limit.
Core variables:

| Variable | Default | Purpose |
|---|---|---|
| `DATABASE_URL` | `postgres://cue_store:cue_store@localhost:5432/cue_store` | Postgres connection |
| `BIND_ADDR` | `0.0.0.0:3000` | Listen address |
| `PUBLIC_ORIGIN` | `http://localhost:3000` | Canonical origin; HTTPS enables production guards, HSTS, secure cookies |
| `APP_ENV` | `development` | `production` enables strict startup checks |
| `DISABLE_AUTH` | `false` | Local smoke bypass only; refused in production |
| `QDRANT_URL` / `QDRANT_COLLECTION` / `QDRANT_ENTITIES_COLLECTION` | `http://localhost:6333` / `memories_v1` / `entities_v1` | Qdrant endpoint and collections |
| `DGRAPH_URL` | `http://localhost:8080` | Dgraph HTTP endpoint |
| `EMBEDDING_BASE_URL` / `EMBEDDING_MODEL` / `EMBEDDING_DIM` | `http://localhost:8081` / `BAAI/bge-small-en-v1.5` / `384` | TEI embedder |
| `EMBEDDING_MOCK` | `false` | Deterministic local embeddings without TEI |
| `JWT_KEYS` | none (ephemeral dev key) | Ed25519 signing and verification keys JSON |
| `CURSOR_HMAC_SECRET` | dev placeholder | Signs pagination cursors; 16+ random chars in production |
| `OIDC_ISSUER` / `OIDC_CLIENT_ID` / `OIDC_CLIENT_SECRET` / `OIDC_REDIRECT_URI` | none | OIDC provider settings |
| `ADMIN_EMAILS` / `OIDC_ADMIN_ROLES` | none / `admin` | Admin grants |
| `IMPERSONATION_ENABLED` | `false` | Opt-in admin impersonation |
| `METRICS_TOKEN` | none | Optional Bearer token for `/metrics` |

## Operations

cue-store is stateless: replicas share Postgres, Qdrant, and Dgraph, verify tokens with
`JWT_KEYS`, and coordinate cleanup through Postgres `FOR UPDATE SKIP LOCKED` jobs.
`/healthz` is liveness; `/readyz` checks Postgres, Qdrant, Dgraph, and embedder in parallel
and returns `503` while draining. `/metrics` exposes Prometheus metrics, and OTEL export is
optional.

More documentation:

- [API reference](docs/API.md)
- [Authentication and OAuth bridge](docs/AUTH.md)
- [Configuration reference](docs/CONFIGURATION.md)
- [Production deployment](docs/PRODUCTION.md)
- [Kubernetes manifests](deploy/k8s/NOTES.md)
- [Security policy](SECURITY.md)
- [Contributing](AGENTS.md) and [design system](DESIGN.md)

License: MIT ([LICENSE](LICENSE)).
