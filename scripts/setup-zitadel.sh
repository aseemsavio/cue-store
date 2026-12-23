#!/usr/bin/env bash
set -euo pipefail
# Local Zitadel bootstrap helper for cue-store.
# Zitadel does not expose a first-run API without an authenticated admin session,
# so this script waits for Zitadel and prints the exact console steps. You can also
# use the Management API or the Console UI; see docs/AUTH.md.
ZIT=$(grep -E '^OIDC_ISSUER=' .env 2>/dev/null | tail -1 | cut -d= -f2- | tr -d '"' || true)
ZIT="${ZIT:-http://localhost:8081}"
echo "Waiting for Zitadel at $ZIT ..."
up=0
for i in $(seq 1 60); do
  if curl -sf "$ZIT/healthz" >/dev/null 2>&1 || curl -sf "$ZIT/ready" >/dev/null 2>&1; then
    echo "Zitadel is up."
    up=1
    break
  fi
  sleep 2
done
if [ "$up" -ne 1 ]; then
  echo "Zitadel not ready yet; check: docker compose logs zitadel" >&2
fi

cat <<'STEPS'

Manual / browser steps (Zitadel Console):
  1. Open http://localhost:8081/ui/console
     Login: zitadel-admin@zitadel.localhost / Password1!
     (change the initial password if prompted; keep it for local dev only)
  2. Create Organization: homelab  (primary domain homelab.local)
  3. In org homelab -> Projects -> create Project: cue-store
  4. In project -> Applications -> create Application: cue-store-web
     Type: OIDC (Web / Code + PKCE, Confidential)
     Redirect URI:  http://localhost:3000/auth/callback
     Also add MCP / CLI redirect URIs if needed:
       http://localhost:3000/oauth/callback
     Grant types: authorization_code, refresh_token
     Response types: code
     Auth method: Basic (client_secret_basic)
     Scopes: openid, profile, email, offline_access
  5. Copy client_id + client_secret into .env:
       OIDC_CLIENT_ID=...       OIDC_CLIENT_SECRET=...
     Also add the same app id to the project audience so tokens carry the
     audience expected by cue-store (OIDC_CLIENT_ID).
  6. Add project roles / permission claims if you want non-admin users to
     have memories:read/write/delete and documents:read/write/delete, or
     include them via scopes/claims listed in OIDC_PERMISSION_CLAIMS.
  7. Create users in org homelab:
       admin@homelab.local   / Password1!   (verified email, admin)
       user@homelab.local    / Password1!   (verified email, normal user)
     Set ADMIN_EMAILS=admin@homelab.local in .env (or grant the admin role).
     For local dev disable force-password-change on these users.
  8. Restart the app after editing .env:
       docker compose up -d app
     (or run the binary with the updated environment)
  9. Sign in at http://localhost:3000/auth/login
STEPS
