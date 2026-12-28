# Authentication

cue-store has no password database. Web sign-in is delegated to an OpenID Connect
provider (tested with Zitadel); API/MCP clients use Bearer tokens from that provider or
from the built-in OAuth 2.1 bridge.

## Web login (OIDC Authorization Code + PKCE)

1. `GET /auth/login?return_to=/...` generates `state`, `nonce`, and a PKCE verifier,
   stores them in a short-lived (10 minute) `HttpOnly` cookie `cue_store_auth` scoped to
   `Path=/auth`, and redirects to the IdP authorization endpoint with `S256` PKCE.
2. After the IdP redirects back to `GET /auth/callback`, cue-store validates `state`,
   exchanges the code server-side (using `OIDC_ISSUER_INTERNAL` when configured), and
   validates the ID token/access token: signature via provider JWKS (refetched on unknown
   `kid`), allowed algorithms, `iss`, `exp`/`nbf` with 60s leeway, `aud` against
   `OIDC_CLIENT_ID` plus `OIDC_EXTRA_AUDIENCES`, and `email_verified=true` unless
   `OIDC_ALLOW_UNVERIFIED_EMAIL=true`.
3. On success cue-store creates a refresh token family in Postgres and sets:
   - `cue_store_access` (or `__Host-cue_store_access` when `COOKIE_SECURE=true`):
     EdDSA JWT, `Path=/`, `HttpOnly`, `SameSite=Lax`, `Max-Age=SESSION_ACCESS_MINUTES`.
   - `cue_store_refresh` (or `__Secure-cue_store_refresh` when `COOKIE_SECURE=true`): opaque 256-bit token (stored hashed), `Path=/auth`, `HttpOnly`,
     `SameSite=Lax`, rotating, sliding `SESSION_IDLE_DAYS` (default 30 days).
4. Browser mutations with a cookie (no `Authorization: Bearer`) require a same-origin
   `Origin` or `Referer`; foreign or missing origin/referer is rejected with `403`.
   Bearer requests are exempt. The one exception is the OAuth consent form `POST
   /oauth/authorize`: because responses set `Referrer-Policy: no-referrer`, browsers send
   `Origin: null` for that HTML form submit, so it is accepted and protected by the
   handler's double-submit `cue_store_oauth_csrf` cookie and form token. The consent HTML
   omits `form-action` from its CSP so the resulting 302 to an external or custom-scheme
   redirect URI is not blocked by the browser.

### Refresh rotation and logout

- `POST /auth/refresh` rotates the refresh token inside a Postgres transaction with
  `FOR UPDATE`, sets a new access cookie, and extends the sliding idle expiry. Reuse of a
  rotated token revokes the entire family, records `session.reuse_detected` in `audit_log`,
  clears cookies, and returns `401`.
- Optional `SESSION_ABSOLUTE_DAYS` caps family lifetime (`0` disables).
- `POST /auth/logout` revokes the refresh family, clears all auth cookies, and returns `204`.
- The SPA calls `/auth/refresh` once on a `401` and retries the original request once;
  concurrent failures do not loop.

### OIDC token validation for Bearer calls

`Authorization: Bearer <token>` on `/v1/*` and `/mcp` accepts:

- A cue-store OAuth bridge access token (EdDSA JWT, `iss={PUBLIC_ORIGIN}/oauth`,
  `aud={PUBLIC_ORIGIN}/mcp`), or
- An OIDC provider JWT validated against provider JWKS, or
- An opaque token validated with RFC 7662 introspection when `OIDC_INTROSPECTION=true`, or
- A cue-store API key (`csk_<id>_<secret>`) for machine-to-machine access to `/v1/*` and
  `/mcp`.

## API keys

API keys are created by signed-in users (web cookie or local dev bypass) and are managed
under `/v1/api-keys`; OAuth bridge tokens and API keys themselves cannot create, list, or
revoke keys, and keys cannot be managed while impersonating.

- The 256-bit secret is shown once at creation. Postgres stores only the key id/prefix and
  a SHA-256 hash of the full key; comparison is constant time.
- Each key is bound to its owning user and tenant, inherits their data isolation, and is
  limited to the explicit permissions chosen at creation (non-empty subset of the caller's
  permissions).
- Keys are never admin, cannot impersonate, and can have a 1-365 day expiry. Revoked or
  expired keys return `401 unauthenticated`. `/v1/whoami` reports `via: "api_key"`.
- `audit_log` records `api_key.create` and `api_key.revoke`. Successful requests update
  `last_used_at` best-effort at most once per minute. Delete a user to cascade-revoke keys.

## Tenants, permissions, and roles

Identity is derived from token claims:

- **Tenant**: first non-empty claim from `OIDC_TENANT_CLAIM` (default `tenant_id`), then
  `OIDC_TENANT_FALLBACK_CLAIMS` (`org_id`, Zitadel resourceowner/org claims). Missing
  tenant fails with `403 missing_tenant`.
