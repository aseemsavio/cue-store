# cue-store on Kubernetes

Manifests in this directory deploy two stateless `cue-store` replicas with
in-cluster Postgres 16, Qdrant v1.21.0 and Dgraph v24.1.9. Identity (OIDC) and
the TEI embedding service are external to this bundle so you can use your own
provider and GPU/CPU embedding pool.

## Apply

```bash
# 1. Create namespace and config
kubectl apply -f deploy/k8s/namespace.yaml
# Edit PUBLIC_ORIGIN, OIDC_*, EMBEDDING_BASE_URL, CUE_STORE_VERSION, etc.
kubectl apply -f deploy/k8s/configmap.yaml

# 2. Create secrets in your cluster (do not commit filled-in secrets)
cp deploy/k8s/secret.example.yaml /tmp/cue-store-secrets.yaml
# edit /tmp/cue-store-secrets.yaml
kubectl apply -f /tmp/cue-store-secrets.yaml
rm /tmp/cue-store-secrets.yaml

# 3. Data stores and app
kubectl apply -f deploy/k8s/postgres.yaml
kubectl apply -f deploy/k8s/qdrant.yaml
kubectl apply -f deploy/k8s/dgraph.yaml
kubectl apply -f deploy/k8s/app.yaml
kubectl apply -f deploy/k8s/pdb.yaml
kubectl -n cue-store rollout status deploy/cue-store
```

## Generating secrets

`CURSOR_HMAC_SECRET` must be at least 16 random characters in production:

```bash
openssl rand -hex 32
```

`JWT_KEYS` is a JSON array of Ed25519 PKCS#8 keys. The first key signs new
access tokens; every key in the array verifies existing tokens, so you can
rotate by adding a new key at the front and retiring the old one later.
Generate a key with OpenSSL 3 or with a small helper:

```bash
openssl genpkey -algorithm ED25519 -out /tmp/cue-key.pem
python3 - <<'PY'
import json
pem = open('/tmp/cue-key.pem').read()
print(json.dumps([{"kid": "k1", "private_key_pkcs8_pem": pem}]))
PY
rm /tmp/cue-key.pem
```

Put the resulting JSON string in the `JWT_KEYS` Secret key. Keep the private
key secret; `/.well-known/jwks.json` only publishes the public verifying keys.

## Bootstrap and upgrades

- The binary applies the forward-only sqlx migrations at startup. With the
  default rolling update (`maxUnavailable: 0`, `maxSurge: 1`), the first new pod
  migrates before old pods are removed. If you prefer to run migrations out of
  band, run one Job with the same image and environment before rolling the
  Deployment; migrations are idempotent.
- `replicas: 2` behind a ClusterIP Service is safe because all state is in
  Postgres/Qdrant/Dgraph and JWT sessions are verified from `JWT_KEYS`.
- `/healthz` is liveness only (never touches dependencies).
- `/readyz` reports 503 while draining on SIGTERM and checks Postgres, Qdrant,
  `/readyz`, Dgraph `/health` and the embedder `/health` in parallel (2s cache).
- `terminationGracePeriodSeconds: 45` gives in-flight requests time to finish
  after SIGTERM; the server sets draining immediately so readiness fails and
  mutating `/v1/*` requests return 503 while draining.
- For production data safety, use a managed/HA Postgres or backup the PVC, and
  consider multi-node Qdrant/Dgraph for HA. The manifests here keep one
  StatefulSet replica each as a starter baseline.
- Set `EMBEDDING_BASE_URL` to your TEI endpoint (`http://embedder...`). The
  pinned image is `ghcr.io/huggingface/text-embeddings-inference:cpu-1.8.2`
  with model `BAAI/bge-small-en-v1.5` and `--port 80`. If no embedder is
  available in a test cluster, do not disable readiness in production; use a
  real TEI service.
- Terminate TLS at an Ingress/load balancer in front of `service/cue-store` and
  forward `Host`, `X-Forwarded-For` and `X-Forwarded-Proto`. Match
  `PUBLIC_ORIGIN` and the OIDC redirect URI to the public HTTPS hostname.
- Optional observability: add `METRICS_TOKEN` to the Secret and scrape
  `/metrics` with `Authorization: Bearer <token>`. `OTEL_EXPORTER_OTLP_ENDPOINT`
  can be added to the ConfigMap to export traces.
- Impersonation remains off unless `IMPERSONATION_ENABLED=true`; it is admin
  only and audit-logged.
