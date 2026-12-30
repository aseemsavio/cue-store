use axum::http::{header, HeaderMap};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::config::Config;
use crate::embed::EmbedderHandle;
use crate::error::ApiError;
use crate::ids::new_id;
use crate::jwt::JwtKeys;
use crate::metrics::Metrics;

pub const PERM_MEMORIES_READ: &str = "memories:read";
pub const PERM_MEMORIES_WRITE: &str = "memories:write";
pub const PERM_MEMORIES_DELETE: &str = "memories:delete";
pub const PERM_DOCUMENTS_READ: &str = "documents:read";
pub const PERM_DOCUMENTS_WRITE: &str = "documents:write";
pub const PERM_DOCUMENTS_DELETE: &str = "documents:delete";
pub const ALL_PERMISSIONS: [&str; 6] = [
    PERM_MEMORIES_READ,
    PERM_MEMORIES_WRITE,
    PERM_MEMORIES_DELETE,
    PERM_DOCUMENTS_READ,
    PERM_DOCUMENTS_WRITE,
    PERM_DOCUMENTS_DELETE,
];

pub fn all_permissions() -> BTreeSet<String> {
    ALL_PERMISSIONS.iter().map(|s| s.to_string()).collect()
}

pub fn is_known_permission(s: &str) -> bool {
    ALL_PERMISSIONS.contains(&s)
}

/// Union of known permission strings from arbitrary claim values. Admin gets all.
pub fn permissions_from_values(values: &[String], is_admin: bool) -> BTreeSet<String> {
    if is_admin {
        return all_permissions();
    }
    let mut out = BTreeSet::new();
    for v in values {
        for part in v.split(|c: char| c.is_whitespace() || c == ',' || c == ';') {
            let p = part.trim();
            if is_known_permission(p) {
                out.insert(p.to_string());
            }
        }
    }
    out
}

pub fn values_from_claim(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a
            .iter()
            .flat_map(|x| match x {
                Value::String(s) => vec![s.clone()],
                Value::Number(n) => vec![n.to_string()],
                _ => vec![],
            })
            .collect(),
        Value::Object(m) => m.keys().cloned().collect(),
        _ => vec![],
    }
}

#[derive(Debug, Clone)]
pub struct AuthUser {
    /// Acting user (the admin when impersonating).
    pub actor_id: Uuid,
    pub actor_email: String,
    /// Effective user for all data scoping.
    pub user_id: Uuid,
    pub oidc_sub: String,
    pub email: String,
    pub display_name: Option<String>,
    pub tenant_id: String,
    pub is_admin: bool,
    pub can_impersonate: bool,
    pub impersonating: Option<String>,
    pub permissions: BTreeSet<String>,
    pub via: String,
    pub sid: Option<Uuid>,
    pub agent: Option<String>,
}

impl AuthUser {
    pub fn can(&self, permission: &str) -> bool {
        self.is_admin || self.permissions.contains(permission)
    }
    pub fn require(&self, permission: &str) -> Result<(), ApiError> {
        if self.can(permission) {
            Ok(())
        } else {
            Err(ApiError::InsufficientScope(format!(
                "missing required permission: {permission}"
            )))
        }
    }
    pub fn require_admin(&self) -> Result<(), ApiError> {
        if self.is_admin {
            Ok(())
        } else {
            Err(ApiError::Forbidden("admin role required".into()))
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ReadyReport {
    pub ready: bool,
    pub checks: serde_json::Value,
}

pub type DiscoveryCache = Arc<RwLock<Option<(String, Value)>>>;
pub type JwksCache = Arc<RwLock<Option<(String, Vec<jsonwebtoken::jwk::Jwk>)>>>;
pub type ReadyCache = Arc<RwLock<Option<(Instant, ReadyReport)>>>;

pub struct AppState {
    pub pool: PgPool,
    pub config: Arc<Config>,
    pub jwt: JwtKeys,
    pub embedder: EmbedderHandle,
    pub http: reqwest::Client,
    pub metrics: Arc<Metrics>,
    pub discovery_cache: DiscoveryCache,
    pub jwks_cache: JwksCache,
    pub ready_cache: ReadyCache,
    pub draining: Arc<AtomicBool>,
}

impl AppState {
    pub fn new(
        pool: PgPool,
        config: Config,
        jwt: JwtKeys,
        embedder: EmbedderHandle,
        http: reqwest::Client,
    ) -> Self {
        Self {
            pool,
            config: Arc::new(config),
            jwt,
            embedder,
            http,
            metrics: Arc::new(Metrics::new()),
            discovery_cache: Arc::new(RwLock::new(None)),
            jwks_cache: Arc::new(RwLock::new(None)),
            ready_cache: Arc::new(RwLock::new(None)),
            draining: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    pub async fn discovery(&self, refresh: bool) -> Option<Value> {
        let issuer = self.config.server_issuer()?;
        let issuer_norm = issuer.trim_end_matches('/').to_string();
        if !refresh {
            let c = self.discovery_cache.read().await;
            if let Some((k, v)) = &*c {
                if *k == issuer_norm {
                    return Some(v.clone());
                }
            }
        }
        let url = format!("{issuer_norm}/.well-known/openid-configuration");
        let mut req = self.http.get(&url).timeout(Duration::from_secs(3));
        if let Some(h) = self.config.host_override() {
            req = req.header("host", h);
        }
        let val: Value = match req.send().await {
            Ok(resp) if resp.status().is_success() => match resp.json().await {
                Ok(v) => v,
                Err(_) => return None,
            },
            _ => return None,
        };
        let mut c = self.discovery_cache.write().await;
        *c = Some((issuer_norm, val.clone()));
        Some(val)
    }

    /// Fetch auth server JWKS. `refresh` forces a refetch (unknown kid).
    pub async fn jwks(&self, refresh: bool) -> Option<Vec<jsonwebtoken::jwk::Jwk>> {
        let disc = self.discovery(false).await?;
        let jwks_uri = disc
            .get("jwks_uri")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                format!(
                    "{}/oauth/v2/keys",
                    self.config
                        .server_issuer()
                        .unwrap_or_default()
                        .trim_end_matches('/')
                )
            });
        if !refresh {
            let c = self.jwks_cache.read().await;
            if let Some((k, keys)) = &*c {
                if *k == jwks_uri {
                    return Some(keys.clone());
                }
            }
        }
        let fetch_url = self.config.rewrite_to_server(&jwks_uri);
        let mut req = self.http.get(&fetch_url).timeout(Duration::from_secs(3));
        if let Some(h) = self.config.host_override() {
            req = req.header("host", h);
        }
        let val: Value = match req.send().await {
            Ok(resp) if resp.status().is_success() => match resp.json().await {
                Ok(v) => v,
                Err(_) => return None,
            },
            _ => return None,
        };
        let mut keys = Vec::new();
        if let Some(arr) = val.get("keys").and_then(|v| v.as_array()) {
            for k in arr {
                if let Ok(jwk) = serde_json::from_value::<jsonwebtoken::jwk::Jwk>(k.clone()) {
                    keys.push(jwk);
                }
            }
        }
        if keys.is_empty() {
            return None;
        }
        let mut c = self.jwks_cache.write().await;
        *c = Some((jwks_uri, keys.clone()));
        Some(keys)
    }
}

pub fn prefixed_cookie_name(config: &Config, base: &str, path: &str) -> String {
    if config.cookie_secure {
        // Browsers reject a `__Host-` cookie unless it is scoped to Path=/.
        // Cookies restricted to /auth use the `__Secure-` prefix instead.
        if path == "/" {
            format!("__Host-{base}")
        } else {
            format!("__Secure-{base}")
        }
    } else {
        base.to_string()
    }
}

pub fn access_cookie_name(config: &Config) -> String {
    prefixed_cookie_name(config, "cue_store_access", "/")
}
pub fn refresh_cookie_name(config: &Config) -> String {
    prefixed_cookie_name(config, "cue_store_refresh", "/auth")
}

pub fn random_token() -> String {
    let mut buf = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

pub fn random_str(n: usize) -> String {
    use rand::Rng;
    let mut r = rand::thread_rng();
    (0..n)
        .map(|_| {
            let b: u8 = r.gen_range(0..62);
            if b < 26 {
                (b'a' + b) as char
            } else if b < 52 {
                (b'A' + b - 26) as char
            } else {
                (b'0' + b - 52) as char
            }
        })
        .collect()
}

pub fn sha256_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().to_vec()
}

pub fn token_hash(token: &str) -> Vec<u8> {
    sha256_bytes(token.as_bytes())
}

pub fn sha256_hex(s: &str) -> String {
    hex::encode(sha256_bytes(s.as_bytes()))
}

pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(sha256_bytes(verifier.as_bytes()))
}

pub fn constant_time_eq(a: &str, b: &str) -> bool {
    constant_time_eq_bytes(a.as_bytes(), b.as_bytes())
}

pub fn constant_time_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() ^ b.len()) as u8;
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = *a.get(i).unwrap_or(&0);
        let y = *b.get(i).unwrap_or(&0);
        diff |= x ^ y;
    }
    diff == 0
}

