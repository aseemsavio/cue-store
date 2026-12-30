use std::env;

pub const PLACEHOLDER_SECRETS: &[&str] = &[
    "",
    "change-me",
    "change-me-to-a-long-random-string",
    "cue-store-dev-cursor-secret-change-me",
    "test-secret-123456",
    "dev-secret",
    "secret",
];

#[derive(Debug, Clone)]
pub struct Config {
    // Core
    pub database_url: String,
    pub bind_addr: String,
    pub public_origin: String,
    pub app_env: String,
    pub disable_auth: bool,
    pub cookie_secure: bool,
    pub admin_emails: Vec<String>,
    pub oidc_admin_roles: Vec<String>,
    pub impersonation_enabled: bool,

    // JWT / sessions
    pub jwt_keys_json: Option<String>,
    pub session_access_minutes: i64,
    pub session_idle_days: i64,
    pub session_absolute_days: i64,
    pub oauth_access_token_minutes: i64,
    pub oauth_refresh_idle_days: i64,
    pub oauth_refresh_absolute_days: i64,
    pub cursor_hmac_secret: String,

    // OIDC
    pub oidc_issuer: Option<String>,
    pub oidc_issuer_internal: Option<String>,
    pub oidc_client_id: Option<String>,
    pub oidc_client_secret: Option<String>,
    pub oidc_redirect_uri: Option<String>,
    pub oidc_scopes: String,
    pub oidc_extra_audiences: Vec<String>,
    pub oidc_allow_unverified_email: bool,
    pub oidc_tenant_claim: String,
    pub oidc_tenant_fallback_claims: Vec<String>,
    pub oidc_permission_claims: Vec<String>,
    #[allow(dead_code)]
    pub oidc_introspection: bool,

    // OAuth bridge
    pub oauth_allowed_redirect_origins: Vec<String>,
    pub oauth_dcr_rate_limit_per_hour: i64,

    // Stores
    pub qdrant_url: String,
    pub qdrant_api_key: Option<String>,
    pub qdrant_collection: String,
    pub qdrant_entities_collection: String,
    pub dgraph_url: String,
    pub dgraph_auth_token: Option<String>,

    // Embedder
    pub embedding_base_url: String,
    pub embedding_model: String,
    pub embedding_dim: usize,
    pub embedding_timeout_ms: u64,
    pub readyz_require_embedder: bool,

    // Limits
    pub max_inline_text_bytes: usize,
    pub max_doc_bytes: usize,
    pub max_chunks: usize,
    pub max_chunk_bytes: usize,
    pub max_query_limit: usize,
    pub rrf_k: f64,
    pub query_min_score: f32,
    pub entity_search_limit: usize,
    pub entity_search_min_score: f32,
    pub default_token_budget: usize,
    pub embed_batch: usize,

    // Observability
    pub log_format: String,
    #[allow(dead_code)]
    pub log_level: String,
    pub metrics_token: Option<String>,
    #[allow(dead_code)]
    pub otel_enabled: bool,
}