- **Permissions**: union of known permissions found in values of `OIDC_PERMISSION_CLAIMS`
  (`scope`, `roles`, `permissions`, `groups`, Zitadel project roles). Unknown values are
  ignored. Known permissions:
  `memories:read`, `memories:write`, `memories:delete`,
  `documents:read`, `documents:write`, `documents:delete`.
- **Admin**: exact, case-insensitive match in `ADMIN_EMAILS`, or an exact role match from
  `OIDC_ADMIN_ROLES` (default `admin`). Admins have all permissions and access to
  `/v1/admin/users`. Substring role matches do not grant admin.
- **Normal user**: verified OIDC login with no admin role; only granted permissions apply
  (missing permission returns `403 insufficient_scope`).

## Impersonation

Disabled by default; set `IMPERSONATION_ENABLED=true` to opt in.

- Admin-only headers: `X-Impersonate-Email`, `X-Impersonate-Sub`, `X-Impersonate-User-Id`.
- Target is resolved within the admin's tenant. Missing or cross-tenant targets return
  `404`. Admins never see other tenants' users.
- During impersonation the effective user is the target, tenant is the admin's, and
  permissions are the admin's. `via`, `actor_id`, and `impersonating` are reported by
  `/v1/whoami`.
- Non-admin header values are ignored. When disabled, headers are ignored for everyone
  and `can_impersonate` is false.
- `audit_log` records `impersonation.start` / `impersonation.stop` with actor, target, and
  request context.
- The UI stores the selected target id in `sessionStorage` and sends
  `X-Impersonate-User-Id`; a sticky banner shows the target with an Exit action.

## MCP OAuth 2.1 bridge

Discovery endpoints:

- `GET /.well-known/oauth-protected-resource` (and `/mcp`) advertises `resource={PUBLIC_ORIGIN}/mcp`
  and `authorization_servers=[PUBLIC_ORIGIN]`.
- `GET /.well-known/oauth-authorization-server` advertises registration, authorization,
  token, and revocation endpoints, `S256` PKCE only, token auth methods
  `none` / `client_secret_basic` / `client_secret_post`, and supported scopes.

Flow:

1. Unauthenticated `POST /mcp` returns `401` with
   `WWW-Authenticate: Bearer resource_metadata="{PUBLIC_ORIGIN}/.well-known/oauth-protected-resource"`.
2. `POST /oauth/register` performs dynamic client registration. Redirect URIs must be:
   Claude's exact callback `https://claude.ai/api/mcp/auth_callback`, `http` loopback
   (`localhost`, `127.0.0.1`, `[::1]`), custom app schemes, or an origin listed in
   `OAUTH_ALLOWED_REDIRECT_ORIGINS`. Other public `http`/`https` redirects are rejected
   naming the offending URI. Registration is rate-limited per client IP in Postgres
   (`OAUTH_DCR_RATE_LIMIT_PER_HOUR`, default 30; `429` with `Retry-After`).
3. `GET /oauth/authorize` requires a signed-in web session (otherwise redirects to
   `/auth/login?return_to=...`) and `code_challenge_method=S256`. If no matching stored
   consent exists, it renders a consent screen showing client name, scopes, and account.
   `POST /oauth/authorize` is CSRF-protected via `cue_store_oauth_csrf`; deny redirects
   with `error=access_denied`. Approval stores consent per user+client and redirects with
   `code`, `state`, and `iss`.
4. `POST /oauth/token` supports `authorization_code` (60-second single-use code bound to
   redirect URI, client, and PKCE verifier) and `refresh_token` (rotation with reuse
   detection revoking the family). Responses set `Cache-Control: no-store` and return
   `access_token`, `token_type=Bearer`, `expires_in`, `refresh_token`, and `scope`.
   Bridge access tokens are EdDSA JWTs with `iss={PUBLIC_ORIGIN}/oauth`,
   `aud={PUBLIC_ORIGIN}/mcp`, and the granted scopes.
5. `POST /oauth/revoke` revokes a token.

### Pre-registered clients (CLI)

For clients with per-account fixed callbacks (e.g. Gemini):

```bash
docker compose exec app /cue-store oauth-client add \
  --name "Gemini" \
  --redirect-uri "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-<yours>"
```

Prints `client_id` and `client_secret` once; only SHA-256 hashes of the secret are stored.
Use `--auth-method none|client_secret_basic|client_secret_post` and `--scope "..."` to
customize, and repeat `--redirect-uri` for multiple exact callbacks. The command uses
`DATABASE_URL` like the server.

## Local dev bypass

`DISABLE_AUTH=true` creates a `dev@localhost` admin user in tenant `default`. It is for
local smoke/dev only and is refused when `APP_ENV=production` or `PUBLIC_ORIGIN` is HTTPS.
