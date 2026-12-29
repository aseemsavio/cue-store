# Production deployment

Full environment list: [CONFIGURATION.md](CONFIGURATION.md).

## Shape

```
internet -> TLS reverse proxy -> cue-store:3000 (127.0.0.1 or in-cluster Service)
                                   -> Postgres 16 (private network only)
                                   -> Qdrant v1.21.0 (private network only)
                                   -> Dgraph v24.1.9 (private network only)
                                   -> external TEI embedder (BAAI/bge-small-en-v1.5)
                                   -> your OIDC provider
```

The image is `scratch`: one static musl binary plus CA certificates, UID/GID
`10001:10001`, no shell. It runs read-only (`docker-compose.prod.yml` sets this) and needs
no writable filesystem. Image size gate is <= 15 MiB uncompressed per architecture.

## 1. TLS reverse proxy

Terminate TLS in front and forward to `127.0.0.1:3000`. Example Caddyfile:

```
memory.example.com {
    reverse_proxy 127.0.0.1:3000
}
```

Your proxy must pass `Host`, `X-Forwarded-For`, and `X-Forwarded-Proto: https`. cue-store
uses `PUBLIC_ORIGIN` for origin checks, OAuth metadata, cookies, and HSTS; do not expose
the app port directly.

## 2. Secrets and required settings

```bash
openssl rand -hex 32    # CURSOR_HMAC_SECRET
openssl genpkey -algorithm ED25519 -out /tmp/cue-key.pem
python3 - <<'PY'
import json
pem = open('/tmp/cue-key.pem').read()
print(json.dumps([{"kid": "k1", "private_key_pkcs8_pem": pem}]))
PY
rm /tmp/cue-key.pem
```

Production `.env`:

```ini
APP_ENV=production
PUBLIC_ORIGIN=https://memory.example.com
COOKIE_SECURE=true
DATABASE_URL=postgres://cue_store:<strong-password>@db:5432/cue_store
CURSOR_HMAC_SECRET=<64 hex chars>
JWT_KEYS=<JSON from above>
QDRANT_URL=http://qdrant:6333
DGRAPH_URL=http://dgraph:8080
EMBEDDING_BASE_URL=https://embedder.internal
OIDC_ISSUER=https://idp.example.com
OIDC_CLIENT_ID=...
OIDC_CLIENT_SECRET=...
OIDC_REDIRECT_URI=https://memory.example.com/auth/callback
ADMIN_EMAILS=you@example.com
METRICS_TOKEN=<long random, if /metrics is reachable>
```

Startup **fails fast** if `DISABLE_AUTH=true` in production, if `PUBLIC_ORIGIN` is HTTPS
and `COOKIE_SECURE=false`, if `CURSOR_HMAC_SECRET` is missing/short/placeholder, or if
`JWT_KEYS` is missing. Cookies then use the `__Host-` prefix (`Path=/`) or `__Secure-` prefix
(`Path=/auth`) with `Secure; HttpOnly; SameSite=Lax`.

Register `https://memory.example.com/auth/callback` in your IdP. Add any extra accepted
token audiences to `OIDC_EXTRA_AUDIENCES` and configure permission/tenant claims as needed
(see [AUTH.md](AUTH.md)).

## 3. Run it

```bash
docker compose -f docker-compose.yml -f docker-compose.prod.yml up -d --build
curl https://memory.example.com/healthz   # liveness, no dependencies
curl https://memory.example.com/readyz    # readiness: Postgres, Qdrant, Dgraph, embedder
```

`docker-compose.prod.yml` runs app + db + qdrant + dgraph and disables the bundled
`zitadel` and `embedder` services via `profiles: [never]`; point `OIDC_ISSUER` at your IdP
and `EMBEDDING_BASE_URL` at your TEI service. Compose keeps datastore ports bound to
`127.0.0.1`.

Container health uses the binary itself: `HEALTHCHECK CMD ["/cue-store", "healthcheck"]`
(TCP check of `GET /healthz` on `BIND_ADDR`, exit 0/1). SIGTERM sets draining: `/readyz`
returns `503` and mutating `/v1/*` requests return `503` while in-flight requests finish
(30s normal timeout, 300s for `POST /v1/documents*`).