pub const API_KEY_FORMAT_PREFIX: &str = "csk_";

/// Extract the key id from a presented `csk_<id>_<secret>` credential.
pub fn parse_api_key_id(raw: &str) -> Option<Uuid> {
    let rest = raw.strip_prefix(API_KEY_FORMAT_PREFIX)?;
    let (id_part, secret) = rest.split_once('_')?;
    if id_part.len() != 32 || secret.len() < 32 {
        return None;
    }
    Uuid::parse_str(id_part).ok()
}

pub struct NewApiKey {
    pub raw: String,
    pub prefix: String,
    pub key_hash: Vec<u8>,
    pub id: Uuid,
}

pub fn generate_api_key() -> NewApiKey {
    let id = new_id();
    let id_simple = id.simple().to_string();
    let secret = random_token();
    let raw = format!("{API_KEY_FORMAT_PREFIX}{id_simple}_{secret}");
    let prefix = format!("{API_KEY_FORMAT_PREFIX}{id_simple}");
    let key_hash = token_hash(&raw);
    NewApiKey {
        raw,
        prefix,
        key_hash,
        id,
    }
}

#[derive(sqlx::FromRow)]
struct ApiKeyAuthRow {
    id: Uuid,
    key_hash: Vec<u8>,
    permissions: Vec<String>,
    expires_at: Option<time::OffsetDateTime>,
    revoked_at: Option<time::OffsetDateTime>,
    tenant_id: String,
    user_id: Uuid,
    oidc_sub: String,
    email: String,
    display_name: Option<String>,
    user_tenant_id: String,
}

async fn authenticate_api_key(state: &AppState, raw: &str) -> Result<AuthUser, ApiError> {
    let fail = |reason: &'static str| {
        state
            .metrics
            .inc("auth_failures_total", &[("reason", reason)]);
        ApiError::Unauthenticated("invalid API key".into())
    };
    let key_id = parse_api_key_id(raw).ok_or_else(|| fail("invalid_api_key"))?;
    let row: Option<ApiKeyAuthRow> = sqlx::query_as(
        r#"SELECT k.id, k.key_hash, k.permissions, k.expires_at, k.revoked_at,
                  k.tenant_id, k.user_id,
                  u.oidc_sub, u.email, u.display_name, u.tenant_id AS user_tenant_id
           FROM api_keys k
           JOIN users u ON u.id = k.user_id
           WHERE k.id = $1"#,
    )
    .bind(key_id)
    .fetch_optional(&state.pool)
    .await?;
    let row = match row {
        Some(r) => r,
        None => return Err(fail("invalid_api_key")),
    };
    let presented_hash = token_hash(raw);
    if !constant_time_eq_bytes(&presented_hash, &row.key_hash) {
        return Err(fail("invalid_api_key"));
    }
    if row.revoked_at.is_some() {
        return Err(fail("revoked_api_key"));
    }
    if let Some(expires_at) = row.expires_at {
        if expires_at <= time::OffsetDateTime::now_utc() {
            return Err(fail("expired_api_key"));
        }
    }
    if row.tenant_id != row.user_tenant_id {
        return Err(fail("tenant_mismatch"));
    }

    // Best-effort, throttled usage timestamp; never on the request path.
    let pool = state.pool.clone();
    let used_id = row.id;
    tokio::spawn(async move {
        let _ = sqlx::query(
            "UPDATE api_keys SET last_used_at=now()
             WHERE id=$1 AND (last_used_at IS NULL OR last_used_at < now() - interval '60 seconds')",
        )
        .bind(used_id)
        .execute(&pool)
        .await;
    });

    // API keys are never admin and never inherit impersonation.
    let permissions = permissions_from_values(&row.permissions, false);
    Ok(AuthUser {
        actor_id: row.user_id,
        actor_email: row.email.clone(),
        user_id: row.user_id,
        oidc_sub: row.oidc_sub,
        email: row.email,
        display_name: row.display_name,
        tenant_id: row.tenant_id,
        is_admin: false,
        can_impersonate: false,
        impersonating: None,
        permissions,
        via: "api_key".into(),
        sid: None,
        agent: None,
    })
}

pub fn parse_cookies(headers: &HeaderMap) -> HashMap<String, String> {
    let mut m = HashMap::new();
    if let Some(raw) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in raw.split(';') {
            let p = part.trim();
            if let Some(eq) = p.find('=') {
                m.insert(p[..eq].trim().to_string(), p[eq + 1..].trim().to_string());
            }
        }
    }
    m
}

pub fn get_bearer(headers: &HeaderMap) -> Option<String> {
    let h = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    if h.len() > 7 && h[..7].eq_ignore_ascii_case("bearer ") {
        Some(h[7..].trim().to_string())
    } else {
        None
    }
}

fn cookie_lookup(
    cookies: &HashMap<String, String>,
    config: &Config,
    base: &str,
    path: &str,
) -> Option<String> {
    let pref = prefixed_cookie_name(config, base, path);
    cookies
        .get(&pref)
        .or_else(|| cookies.get(base))
        .filter(|v| !v.is_empty())
        .cloned()
}