fn env_or(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}
fn env_nonempty(key: &str) -> Option<String> {
    env::var(key).ok().filter(|s| !s.trim().is_empty())
}
fn parse_bool(key: &str, default: bool) -> bool {
    match env::var(key) {
        Ok(v) => match v.trim().to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => default,
        },
        Err(_) => default,
    }
}
fn parse_num<T: std::str::FromStr>(key: &str, default: T) -> Result<T, String> {
    match env_nonempty(key) {
        None => Ok(default),
        Some(v) => v
            .trim()
            .parse::<T>()
            .map_err(|_| format!("{key} must be a valid number, got '{}'", v.trim())),
    }
}
fn split_csv(v: &str) -> Vec<String> {
    v.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let public_origin = env_or("PUBLIC_ORIGIN", "http://localhost:3000")
            .trim_end_matches('/')
            .to_string();
        let is_https = public_origin.starts_with("https://");
        let cookie_secure = parse_bool("COOKIE_SECURE", is_https);
        let app_env = env_or("APP_ENV", &env_or("ENVIRONMENT", "development")).to_lowercase();

        let session_access_minutes = parse_num::<i64>("SESSION_ACCESS_MINUTES", 30)?;
        let session_idle_days = parse_num::<i64>("SESSION_IDLE_DAYS", 30)?;
        let session_absolute_days = parse_num::<i64>("SESSION_ABSOLUTE_DAYS", 0)?;
        let oauth_access_token_minutes = parse_num::<i64>("OAUTH_ACCESS_TOKEN_MINUTES", 30)?;
        let oauth_refresh_idle_days = parse_num::<i64>("OAUTH_REFRESH_IDLE_DAYS", 30)?;
        let oauth_refresh_absolute_days = parse_num::<i64>("OAUTH_REFRESH_ABSOLUTE_DAYS", 0)?;
        let oauth_dcr_rate_limit_per_hour = parse_num::<i64>("OAUTH_DCR_RATE_LIMIT_PER_HOUR", 30)?;
        let embedding_dim = parse_num::<usize>("EMBEDDING_DIM", 384)?;
        let embedding_timeout_ms = parse_num::<u64>("EMBEDDING_TIMEOUT_MS", 10000)?;
        let max_inline_text_bytes = parse_num::<usize>("MAX_INLINE_TEXT_BYTES", 8192)?;
        let max_doc_bytes = parse_num::<usize>("MAX_DOC_BYTES", 5 * 1024 * 1024)?;
        let max_chunks = parse_num::<usize>("MAX_CHUNKS", 2000)?;
        let max_chunk_bytes = parse_num::<usize>("MAX_CHUNK_BYTES", 32768)?;
        let max_query_limit = parse_num::<usize>("MAX_QUERY_LIMIT", 100)?;
        let rrf_k = parse_num::<f64>("RRF_K", 60.0)?;
        let query_min_score = parse_num::<f32>("QUERY_MIN_SCORE", 0.55)?;
        let entity_search_limit = parse_num::<usize>("ENTITY_SEARCH_LIMIT", 5)?;
        let entity_search_min_score = parse_num::<f32>("ENTITY_SEARCH_MIN_SCORE", 0.45)?;
        let qdrant_collection = env_or("QDRANT_COLLECTION", "memories_v1");
        let qdrant_entities_collection = env_or("QDRANT_ENTITIES_COLLECTION", "entities_v1");
        if qdrant_collection.trim().is_empty() || qdrant_entities_collection.trim().is_empty() {
            return Err(
                "QDRANT_COLLECTION and QDRANT_ENTITIES_COLLECTION must not be empty".into(),
            );
        }
        if qdrant_collection == qdrant_entities_collection {
            return Err("QDRANT_ENTITIES_COLLECTION must differ from QDRANT_COLLECTION".into());
        }
        let default_token_budget = parse_num::<usize>("DEFAULT_TOKEN_BUDGET", 800)?;
        let embed_batch = parse_num::<usize>("EMBED_BATCH", 64)?;

        if session_access_minutes <= 0 {
            return Err("SESSION_ACCESS_MINUTES must be > 0".into());
        }
        if session_idle_days <= 0 {
            return Err("SESSION_IDLE_DAYS must be > 0".into());
        }
        if session_absolute_days < 0 {
            return Err("SESSION_ABSOLUTE_DAYS must be >= 0".into());
        }
        if oauth_access_token_minutes <= 0 {
            return Err("OAUTH_ACCESS_TOKEN_MINUTES must be > 0".into());
        }
        if oauth_refresh_idle_days <= 0 {
            return Err("OAUTH_REFRESH_IDLE_DAYS must be > 0".into());
        }
        if oauth_refresh_absolute_days < 0 {
            return Err("OAUTH_REFRESH_ABSOLUTE_DAYS must be >= 0".into());
        }
        if embedding_dim == 0 || embedding_dim > 4096 {
            return Err("EMBEDDING_DIM out of range".into());
        }
        if embed_batch == 0 || embed_batch > 64 {
            return Err("EMBED_BATCH must be between 1 and 64".into());
        }
        if max_query_limit == 0 {
            return Err("MAX_QUERY_LIMIT must be > 0".into());
        }
        if !query_min_score.is_finite() || !(0.0..=1.0).contains(&query_min_score) {
            return Err("QUERY_MIN_SCORE must be between 0 and 1".into());
        }
        if entity_search_limit == 0 || entity_search_limit > 20 {
            return Err("ENTITY_SEARCH_LIMIT must be between 1 and 20".into());
        }
        if !entity_search_min_score.is_finite() || !(0.0..=1.0).contains(&entity_search_min_score) {
            return Err("ENTITY_SEARCH_MIN_SCORE must be between 0 and 1".into());
        }

        let admin_roles_raw = env_or("OIDC_ADMIN_ROLES", "admin");
        let mut admin_roles = split_csv(&admin_roles_raw);
        if admin_roles.is_empty() {
            admin_roles.push("admin".to_string());
        }
        let tenant_fallback = split_csv(&env_or(
            "OIDC_TENANT_FALLBACK_CLAIMS",
            "org_id,urn:zitadel:iam:user:resourceowner:id,urn:zitadel:iam:org:id",
        ));
        let permission_claims = split_csv(&env_or(
            "OIDC_PERMISSION_CLAIMS",
            "scope,roles,permissions,groups,urn:zitadel:iam:org:project:roles",
        ));
        let cursor_hmac_secret = env_nonempty("CURSOR_HMAC_SECRET")
            .unwrap_or_else(|| "cue-store-dev-cursor-secret-change-me".to_string());
        Ok(Self {
            database_url: env_or(
                "DATABASE_URL",
                "postgres://cue_store:cue_store@localhost:5432/cue_store",
            ),
            bind_addr: env_or("BIND_ADDR", "0.0.0.0:3000"),
            public_origin,
            app_env,
            disable_auth: parse_bool("DISABLE_AUTH", false),
            cookie_secure,
            admin_emails: split_csv(&env_or("ADMIN_EMAILS", ""))
                .iter()
                .map(|s| s.to_lowercase())
                .collect(),
            oidc_admin_roles: admin_roles,
            impersonation_enabled: parse_bool("IMPERSONATION_ENABLED", false),
            jwt_keys_json: env_nonempty("JWT_KEYS"),
            session_access_minutes,
            session_idle_days,
            session_absolute_days,
            oauth_access_token_minutes,
            oauth_refresh_idle_days,
            oauth_refresh_absolute_days,
            cursor_hmac_secret,
            oidc_issuer: env_nonempty("OIDC_ISSUER"),
            oidc_issuer_internal: env_nonempty("OIDC_ISSUER_INTERNAL"),
            oidc_client_id: env_nonempty("OIDC_CLIENT_ID"),
            oidc_client_secret: env_nonempty("OIDC_CLIENT_SECRET"),
            oidc_redirect_uri: env_nonempty("OIDC_REDIRECT_URI"),
            oidc_scopes: env_or("OIDC_SCOPES", "openid profile email offline_access"),
            oidc_extra_audiences: split_csv(&env_or("OIDC_EXTRA_AUDIENCES", "")),
            oidc_allow_unverified_email: parse_bool("OIDC_ALLOW_UNVERIFIED_EMAIL", false),
            oidc_tenant_claim: env_or("OIDC_TENANT_CLAIM", "tenant_id"),
            oidc_tenant_fallback_claims: tenant_fallback,
            oidc_permission_claims: permission_claims,
            oidc_introspection: parse_bool("OIDC_INTROSPECTION", true),
            oauth_allowed_redirect_origins: split_csv(&env_or(
                "OAUTH_ALLOWED_REDIRECT_ORIGINS",
                "",
            ))
            .iter()
            .map(|s| s.trim_end_matches('/').to_string())
            .collect(),
            oauth_dcr_rate_limit_per_hour,
            qdrant_url: env_or("QDRANT_URL", "http://localhost:6333")
                .trim_end_matches('/')
                .to_string(),
            qdrant_api_key: env_nonempty("QDRANT_API_KEY"),
            qdrant_collection,
            qdrant_entities_collection,
            dgraph_url: env_or("DGRAPH_URL", "http://localhost:8080")
                .trim_end_matches('/')
                .to_string(),
            dgraph_auth_token: env_nonempty("DGRAPH_AUTH_TOKEN"),
            embedding_base_url: env_or("EMBEDDING_BASE_URL", "http://localhost:8081")
                .trim_end_matches('/')
                .to_string(),
            embedding_model: env_or("EMBEDDING_MODEL", "BAAI/bge-small-en-v1.5"),
            embedding_dim,
            embedding_timeout_ms,
            readyz_require_embedder: parse_bool("READYZ_REQUIRE_EMBEDDER", true),
            max_inline_text_bytes,
            max_doc_bytes,
            max_chunks,
            max_chunk_bytes,
            max_query_limit,
            rrf_k,
            query_min_score,
            entity_search_limit,
            entity_search_min_score,
            default_token_budget,
            embed_batch,
            log_format: env_or("LOG_FORMAT", "json").to_lowercase(),
            log_level: env_or("LOG_LEVEL", "info"),
            metrics_token: env_nonempty("METRICS_TOKEN"),
            otel_enabled: env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false),
        })
    }

    pub fn is_production(&self) -> bool {
        self.app_env == "production" || self.public_origin.starts_with("https://")
    }

    pub fn validate_startup(&self) -> Result<(), String> {
        if self.disable_auth && self.is_production() {
            return Err(
                "DISABLE_AUTH=true is local-only and refused in production. Configure OIDC instead."
                    .into(),
            );
        }
        if self.disable_auth {
            return Ok(());
        }
        if self.is_production() {
            if self.public_origin.starts_with("https://") && !self.cookie_secure {
                return Err(
                    "PUBLIC_ORIGIN is HTTPS but COOKIE_SECURE=false. Set COOKIE_SECURE=true."
                        .into(),
                );
            }
            let secret = self.cursor_hmac_secret.as_str();
            if PLACEHOLDER_SECRETS.contains(&secret) || secret.len() < 16 {
                return Err("CURSOR_HMAC_SECRET is missing, too short, or a default placeholder. Set a long random secret (>=16 chars) in production.".into());
            }
            if self.jwt_keys_json.is_none() {
                return Err("JWT_KEYS is required in production (JSON array of [{kid, private_key_pkcs8_pem}]).".into());
            }
        }
        Ok(())
    }

    pub fn oidc_enabled(&self) -> bool {
        !self.disable_auth && self.oidc_issuer.is_some() && self.oidc_client_id.is_some()
    }
    pub fn allowed_audiences(&self) -> Vec<String> {
        let mut v = Vec::new();
        if let Some(id) = &self.oidc_client_id {
            if !id.is_empty() {
                v.push(id.clone());
            }
        }
        for a in &self.oidc_extra_audiences {
            if !v.contains(a) {
                v.push(a.clone());
            }
        }
        v
    }
    pub fn is_admin_email(&self, email: &str) -> bool {
        let email = email.trim().to_lowercase();
        !email.is_empty() && self.admin_emails.iter().any(|e| e == &email)
    }
    pub fn server_issuer(&self) -> Option<String> {
        self.oidc_issuer_internal
            .clone()
            .or_else(|| self.oidc_issuer.clone())
    }
    pub fn host_override(&self) -> Option<String> {
        self.oidc_issuer_internal.as_ref()?;
        let ext = self.oidc_issuer.clone()?;
        if let Ok(u) = url::Url::parse(&ext) {
            u.host_str().map(|h| {
                if let Some(p) = u.port() {
                    format!("{}:{}", h, p)
                } else {
                    h.to_string()
                }
            })
        } else {
            None
        }
    }
    pub fn rewrite_to_server(&self, external_url: &str) -> String {
        if let (Some(internal), Some(ext)) = (&self.oidc_issuer_internal, &self.oidc_issuer) {
            if external_url.starts_with(ext.trim_end_matches('/')) {
                return external_url.replacen(
                    ext.trim_end_matches('/'),
                    internal.trim_end_matches('/'),
                    1,
                );
            }
        }
        external_url.to_string()
    }
    pub fn effective_redirect_uri(&self) -> String {
        self.oidc_redirect_uri
            .clone()
            .unwrap_or_else(|| format!("{}/auth/callback", self.public_origin))
    }
    pub fn mcp_issuer(&self) -> String {
        format!("{}/oauth", self.public_origin)
    }
    pub fn mcp_audience(&self) -> String {
        format!("{}/mcp", self.public_origin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Config {
        Config {
            database_url: "postgres://x".into(),
            bind_addr: "127.0.0.1:3000".into(),
            public_origin: "https://cue.example.com".into(),
            app_env: "production".into(),
            disable_auth: false,
            cookie_secure: true,
            admin_emails: vec![],
            oidc_admin_roles: vec!["admin".into()],
            impersonation_enabled: false,
            jwt_keys_json: Some("[]".into()),
            session_access_minutes: 30,
            session_idle_days: 30,
            session_absolute_days: 0,
            oauth_access_token_minutes: 30,
            oauth_refresh_idle_days: 30,
            oauth_refresh_absolute_days: 0,
            cursor_hmac_secret: "a-very-long-random-production-secret".into(),
            oidc_issuer: None,
            oidc_issuer_internal: None,
            oidc_client_id: None,
            oidc_client_secret: None,
            oidc_redirect_uri: None,
            oidc_scopes: "openid".into(),
            oidc_extra_audiences: vec![],
            oidc_allow_unverified_email: false,
            oidc_tenant_claim: "tenant_id".into(),
            oidc_tenant_fallback_claims: vec![],
            oidc_permission_claims: vec!["scope".into()],
            oidc_introspection: true,
            oauth_allowed_redirect_origins: vec![],
            oauth_dcr_rate_limit_per_hour: 30,
            qdrant_url: "http://qdrant:6333".into(),
            qdrant_api_key: None,
            qdrant_collection: "memories_v1".into(),
            qdrant_entities_collection: "entities_v1".into(),
            dgraph_url: "http://dgraph:8080".into(),
            dgraph_auth_token: None,
            embedding_base_url: "http://embedder:80".into(),
            embedding_model: "BAAI/bge-small-en-v1.5".into(),
            embedding_dim: 384,
            embedding_timeout_ms: 10000,
            readyz_require_embedder: true,
            max_inline_text_bytes: 8192,
            max_doc_bytes: 5242880,
            max_chunks: 2000,
            max_chunk_bytes: 32768,
            max_query_limit: 100,
            rrf_k: 60.0,
            query_min_score: 0.55,
            entity_search_limit: 5,
            entity_search_min_score: 0.45,
            default_token_budget: 800,
            embed_batch: 64,
            log_format: "json".into(),
            log_level: "info".into(),
            metrics_token: None,
            otel_enabled: false,
        }
    }

    #[test]
    fn prod_rejects_placeholder_cursor_secret() {
        let mut c = base();
        c.cursor_hmac_secret = "change-me".into();
        assert!(c.validate_startup().is_err());
        c.cursor_hmac_secret = "a-very-long-random-production-secret".into();
        assert!(c.validate_startup().is_ok());
    }

    #[test]
    fn prod_rejects_insecure_cookie_on_https() {
        let mut c = base();
        c.cookie_secure = false;
        assert!(c.validate_startup().is_err());
    }

    #[test]
    fn prod_requires_jwt_keys() {
        let mut c = base();
        c.jwt_keys_json = None;
        assert!(c.validate_startup().is_err());
    }

    #[test]
    fn dev_allows_disable_auth() {
        let mut c = base();
        c.app_env = "development".into();
        c.public_origin = "http://localhost:3000".into();
        c.disable_auth = true;
        c.cookie_secure = false;
        assert!(c.validate_startup().is_ok());
    }

    #[test]
    fn prod_rejects_disable_auth() {
        let mut c = base();
        c.disable_auth = true;
        assert!(c.validate_startup().is_err());
    }

    #[test]
    fn audiences_include_client_and_extras() {
        let mut c = base();
        c.oidc_client_id = Some("cid".into());
        c.oidc_extra_audiences = vec!["api".into()];
        assert_eq!(c.allowed_audiences(), vec!["cid", "api"]);
    }
}