## 4. Kubernetes

Manifests live in `deploy/k8s/` with notes in `deploy/k8s/NOTES.md`:

- `namespace.yaml`, `configmap.yaml`, `secret.example.yaml`
- `postgres.yaml`, `qdrant.yaml`, `dgraph.yaml` (StatefulSets + Services + PVCs)
- `app.yaml` (2 replicas, rolling update, probes, non-root/read-only security context)
- `pdb.yaml` (PodDisruptionBudget `minAvailable: 1`)

Replicas are stateless: sessions are EdDSA JWTs verified from `JWT_KEYS` and refresh
tokens live in Postgres; cleanup, bulk index outbox, and async import work use Postgres
`FOR UPDATE SKIP LOCKED` with leases and are safe across replicas and restarts.
Migrations are forward-only and idempotent, applied by the binary at startup.

## 5. Postgres: no public port, back it up

Compose binds Postgres to `127.0.0.1` only. Keep it on a private network. Example dump:

```bash
docker compose exec db pg_dump -U postgres cue_store | gzip > backup-$(date +%F).sql.gz
# restore:
gunzip -c backup-YYYY-MM-DD.sql.gz | docker compose exec -T db psql -U postgres cue_store
```

Also back up Qdrant and Dgraph volumes (or plan to reindex from Postgres). Schema changes
are sqlx migrations in `migrations/` (forward-only, idempotent). Back up before major
upgrades.

## 6. Metrics scraping

`GET /metrics` returns Prometheus text. Per-request series use matched route labels,
never raw paths or user ids:

- `http_requests_total{method,route,status}`
- `http_request_errors_total{method,route,class}` (`class` is `4xx` or `5xx`)
- `http_probe_requests_total{route}` (`/healthz`, `/readyz`, `/metrics`)
- `http_request_duration_seconds{method,route}` histogram
- `cue_store_build_info{version}`
- `db_pool_connections{state}` (`idle`, `size`)
- `process_resident_memory_bytes`, `process_cpu_seconds_total`
- `auth_failures_total{reason}`
- `mcp_tool_calls_total{tool,status}`
- `memories_created_total`, `memories_deleted_total`, `queries_total`
- `documents_created_total`, `documents_deleted_total`
- `indexing_failures_total{store}` (`qdrant`, `dgraph`, `embedder`)
- `cleanup_failures_total`, `embedder_requests_total{store,status}`

Set `METRICS_TOKEN` and scrape with `Authorization: Bearer <token>` when the endpoint is
reachable beyond a scrape network.

## 7. Logs and OpenTelemetry

JSON logs by default (`LOG_FORMAT=pretty` for local terminals). Request logs include
`request_id`, method, matched route, status, and duration. `X-Request-Id` is propagated or
generated. Secrets, tokens, cookies, and emails are never logged.

Optional OTLP export (disabled when unset):

```ini
OTEL_EXPORTER_OTLP_ENDPOINT=http://otel-collector:4318
OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf   # or grpc
OTEL_SERVICE_NAME=cue-store
OTEL_TRACES_SAMPLER=parentbased_always_on
```

## 8. Abuse posture and boundaries

- No in-process request rate limiting except DCR registration (Postgres-backed). Enforce
  broader limits at your edge/reverse proxy; replicas share no in-memory rate state.
- Cookie-authenticated mutations with a foreign, `null`, or missing `Origin`/`Referer`
  get `403`; Bearer requests are exempt. No permissive CORS headers are sent.
- JSON bodies are capped at `MAX_DOC_BYTES + 1 MiB`; document content/chunks and inline
  text have additional limits (`MAX_DOC_BYTES`, `MAX_CHUNKS`, `MAX_CHUNK_BYTES`,
  `MAX_INLINE_TEXT_BYTES`) returning `413 payload_too_large`.
- Outbound calls to IdP, embedder, Qdrant, and Dgraph have explicit timeouts.
- `OAUTH_ALLOWED_REDIRECT_ORIGINS` is empty by default; public dynamic-registration
  redirects must be explicitly allowlisted. DCR rate limits are per IP per rolling hour.
- Impersonation stays off unless `IMPERSONATION_ENABLED=true`; it is admin-only and
  audited.