pub fn get_access_cookie(headers: &HeaderMap, config: &Config) -> Option<String> {
    let cookies = parse_cookies(headers);
    cookie_lookup(&cookies, config, "cue_store_access", "/")
}

pub fn get_refresh_cookie(headers: &HeaderMap, config: &Config) -> Option<String> {
    let cookies = parse_cookies(headers);
    cookie_lookup(&cookies, config, "cue_store_refresh", "/auth")
}

pub fn auth_cookie_name(config: &Config) -> String {
    prefixed_cookie_name(config, "cue_store_auth", "/auth")
}

pub fn make_cookie(
    config: &Config,
    name: &str,
    value: &str,
    path: &str,
    max_age_secs: i64,
) -> String {
    let mut c = cookie::Cookie::new(name.to_string(), value.to_string());
    c.set_path(path);
    c.set_http_only(true);
    c.set_same_site(cookie::SameSite::Lax);
    if config.cookie_secure {
        c.set_secure(true);
    }
    c.set_max_age(cookie::time::Duration::seconds(max_age_secs));
    c.to_string()
}

pub fn clear_cookie(config: &Config, name: &str, path: &str) -> String {
    make_cookie(config, name, "", path, 0)
}

pub fn access_cookie(config: &Config, token: &str) -> String {
    make_cookie(
        config,
        &access_cookie_name(config),
        token,
        "/",
        config.session_access_minutes * 60,
    )
}

pub fn refresh_cookie(config: &Config, token: &str) -> String {
    make_cookie(
        config,
        &refresh_cookie_name(config),
        token,
        "/auth",
        config.session_idle_days * 86_400,
    )
}

pub fn clear_auth_cookies(config: &Config) -> Vec<String> {
    vec![
        clear_cookie(config, &access_cookie_name(config), "/"),
        clear_cookie(config, "cue_store_access", "/"),
        clear_cookie(config, &refresh_cookie_name(config), "/auth"),
        clear_cookie(config, "cue_store_refresh", "/auth"),
        clear_cookie(config, &auth_cookie_name(config), "/auth"),
        clear_cookie(config, "cue_store_auth", "/auth"),
    ]
}

/// Access token claims for the browser session cookie.
pub fn sign_access_token(
    state: &AppState,
    uid: Uuid,
    sub: &str,
    email: &str,
    tenant_id: &str,
    sid: Uuid,
    permissions: &BTreeSet<String>,
) -> Result<String, ApiError> {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let exp = now + state.config.session_access_minutes * 60;
    let claims = json!({
        "iss": state.config.public_origin,
        "aud": "cue-store-api",
        "typ": "access",
        "sub": sub,
        "uid": uid.to_string(),
        "email": email,
        "tenant": tenant_id,
        "sid": sid.to_string(),
        "scopes": permissions.iter().cloned().collect::<Vec<_>>(),
        "iat": now,
        "exp": exp,
    });
    state
        .jwt
        .sign(&claims)
        .map_err(|e| ApiError::Internal(format!("signing access token: {e}")))
}

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebAccessClaims {
    pub sub: String,
    pub uid: Uuid,
    pub tenant: String,
    pub sid: Uuid,
    pub email: Option<String>,
    pub scopes: Vec<String>,
}

pub fn verify_web_access(state: &AppState, token: &str) -> Option<WebAccessClaims> {
    let v = state
        .jwt
        .verify(token, &state.config.public_origin, "cue-store-api")
        .ok()?;
    if v.get("typ").and_then(|x| x.as_str()) != Some("access") {
        return None;
    }
    let sid = Uuid::parse_str(v.get("sid")?.as_str()?).ok()?;
    Some(WebAccessClaims {
        sub: v.get("sub")?.as_str()?.to_string(),
        uid: Uuid::parse_str(v.get("uid")?.as_str()?).ok()?,
        tenant: v.get("tenant")?.as_str()?.to_string(),
        sid,
        email: v
            .get("email")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string()),
        scopes: v
            .get("scopes")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// OAuth bridge access token claims (`iss={PUBLIC_ORIGIN}/oauth`, `aud={PUBLIC_ORIGIN}/mcp`).
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct BridgeClaims {
    pub sub: String,
    pub uid: Uuid,
    pub tenant: String,
    pub sid: Uuid,
    pub email: Option<String>,
    pub scopes: Vec<String>,
    pub client_id: String,
}

pub fn verify_bridge_token(state: &AppState, token: &str) -> Option<BridgeClaims> {
    let iss = state.config.mcp_issuer();
    let aud = state.config.mcp_audience();
    let v = state.jwt.verify(token, &iss, &aud).ok()?;
    if v.get("typ").and_then(|x| x.as_str()) != Some("access") {
        return None;
    }
    Some(BridgeClaims {
        sub: v.get("sub")?.as_str()?.to_string(),
        uid: Uuid::parse_str(v.get("uid")?.as_str()?).ok()?,
        tenant: v.get("tenant")?.as_str()?.to_string(),
        sid: Uuid::parse_str(v.get("sid")?.as_str()?).ok()?,
        email: v
            .get("email")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string()),
        scopes: v
            .get("scopes")
            .and_then(|x| x.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default(),
        client_id: v
            .get("client_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

/// Insert/update a user keyed by OIDC subject. Tenant row is created as needed.
pub async fn upsert_user(
    pool: &PgPool,
    tenant_id: &str,
    sub: &str,
    email: &str,
    display_name: Option<&str>,
    is_admin: bool,
) -> Result<Uuid, ApiError> {
    sqlx::query("INSERT INTO tenants (id) VALUES ($1) ON CONFLICT (id) DO NOTHING")
        .bind(tenant_id)
        .execute(pool)
        .await?;
    let display = display_name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| email.split('@').next().unwrap_or("user").to_string());
    let id: Uuid = sqlx::query_scalar(
        r#"
        INSERT INTO users (id, oidc_sub, email, display_name, is_admin, tenant_id)
        VALUES ($1, $2, $3, $4, $5, $6)
        ON CONFLICT (oidc_sub) DO UPDATE SET
          email = excluded.email,
          display_name = excluded.display_name,
          tenant_id = excluded.tenant_id,
          is_admin = users.is_admin OR excluded.is_admin
        RETURNING id
        "#,
    )
    .bind(new_id())
    .bind(sub)
    .bind(email)
    .bind(&display)
    .bind(is_admin)
    .bind(tenant_id)
    .fetch_one(pool)
    .await?;
    crate::spaces::ensure_default_space_for(pool, tenant_id, id).await?;
    Ok(id)
}

pub async fn audit(
    pool: &PgPool,
    tenant_id: &str,
    actor: &str,
    action: &str,
    resource_id: Option<&str>,
    meta: Value,
) {
    if let Err(e) = sqlx::query(
        "INSERT INTO audit_log (tenant_id, actor, action, resource_id, meta) VALUES ($1,$2,$3,$4,$5)",
    )
    .bind(tenant_id)
    .bind(actor)
    .bind(action)
    .bind(resource_id)
    .bind(meta)
    .execute(pool)
    .await
    {
        tracing::error!(error = %e, action, "audit insert failed");
    }
}

fn audience_matches(allowed: &[String], aud: &Value) -> bool {
    match aud {
        Value::String(s) => allowed.iter().any(|a| a == s),
        Value::Array(a) => a
            .iter()
            .filter_map(|v| v.as_str())
            .any(|s| allowed.iter().any(|a| a == s)),
        _ => false,
    }
}

fn email_verified(v: Option<&Value>) -> Option<bool> {
    match v {
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::String(s)) => Some(s.eq_ignore_ascii_case("true")),
        _ => None,
    }
}

fn extract_tenant(config: &Config, claims: &Value) -> Option<String> {
    let mut names = vec![config.oidc_tenant_claim.clone()];
    names.extend(config.oidc_tenant_fallback_claims.iter().cloned());
    for name in names {
        if name.trim().is_empty() {
            continue;
        }
        if let Some(v) = claims.get(&name) {
            let found = match v {
                Value::String(s) => Some(s.trim().to_string()),
                Value::Number(n) => Some(n.to_string()),
                Value::Array(a) => a.iter().find_map(|x| match x {
                    Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                }),
                Value::Object(m) => m
                    .get("id")
                    .or_else(|| m.get("tenant_id"))
                    .or_else(|| m.get("org_id"))
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string()),
                _ => None,
            };
            if let Some(t) = found.filter(|t| !t.is_empty()) {
                return Some(t);
            }
        }
    }
    None
}

fn collect_permission_values(config: &Config, claims: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in &config.oidc_permission_claims {
        if let Some(v) = claims.get(key) {
            out.extend(values_from_claim(v));
        }
    }
    // Roles often come as separate known claims; only include names that are
    // known permission strings so arbitrary unrelated claims cannot escalate.
    for key in [
        "roles",
        "permissions",
        "groups",
        "urn:zitadel:iam:org:project:roles",
    ] {
        if let Some(v) = claims.get(key) {
            out.extend(values_from_claim(v));
        }
    }
    out
}

fn claims_are_admin(config: &Config, claims: &Value, email: &str) -> bool {
    if config.is_admin_email(email) {
        return true;
    }
    let mut role_vals: Vec<String> = Vec::new();
    for key in ["roles", "groups", "urn:zitadel:iam:org:project:roles"] {
        if let Some(v) = claims.get(key) {
            role_vals.extend(values_from_claim(v));
        }
    }
    for r in role_vals {
        for part in r.split(|c: char| c.is_whitespace() || c == ',') {
            if config.oidc_admin_roles.iter().any(|a| a == part.trim()) {
                return true;
            }
        }
    }
    false
}

fn display_from_claims(claims: &Value) -> Option<String> {
    for k in ["name", "preferred_username"] {
        if let Some(s) = claims
            .get(k)
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            return Some(s.to_string());
        }
    }
    let g = claims
        .get("given_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let f = claims
        .get("family_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let full = format!("{} {}", g, f).trim().to_string();
    if full.is_empty() {
        None
    } else {
        Some(full)
    }
}

#[derive(Debug, Clone)]
pub struct OidcIdentity {
    pub sub: String,
    pub email: String,
    pub display_name: Option<String>,
    pub tenant_id: String,
    pub is_admin: bool,
    pub permissions: BTreeSet<String>,
}

const ALLOWED_OIDC_ALGS: [Algorithm; 8] = [
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
    Algorithm::PS256,
    Algorithm::PS384,
];

fn jwk_supports_alg(jwk: &jsonwebtoken::jwk::Jwk, alg: Algorithm) -> bool {
    match jwk.common.key_algorithm {
        Some(a) => format!("{a:?}") == format!("{alg:?}"),
        None => matches!(alg, Algorithm::RS256 | Algorithm::ES256 | Algorithm::EdDSA),
    }
}

async fn oidc_http_request(
    state: &AppState,
    url: &str,
    access_token: Option<&str>,
) -> Option<Value> {
    let cfg = &state.config;
    let mut req = state.http.get(url).timeout(Duration::from_secs(3));
    if let Some(t) = access_token {
        req = req.bearer_auth(t);
    }
    if let Some(h) = cfg.host_override() {
        req = req.header("host", h);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

async fn oidc_userinfo(state: &AppState, access_token: &str) -> Option<Value> {
    let issuer = state.config.server_issuer()?;
    let issuer_norm = issuer.trim_end_matches('/');
    let disc = state.discovery(false).await;
    let endpoint = disc
        .as_ref()
        .and_then(|d| {
            d.get("userinfo_endpoint")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| format!("{issuer_norm}/oidc/v1/userinfo"));
    let url = state.config.rewrite_to_server(&endpoint);
    let v = oidc_http_request(state, &url, Some(access_token)).await?;
    let allowed = state.config.allowed_audiences();
    if let Some(aud) = v.get("aud") {
        if !allowed.is_empty() && !audience_matches(&allowed, aud) {
            return None;
        }
    }
    Some(v)
}

/// RFC 7662 token introspection for opaque access tokens.
async fn oidc_introspect(state: &AppState, token: &str) -> Option<Value> {
    let cfg = &state.config;
    let issuer = cfg.server_issuer()?;
    let issuer_norm = issuer.trim_end_matches('/');
    let disc = state.discovery(false).await;
    let endpoint = disc
        .as_ref()
        .and_then(|d| {
            d.get("introspection_endpoint")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| format!("{issuer_norm}/oauth/v2/introspect"));
    let url = cfg.rewrite_to_server(&endpoint);
    let mut req = state
        .http
        .post(&url)
        .timeout(Duration::from_secs(3))
        .form(&[("token", token), ("token_type_hint", "access_token")]);
    if let (Some(cid), Some(secret)) = (&cfg.oidc_client_id, &cfg.oidc_client_secret) {
        req = req.basic_auth(cid, Some(secret));
    }
    if let Some(h) = cfg.host_override() {
        req = req.header("host", h);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v: Value = resp.json().await.ok()?;
    if v.get("active").and_then(|x| x.as_bool()) != Some(true) {
        return None;
    }
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    if let Some(exp) = v.get("exp").and_then(|x| x.as_i64()) {
        if now > exp + 60 {
            return None;
        }
    }
    if let Some(nbf) = v.get("nbf").and_then(|x| x.as_i64()) {
        if now + 60 < nbf {
            return None;
        }
    }
    let allowed = cfg.allowed_audiences();
    if let Some(aud) = v.get("aud") {
        if !allowed.is_empty() && !audience_matches(&allowed, aud) {
            return None;
        }
    }
    Some(v)
}

/// Validate OIDC JWT (JWKS with refresh on unknown kid) or opaque token (RFC 7662),
/// applying alg allowlist, issuer, audience, exp/nbf (60s leeway) and the
/// email_verified gate. Returns an `OidcIdentity` with resolved tenant and permissions.
pub async fn validate_oidc_token(
    state: &AppState,
    token: &str,
    access_token_for_userinfo: Option<&str>,
    expected_nonce: Option<&str>,
) -> Result<OidcIdentity, ApiError> {
    let cfg = &state.config;
    let issuer = cfg
        .oidc_issuer
        .clone()
        .ok_or_else(|| ApiError::Unauthenticated("OIDC is not configured".into()))?;
    let issuer_norm = issuer.trim_end_matches('/').to_string();
    let segments = token.split('.').count();
    let mut claims: Value;

    if segments == 3 {
        let header = jsonwebtoken::decode_header(token)
            .map_err(|_| ApiError::Unauthenticated("malformed token".into()))?;
        if !ALLOWED_OIDC_ALGS.contains(&header.alg) {
            return Err(ApiError::Unauthenticated("token alg not allowed".into()));
        }
        let kid = header
            .kid
            .clone()
            .ok_or_else(|| ApiError::Unauthenticated("token missing kid".into()))?;
        let find_key = |keys: &[jsonwebtoken::jwk::Jwk]| -> Option<jsonwebtoken::jwk::Jwk> {
            keys.iter()
                .find(|k| k.common.key_id.as_deref() == Some(kid.as_str()))
                .cloned()
        };
        let mut keys = state
            .jwks(false)
            .await
            .ok_or_else(|| ApiError::Unauthenticated("JWKS unavailable".into()))?;
        let mut jwk = match find_key(&keys) {
            Some(k) => k,
            None => {
                // Unknown kid: refresh JWKS once.
                keys = state
                    .jwks(true)
                    .await
                    .ok_or_else(|| ApiError::Unauthenticated("JWKS refresh failed".into()))?;
                find_key(&keys)
                    .ok_or_else(|| ApiError::Unauthenticated("unknown signing key".into()))?
            }
        };
        if !jwk_supports_alg(&jwk, header.alg) {
            return Err(ApiError::Unauthenticated("token alg mismatch".into()));
        }
        let key = DecodingKey::from_jwk(&jwk)
            .map_err(|_| ApiError::Unauthenticated("invalid signing key".into()))?;
        let mut v = Validation::new(header.alg);
        v.leeway = 60;
        v.validate_exp = true;
        v.validate_nbf = true;
        v.set_issuer(&[issuer_norm.as_str()]);
        let allowed_auds = cfg.allowed_audiences();
        if allowed_auds.is_empty() {
            v.validate_aud = false;
        } else {
            v.validate_aud = true;
            let refs: Vec<&str> = allowed_auds.iter().map(|s| s.as_str()).collect();
            v.set_audience(&refs);
        }
        let decoded = decode::<Value>(token, &key, &v)
            .map_err(|e| ApiError::Unauthenticated(format!("invalid token: {:?}", e.kind())))?;
        claims = decoded.claims;
        if let Some(nonce) = claims.get("nonce").and_then(|v| v.as_str()) {
            if let Some(expected) = expected_nonce {
                if !constant_time_eq(nonce, expected) {
                    return Err(ApiError::Unauthenticated("nonce mismatch".into()));
                }
            }
        } else if let Some(_expected) = expected_nonce {
            return Err(ApiError::Unauthenticated("nonce missing".into()));
        }
        let _ = &mut jwk;
    } else {
        // Opaque token: RFC 7662 introspection.
        let v = oidc_introspect(state, token)
            .await
            .ok_or_else(|| ApiError::Unauthenticated("token introspection failed".into()))?;
        if let Some(iss) = v.get("iss").and_then(|x| x.as_str()) {
            if iss.trim_end_matches('/') != issuer_norm {
                return Err(ApiError::Unauthenticated("issuer mismatch".into()));
            }
        }
        claims = v;
    }

    // Enrich missing email/email_verified/display via userinfo (ID token or access token).
    let at = access_token_for_userinfo.unwrap_or(token);
    let needs_enrich = claims.get("email").and_then(|v| v.as_str()).is_none()
        || claims.get("email_verified").is_none()
        || display_from_claims(&claims).is_none();
    if needs_enrich && segments == 3 {
        if let Some(info) = oidc_userinfo(state, at).await {
            if let (Some(dst), Some(src)) = (claims.as_object_mut(), info.as_object()) {
                for (k, v) in src {
                    dst.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
        }
    }

    let sub = claims
        .get("sub")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| ApiError::Unauthenticated("token missing sub".into()))?;
    let email = claims
        .get("email")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::Unauthenticated("token missing email".into()))?;
    let verified = email_verified(claims.get("email_verified"));
    if !cfg.oidc_allow_unverified_email && verified != Some(true) {
        state
            .metrics
            .inc("auth_failures_total", &[("reason", "email_unverified")]);
        return Err(ApiError::Unauthenticated("email not verified".into()));
    }
    let tenant_id = extract_tenant(cfg, &claims)
        .ok_or_else(|| ApiError::MissingTenant("tenant claim is missing".into()))?;
    let is_admin = claims_are_admin(cfg, &claims, &email);
    let permission_values = collect_permission_values(cfg, &claims);
    let permissions = permissions_from_values(&permission_values, is_admin);
    Ok(OidcIdentity {
        sub,
        email,
        display_name: display_from_claims(&claims),
        tenant_id,
        is_admin,
        permissions,
    })
}

/// Apply admin-only opt-in impersonation headers. Headers are ignored for
/// non-admins and when IMPERSONATION_ENABLED=false. Target must be in the
/// admin's tenant; a missing/cross-tenant target returns 404.
pub async fn apply_impersonation(
    state: &AppState,
    actor: AuthUser,
    headers: &HeaderMap,
) -> Result<AuthUser, ApiError> {
    let cfg = &state.config;
    if !cfg.impersonation_enabled || !actor.is_admin {
        return Ok(AuthUser {
            can_impersonate: false,
            impersonating: None,
            ..actor
        });
    }
    let header_email = headers
        .get("x-impersonate-email")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let header_sub = headers
        .get("x-impersonate-sub")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let header_uid = headers
        .get("x-impersonate-user-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if header_email.is_none() && header_sub.is_none() && header_uid.is_none() {
        // No impersonation requested. Close any previously open audit span.
        close_impersonation_audit(state, &actor).await;
        return Ok(AuthUser {
            can_impersonate: true,
            impersonating: None,
            ..actor
        });
    }

    let target: Option<(Uuid, String, String, Option<String>, bool)> = if let Some(uid_raw) =
        &header_uid
    {
        let uid = Uuid::parse_str(uid_raw)
            .map_err(|_| ApiError::not_found("impersonation target not found"))?;
        sqlx::query_as(
            "SELECT id, oidc_sub, email, display_name, is_admin FROM users WHERE id=$1 AND tenant_id=$2",
        )
        .bind(uid)
        .bind(&actor.tenant_id)
        .fetch_optional(&state.pool)
        .await?
    } else if let Some(sub_raw) = &header_sub {
        sqlx::query_as(
            "SELECT id, oidc_sub, email, display_name, is_admin FROM users WHERE oidc_sub=$1 AND tenant_id=$2",
        )
        .bind(sub_raw)
        .bind(&actor.tenant_id)
        .fetch_optional(&state.pool)
        .await?
    } else if let Some(email_raw) = &header_email {
        sqlx::query_as(
            "SELECT id, oidc_sub, email, display_name, is_admin FROM users WHERE lower(email)=lower($1) AND tenant_id=$2 ORDER BY created_at LIMIT 1",
        )
        .bind(email_raw)
        .bind(&actor.tenant_id)
        .fetch_optional(&state.pool)
        .await?
    } else {
        None
    };

    let (target_id, target_sub, target_email, target_display, _target_admin) = match target {
        Some(t) => t,
        None => return Err(ApiError::not_found("impersonation target not found")),
    };
    if target_id == actor.actor_id {
        close_impersonation_audit(state, &actor).await;
        return Ok(AuthUser {
            can_impersonate: true,
            impersonating: None,
            ..actor
        });
    }

    // Audit start only on a transition to this target.
    let last: Option<(String, Value)> = sqlx::query_as(
        "SELECT action, meta FROM audit_log WHERE tenant_id=$1 AND actor=$2 AND action IN ('impersonation.start','impersonation.stop') ORDER BY id DESC LIMIT 1",
    )
    .bind(&actor.tenant_id)
    .bind(&actor.actor_email)
    .fetch_optional(&state.pool)
    .await?;
    let already_open_same = last
        .as_ref()
        .map(|(a, m)| {
            a == "impersonation.start"
                && m.get("target_id").and_then(|v| v.as_str())
                    == Some(target_id.to_string().as_str())
        })
        .unwrap_or(false);
    if !already_open_same {
        if let Some((a, _)) = &last {
            if a == "impersonation.start" {
                audit(
                    &state.pool,
                    &actor.tenant_id,
                    &actor.actor_email,
                    "impersonation.stop",
                    None,
                    json!({"reason": "target_changed"}),
                )
                .await;
            }
        }
        audit(
            &state.pool,
            &actor.tenant_id,
            &actor.actor_email,
            "impersonation.start",
            Some(&target_id.to_string()),
            json!({"target_id": target_id, "target_email": target_email}),
        )
        .await;
    }

    Ok(AuthUser {
        actor_id: actor.actor_id,
        actor_email: actor.actor_email,
        user_id: target_id,
        oidc_sub: target_sub,
        email: target_email.clone(),
        display_name: target_display,
        tenant_id: actor.tenant_id,
        is_admin: actor.is_admin,
        can_impersonate: true,
        impersonating: Some(target_email),
        permissions: actor.permissions,
        via: actor.via,
        sid: actor.sid,
        agent: actor.agent,
    })
}

async fn close_impersonation_audit(state: &AppState, actor: &AuthUser) {
    let last: Option<(i64, String, Value)> = sqlx::query_as(
        "SELECT id, action, meta FROM audit_log WHERE tenant_id=$1 AND actor=$2 AND action IN ('impersonation.start','impersonation.stop') ORDER BY id DESC LIMIT 1",
    )
    .bind(&actor.tenant_id)
    .bind(&actor.actor_email)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten();
    if let Some((_, action, _)) = last {
        if action == "impersonation.start" {
            audit(
                &state.pool,
                &actor.tenant_id,
                &actor.actor_email,
                "impersonation.stop",
                None,
                json!({"reason": "header_removed"}),
            )
            .await;
        }
    }
}

pub async fn ensure_dev_user(state: &AppState) -> Result<(), ApiError> {
    let tenant = "default";
    let uid = upsert_user(
        &state.pool,
        tenant,
        "dev-user",
        "dev@localhost",
        Some("Dev User"),
        true,
    )
    .await?;
    let _ = uid;
    Ok(())
}

pub async fn authenticate(
    state: &AppState,
    headers: &HeaderMap,
    is_mcp: bool,
) -> Result<AuthUser, ApiError> {
    let cfg = &state.config;
    if cfg.disable_auth {
        ensure_dev_user(state).await?;
        let actor = AuthUser {
            actor_id: Uuid::nil(),
            actor_email: "dev@localhost".into(),
            user_id: Uuid::nil(),
            oidc_sub: "dev-user".into(),
            email: "dev@localhost".into(),
            display_name: Some("Dev User".into()),
            tenant_id: "default".into(),
            is_admin: true,
            can_impersonate: cfg.impersonation_enabled,
            impersonating: None,
            permissions: all_permissions(),
            via: "dev".into(),
            sid: None,
            agent: None,
        };
        let row: (Uuid,) = sqlx::query_as(
            "SELECT id FROM users WHERE oidc_sub='dev-user' AND tenant_id='default'",
        )
        .fetch_one(&state.pool)
        .await?;
        let actor = AuthUser {
            actor_id: row.0,
            user_id: row.0,
            ..actor
        };
        return apply_impersonation(state, actor, headers).await;
    }

    if let Some(token) = get_bearer(headers) {
        // 0) Machine API keys (csk_...), hashed and stored in Postgres.
        if token.starts_with(API_KEY_FORMAT_PREFIX) {
            return authenticate_api_key(state, &token).await;
        }

        // 1) Our bridge access token (OAuth 2.1 for /mcp).
        if let Some(c) = verify_bridge_token(state, &token) {
            let row: Option<(Uuid, String, String, Option<String>, bool, String)> = sqlx::query_as(
                "SELECT id, oidc_sub, email, display_name, is_admin, tenant_id FROM users WHERE id=$1",
            )
            .bind(c.uid)
            .fetch_optional(&state.pool)
            .await?;
            let (id, sub, email, display, is_admin, tenant_id) = row.ok_or_else(|| {
                state
                    .metrics
                    .inc("auth_failures_total", &[("reason", "unknown_user")]);
                ApiError::Unauthenticated("invalid token".into())
            })?;
            let perms = permissions_from_values(&c.scopes, is_admin);
            let actor = AuthUser {
                actor_id: id,
                actor_email: email.clone(),
                user_id: id,
                oidc_sub: sub,
                email,
                display_name: display,
                tenant_id,
                is_admin,
                can_impersonate: is_admin && cfg.impersonation_enabled,
                impersonating: None,
                permissions: perms,
                via: "oauth".into(),
                sid: Some(c.sid),
                agent: Some(c.client_id),
            };
            return apply_impersonation(state, actor, headers).await;
        }

        // 2) OIDC JWT/opaque token (Zitadel or any configured OIDC provider).
        if cfg.oidc_enabled() {
            match validate_oidc_token(state, &token, None, None).await {
                Ok(id) => {
                    let uid = upsert_user(
                        &state.pool,
                        &id.tenant_id,
                        &id.sub,
                        &id.email,
                        id.display_name.as_deref(),
                        id.is_admin,
                    )
                    .await?;
                    let actor = AuthUser {
                        actor_id: uid,
                        actor_email: id.email.clone(),
                        user_id: uid,
                        oidc_sub: id.sub,
                        email: id.email,
                        display_name: id.display_name,
                        tenant_id: id.tenant_id,
                        is_admin: id.is_admin,
                        can_impersonate: id.is_admin && cfg.impersonation_enabled,
                        impersonating: None,
                        permissions: id.permissions,
                        via: "bearer".into(),
                        sid: None,
                        agent: None,
                    };
                    return apply_impersonation(state, actor, headers).await;
                }
                Err(e) => {
                    let reason = match &e {
                        ApiError::MissingTenant(_) => "missing_tenant",
                        _ => "invalid_token",
                    };
                    state
                        .metrics
                        .inc("auth_failures_total", &[("reason", reason)]);
                    return Err(e);
                }
            }
        }
        state
            .metrics
            .inc("auth_failures_total", &[("reason", "invalid_token")]);
        return Err(ApiError::Unauthenticated("invalid token".into()));
    }

    if let Some(token) = get_access_cookie(headers, cfg) {
        if let Some(claims) = verify_web_access(state, &token) {
            let row: Option<(String, String, Option<String>, bool, String)> = sqlx::query_as(
                "SELECT oidc_sub, email, display_name, is_admin, tenant_id FROM users WHERE id=$1",
            )
            .bind(claims.uid)
            .fetch_optional(&state.pool)
            .await?;
            if let Some((sub, email, display_name, is_admin, tenant_id)) = row {
                if tenant_id != claims.tenant {
                    state
                        .metrics
                        .inc("auth_failures_total", &[("reason", "tenant_mismatch")]);
                    return Err(ApiError::Unauthenticated("invalid session".into()));
                }
                let permissions = permissions_from_values(&claims.scopes, is_admin);
                let actor = AuthUser {
                    actor_id: claims.uid,
                    actor_email: email.clone(),
                    user_id: claims.uid,
                    oidc_sub: sub,
                    email,
                    display_name,
                    tenant_id: claims.tenant,
                    is_admin,
                    can_impersonate: is_admin && cfg.impersonation_enabled,
                    impersonating: None,
                    permissions,
                    via: "cookie".into(),
                    sid: Some(claims.sid),
                    agent: None,
                };
                return apply_impersonation(state, actor, headers).await;
            }
        }
    }
    state
        .metrics
        .inc("auth_failures_total", &[("reason", "unauthorized")]);
    Err(ApiError::Unauthenticated(if is_mcp {
        "authentication required".into()
    } else {
        "unauthorized".into()
    }))
}

// ---------------- Web session refresh tokens ----------------

#[allow(dead_code)]
pub struct IssuedSession {
    pub access_token: String,
    pub refresh_token: String,
    pub family_id: Uuid,
    pub user_id: Uuid,
    pub email: String,
    pub tenant_id: String,
    pub permissions: BTreeSet<String>,
}

#[allow(clippy::too_many_arguments)]
pub async fn create_web_session(
    state: &AppState,
    uid: Uuid,
    sub: &str,
    email: &str,
    tenant_id: &str,
    permissions: &BTreeSet<String>,
) -> Result<IssuedSession, ApiError> {
    let cfg = &state.config;
    let family_id = new_id();
    let refresh = random_token();
    let hash = token_hash(&refresh);
    let now = time::OffsetDateTime::now_utc();
    let expires = now + time::Duration::days(cfg.session_idle_days);
    let scopes: Vec<String> = permissions.iter().cloned().collect();
    sqlx::query(
        r#"
        INSERT INTO refresh_tokens
          (id, family_id, family_created_at, kind, tenant_id, user_id, client_id, scopes,
           token_hash, expires_at)
        VALUES ($1,$2,$3,'web',$4,$5,'web',$6,$7,$8)
        "#,
    )
    .bind(new_id())
    .bind(family_id)
    .bind(now)
    .bind(tenant_id)
    .bind(uid.to_string())
    .bind(&scopes)
    .bind(&hash)
    .bind(expires)
    .execute(&state.pool)
    .await?;
    let access_token =
        sign_access_token(state, uid, sub, email, tenant_id, family_id, permissions)?;
    Ok(IssuedSession {
        access_token,
        refresh_token: refresh,
        family_id,
        user_id: uid,
        email: email.to_string(),
        tenant_id: tenant_id.to_string(),
        permissions: permissions.clone(),
    })
}

pub struct RotatedSession {
    pub access_token: String,
    pub refresh_token: String,
    pub family_id: Uuid,
    pub user_id: Uuid,
    pub email: String,
    pub tenant_id: String,
    pub permissions: BTreeSet<String>,
}

/// Rotate a web refresh token with `FOR UPDATE` and reuse detection. A rotated
/// or revoked token presented again revokes the whole family and audits
/// `session.reuse_detected`.
pub async fn rotate_web_refresh(state: &AppState, raw: &str) -> Result<RotatedSession, ApiError> {
    let cfg = &state.config;
    let hash = token_hash(raw);
    let mut tx = state.pool.begin().await?;
    #[derive(sqlx::FromRow)]
    struct Row {
        id: Uuid,
        family_id: Uuid,
        family_created_at: time::OffsetDateTime,
        kind: String,
        tenant_id: String,
        user_id: String,
        scopes: Vec<String>,
        expires_at: time::OffsetDateTime,
        rotated_at: Option<time::OffsetDateTime>,
        revoked_at: Option<time::OffsetDateTime>,
    }
    let row: Option<Row> = sqlx::query_as(
        r#"SELECT id, family_id, family_created_at, kind, tenant_id, user_id, scopes,
                  expires_at, rotated_at, revoked_at
           FROM refresh_tokens WHERE token_hash=$1 FOR UPDATE"#,
    )
    .bind(&hash)
    .fetch_optional(&mut *tx)
    .await?;
    let row = match row {
        Some(r) if r.kind == "web" => r,
        _ => return Err(ApiError::Unauthenticated("invalid refresh token".into())),
    };
    let now = time::OffsetDateTime::now_utc();
    // Reuse detection: a rotated/revoked token presented again revokes family.
    if row.rotated_at.is_some() || row.revoked_at.is_some() {
        sqlx::query(
            "UPDATE refresh_tokens SET revoked_at=now(), revoked_reason='reuse_detected' WHERE family_id=$1 AND revoked_at IS NULL",
        )
        .bind(row.family_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO audit_log (tenant_id, actor, action, resource_id, meta) VALUES ($1,$2,'session.reuse_detected',$3,$4)",
        )
        .bind(&row.tenant_id)
        .bind(&row.user_id)
        .bind(row.family_id.to_string())
        .bind(json!({"family_id": row.family_id, "token_id": row.id}))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        state
            .metrics
            .inc("auth_failures_total", &[("reason", "refresh_reuse")]);
        return Err(ApiError::Unauthenticated(
            "refresh token reuse detected".into(),
        ));
    }
    if row.expires_at <= now {
        sqlx::query(
            "UPDATE refresh_tokens SET revoked_at=now(), revoked_reason='expired' WHERE id=$1",
        )
        .bind(row.id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Err(ApiError::Unauthenticated("refresh token expired".into()));
    }
    if cfg.session_absolute_days > 0
        && now > row.family_created_at + time::Duration::days(cfg.session_absolute_days)
    {
        sqlx::query(
            "UPDATE refresh_tokens SET revoked_at=now(), revoked_reason='absolute_cap' WHERE family_id=$1 AND revoked_at IS NULL",
        )
        .bind(row.family_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Err(ApiError::Unauthenticated("session expired".into()));
    }
    let uid = Uuid::parse_str(&row.user_id)
        .map_err(|_| ApiError::Unauthenticated("invalid refresh token".into()))?;
    let user: Option<(String, String, Option<String>, bool, String)> = sqlx::query_as(
        "SELECT oidc_sub, email, display_name, is_admin, tenant_id FROM users WHERE id=$1",
    )
    .bind(uid)
    .fetch_optional(&mut *tx)
    .await?;
    let (sub, email, _display, is_admin, tenant_id) = match user {
        Some(u) if u.4 == row.tenant_id => u,
        _ => return Err(ApiError::Unauthenticated("invalid refresh token".into())),
    };
    // Rotate: old row becomes rotated+revoked; presenting it again is reuse.
    sqlx::query(
        "UPDATE refresh_tokens SET rotated_at=now(), revoked_at=now(), revoked_reason='rotated', last_used_at=now() WHERE id=$1",
    )
    .bind(row.id)
    .execute(&mut *tx)
    .await?;
    let new_refresh = random_token();
    let new_hash = token_hash(&new_refresh);
    let new_expires = now + time::Duration::days(cfg.session_idle_days);
    sqlx::query(
        r#"INSERT INTO refresh_tokens
             (id, family_id, family_created_at, kind, tenant_id, user_id, client_id, scopes,
              token_hash, parent_id, expires_at)
           VALUES ($1,$2,$3,'web',$4,$5,'web',$6,$7,$8,$9)"#,
    )
    .bind(new_id())
    .bind(row.family_id)
    .bind(row.family_created_at)
    .bind(&row.tenant_id)
    .bind(&row.user_id)
    .bind(&row.scopes)
    .bind(&new_hash)
    .bind(row.id)
    .bind(new_expires)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let permissions = permissions_from_values(&row.scopes, is_admin);
    let access_token = sign_access_token(
        state,
        uid,
        &sub,
        &email,
        &tenant_id,
        row.family_id,
        &permissions,
    )?;
    Ok(RotatedSession {
        access_token,
        refresh_token: new_refresh,
        family_id: row.family_id,
        user_id: uid,
        email,
        tenant_id,
        permissions,
    })
}

pub async fn revoke_web_refresh(state: &AppState, raw: &str, reason: &str) {
    let hash = token_hash(raw);
    if let Ok(Some((family_id, user_id, tenant_id))) = sqlx::query_as::<_, (Uuid, String, String)>(
        "SELECT family_id, user_id, tenant_id FROM refresh_tokens WHERE token_hash=$1",
    )
    .bind(&hash)
    .fetch_optional(&state.pool)
    .await
    {
        let _ = sqlx::query(
            "UPDATE refresh_tokens SET revoked_at=now(), revoked_reason=$2 WHERE family_id=$1 AND revoked_at IS NULL",
        )
        .bind(family_id)
        .bind(reason)
        .execute(&state.pool)
        .await;
        state
            .metrics
            .inc("auth_sessions_revoked_total", &[("reason", reason)]);
        audit(
            &state.pool,
            &tenant_id,
            &user_id,
            "session.logout",
            Some(&family_id.to_string()),
            json!({"reason": reason}),
        )
        .await;
    }
}

/// Resolve the user context for an OAuth authorize screen from the web access cookie.
pub async fn web_cookie_session(
    state: &AppState,
    headers: &HeaderMap,
) -> Option<(Uuid, String, String, String, BTreeSet<String>, Uuid)> {
    let cfg = &state.config;
    if cfg.disable_auth {
        ensure_dev_user(state).await.ok()?;
        let row: (Uuid, String, String, BTreeSet<String>) = {
            let (id, sub, email): (Uuid, String, String) = sqlx::query_as(
                "SELECT id, oidc_sub, email FROM users WHERE oidc_sub='dev-user' LIMIT 1",
            )
            .fetch_optional(&state.pool)
            .await
            .ok()??;
            (id, sub, email, all_permissions())
        };
        return Some((row.0, row.1, row.2, "default".into(), row.3, Uuid::nil()));
    }
    let token = get_access_cookie(headers, cfg)?;
    let claims = verify_web_access(state, &token)?;
    let row: Option<(String, String, String, bool, String)> = sqlx::query_as(
        "SELECT oidc_sub, email, tenant_id, is_admin, display_name FROM users WHERE id=$1",
    )
    .bind(claims.uid)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten();
    let (sub, email, tenant_id, is_admin, _display) = row?;
    if tenant_id != claims.tenant {
        return None;
    }
    let perms = permissions_from_values(&claims.scopes, is_admin);
    Some((claims.uid, sub, email, claims.tenant, perms, claims.sid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_union_from_claims() {
        let vals = vec![
            "openid memories:read".to_string(),
            "documents:write,memories:read".to_string(),
            "unrelated".to_string(),
        ];
        let p = permissions_from_values(&vals, false);
        assert!(p.contains(PERM_MEMORIES_READ));
        assert!(p.contains(PERM_DOCUMENTS_WRITE));
        assert!(!p.contains(PERM_MEMORIES_DELETE));
        assert_eq!(p.len(), 2);
        assert_eq!(permissions_from_values(&vals, true).len(), 6);
    }

    #[test]
    fn claim_object_keys_are_roles() {
        let v = json!({"memories:read": {}, "admin": {}});
        let vals = values_from_claim(&v);
        assert!(vals.contains(&"memories:read".to_string()));
        assert!(vals.contains(&"admin".to_string()));
    }

    #[test]
    fn cookies_flags_and_names() {
        let mut cfg = Config::from_env().expect("config");
        cfg.cookie_secure = false;
        assert_eq!(access_cookie_name(&cfg), "cue_store_access");
        let c = refresh_cookie(&cfg, "tok");
        assert!(c.starts_with("cue_store_refresh=tok"));
        assert!(c.contains("Path=/auth") && c.contains("HttpOnly") && c.contains("SameSite=Lax"));
        assert!(!c.contains("Secure"));
        cfg.cookie_secure = true;
        assert_eq!(access_cookie_name(&cfg), "__Host-cue_store_access");
        assert_eq!(refresh_cookie_name(&cfg), "__Secure-cue_store_refresh");
        assert_eq!(auth_cookie_name(&cfg), "__Secure-cue_store_auth");
        let c = refresh_cookie(&cfg, "tok");
        assert!(c.starts_with("__Secure-cue_store_refresh=tok") && c.contains("Secure"));
        assert!(c.contains("Path=/auth"));
    }

    #[test]
    fn token_hash_is_deterministic_hex() {
        assert_eq!(token_hash("a"), token_hash("a"));
        assert_ne!(token_hash("a"), token_hash("b"));
        assert_eq!(sha256_hex("abc").len(), 64);
    }

    #[test]
    fn cursor_compare_constant_time_helper() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "abcd"));
    }

    #[test]
    fn api_key_generation_and_parsing() {
        let k = generate_api_key();
        assert!(k.raw.starts_with("csk_"));
        assert!(k.prefix.starts_with("csk_"));
        assert_eq!(parse_api_key_id(&k.raw), Some(k.id));
        assert_eq!(k.key_hash, token_hash(&k.raw));
        assert!(!k
            .prefix
            .contains(k.raw.split_once('_').map(|x| x.1).unwrap_or("")));
        assert!(parse_api_key_id("csk_bad_secret").is_none());
        assert!(parse_api_key_id("nope").is_none());
    }
}
