use crate::auth::AppState;
use crate::error::ApiError;
use axum::extract::{ConnectInfo, Form, OriginalUri, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::auth::{
    all_permissions, audit, constant_time_eq, is_known_permission, parse_cookies, pkce_challenge,
    random_str, random_token, sha256_hex, token_hash, web_cookie_session, ALL_PERMISSIONS,
};
use crate::ids::new_id;

const STANDARD_SCOPES: &[&str] = &["openid", "profile", "email", "offline_access"];
const DEFAULT_CLIENT_SCOPE: &str = "openid profile email memories:read memories:write memories:delete documents:read documents:write documents:delete";
pub const CLAUDE_CALLBACK: &str = "https://claude.ai/api/mcp/auth_callback";

fn oauth_error(status: StatusCode, code: &str, desc: &str) -> Response {
    let mut resp = (
        status,
        Json(json!({"error": code, "error_description": desc})),
    )
        .into_response();
    {
        let v = HeaderValue::from_static("no-store");
        resp.headers_mut().insert(header::CACHE_CONTROL, v);
    }
    resp
}

fn oauth_error_basic(status: StatusCode, code: &str, desc: &str) -> Response {
    let mut resp = oauth_error(status, code, desc);
    {
        let v = HeaderValue::from_static("Basic realm=\"cue-store\"");
        resp.headers_mut().insert(header::WWW_AUTHENTICATE, v);
    }
    resp
}

fn no_store_json(status: StatusCode, body: Value) -> Response {
    let mut resp = (status, Json(body)).into_response();
    {
        let v = HeaderValue::from_static("no-store");
        resp.headers_mut().insert(header::CACHE_CONTROL, v);
    }
    {
        let v = HeaderValue::from_static("no-cache");
        resp.headers_mut().insert(header::PRAGMA, v);
    }
    resp
}

// ---------------- Well-known metadata ----------------

pub async fn protected_resource_metadata(State(state): State<Arc<AppState>>) -> Json<Value> {
    let origin = &state.config.public_origin;
    Json(json!({
        "resource": format!("{origin}/mcp"),
        "authorization_servers": [origin],
        "bearer_methods_supported": ["header"],
        "scopes_supported": ALL_PERMISSIONS,
        "resource_name": "cue-store MCP"
    }))
}

pub async fn authorization_server_metadata(State(state): State<Arc<AppState>>) -> Json<Value> {
    let origin = &state.config.public_origin;
    Json(json!({
        "issuer": origin,
        "authorization_endpoint": format!("{origin}/oauth/authorize"),
        "token_endpoint": format!("{origin}/oauth/token"),
        "registration_endpoint": format!("{origin}/oauth/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none", "client_secret_basic", "client_secret_post"],
        "scopes_supported": ["openid", "profile", "email", "memories:read", "memories:write", "memories:delete", "documents:read", "documents:write", "documents:delete"],
        "authorization_response_iss_parameter_supported": true,
        "revocation_endpoint": format!("{origin}/oauth/revoke"),
    }))
}

// ---------------- Dynamic Client Registration ----------------

#[derive(Debug, Deserialize)]
pub struct RegisterRequest {
    #[serde(default)]
    pub redirect_uris: Vec<String>,
    #[serde(default)]
    pub client_name: Option<String>,
    #[serde(default)]
    pub grant_types: Option<Vec<String>>,
    #[serde(default)]
    pub response_types: Option<Vec<String>>,
    #[serde(default)]
    pub token_endpoint_auth_method: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
}

pub fn validate_redirect_uri(uri: &str, allowed_origins: &[String]) -> Result<(), String> {
    if uri.is_empty() || uri.len() > 2048 {
        return Err("redirect_uri length is invalid".into());
    }
    if uri.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("redirect_uri contains invalid characters".into());
    }
    let parsed = url::Url::parse(uri).map_err(|_| "redirect_uri is not a valid URL".to_string())?;
    if parsed.fragment().is_some() {
        return Err("redirect_uri must not contain a fragment".into());
    }
    let scheme = parsed.scheme().to_ascii_lowercase();
    match scheme.as_str() {
        "https" => {
            if uri == CLAUDE_CALLBACK {
                return Ok(());
            }
            let host = parsed
                .host_str()
                .ok_or_else(|| "redirect_uri missing host".to_string())?;
            let port = parsed.port();
            let origin = match port {
                Some(p) => format!("https://{}:{}", host, p),
                None => format!("https://{}", host),
            };
            if allowed_origins
                .iter()
                .any(|o| o.trim_end_matches('/').eq_ignore_ascii_case(&origin))
            {
                Ok(())
            } else {
                Err("https redirect origin is not allowlisted".into())
            }
        }
        "http" => {
            let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
            if host == "localhost" || host == "127.0.0.1" || host == "::1" || host == "[::1]" {
                Ok(())
            } else {
                Err("http redirect_uri must be loopback".into())
            }
        }
        "javascript" | "data" | "file" | "vbscript" | "blob" | "about" | "ftp" => {
            Err("redirect_uri scheme is not allowed".into())
        }
        _ => {
            // Custom native-app schemes are allowed (for example cursor://).
            if parsed.scheme().is_empty() {
                Err("redirect_uri scheme is invalid".into())
            } else {
                Ok(())
            }
        }
    }
}

fn client_ip(headers: &HeaderMap, addr: SocketAddr) -> String {
    if let Some(xff) = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64)
    {
        return xff.to_string();
    }
    if let Some(real) = headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64)
    {
        return real.to_string();
    }
    addr.ip().to_string()
}

pub async fn register(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<RegisterRequest>,
) -> Result<Response, ApiError> {
    let cfg = &state.config;
    let ip = client_ip(&headers, addr);
    sqlx::query("INSERT INTO oauth_dcr_events (ip) VALUES ($1)")
        .bind(&ip)
        .execute(&state.pool)
        .await?;
    if cfg.oauth_dcr_rate_limit_per_hour > 0 {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM oauth_dcr_events WHERE ip=$1 AND created_at > now() - interval '1 hour'",
        )
        .bind(&ip)
        .fetch_one(&state.pool)
        .await?;
        if count > cfg.oauth_dcr_rate_limit_per_hour {
            let mut resp = oauth_error(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "registration rate limit exceeded",
            );
            {
                let v = HeaderValue::from_static("3600");
                resp.headers_mut().insert(header::RETRY_AFTER, v);
            }
            return Ok(resp);
        }
    }

    if req.redirect_uris.is_empty() {
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "redirect_uris must contain at least one URI",
        ));
    }
    if req.redirect_uris.len() > 10 {
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "too many redirect_uris",
        ));
    }
    let mut seen = HashSet::new();
    for uri in &req.redirect_uris {
        if !seen.insert(uri.clone()) {
            return Ok(oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_redirect_uri",
                "redirect_uris must be unique",
            ));
        }
        if let Err(msg) = validate_redirect_uri(uri, &cfg.oauth_allowed_redirect_origins) {
            return Ok(oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_redirect_uri",
                &format!("{msg}: {uri}"),
            ));
        }
    }
    let auth_method = req
        .token_endpoint_auth_method
        .clone()
        .unwrap_or_else(|| "none".to_string());
    if !["none", "client_secret_basic", "client_secret_post"].contains(&auth_method.as_str()) {
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "unsupported token_endpoint_auth_method",
        ));
    }
    let grant_types = req
        .grant_types
        .clone()
        .unwrap_or_else(|| vec!["authorization_code".into(), "refresh_token".into()]);
    if grant_types.is_empty()
        || grant_types
            .iter()
            .any(|g| g != "authorization_code" && g != "refresh_token")
    {
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "unsupported grant_types",
        ));
    }
    let response_types = req
        .response_types
        .clone()
        .unwrap_or_else(|| vec!["code".into()]);
    if response_types.is_empty() || response_types.iter().any(|r| r != "code") {
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "unsupported response_types",
        ));
    }
    let scope_raw = req
        .scope
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_CLIENT_SCOPE.to_string());
    let scope_tokens = parse_scope(&scope_raw);
    if std::str::from_utf8(scope_raw.as_bytes()).is_err()
        || validate_scope_tokens(&scope_tokens).is_err()
    {
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "invalid scope",
        ));
    }
    let canonical_scope = scope_tokens.join(" ");

    let client_id = format!("cue_{}", random_str(24));
    let (secret, secret_hash) = if auth_method == "none" {
        (None, String::new())
    } else {
        let s = random_token();
        let h = sha256_hex(&s);
        (Some(s), h)
    };
    let client_name = req
        .client_name
        .as_deref()
        .map(|s| s.trim().chars().take(200).collect::<String>())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "MCP client".to_string());
    sqlx::query(
        r#"INSERT INTO oauth_clients
           (client_id, client_secret_hash, client_name, redirect_uris, grant_types, response_types, scope, token_endpoint_auth_method)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8)"#,
    )
    .bind(&client_id)
    .bind(&secret_hash)
    .bind(&client_name)
    .bind(&req.redirect_uris)
    .bind(&grant_types)
    .bind(&response_types)
    .bind(&canonical_scope)
    .bind(&auth_method)
    .execute(&state.pool)
    .await?;

    let mut body = serde_json::Map::new();
    body.insert("client_id".into(), json!(client_id));
    if let Some(s) = secret {
        body.insert("client_secret".into(), json!(s));
        body.insert("client_secret_expires_at".into(), json!(0));
    }
    body.insert(
        "client_id_issued_at".into(),
        json!(OffsetDateTime::now_utc().unix_timestamp()),
    );
    body.insert("client_name".into(), json!(client_name));
    body.insert("redirect_uris".into(), json!(req.redirect_uris));
    body.insert("grant_types".into(), json!(grant_types));
    body.insert("response_types".into(), json!(response_types));
    body.insert("token_endpoint_auth_method".into(), json!(auth_method));
    body.insert("scope".into(), json!(canonical_scope));
    Ok(no_store_json(StatusCode::CREATED, Value::Object(body)))
}

// ---------------- Scopes, clients, codes ----------------

fn parse_scope(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in raw.split(|c: char| c.is_whitespace() || c == ',') {
        let t = tok.trim();
        if !t.is_empty() && !out.iter().any(|x| x == t) {
            out.push(t.to_string());
        }
    }
    out
}

fn validate_scope_tokens(tokens: &[String]) -> Result<(), String> {
    for t in tokens {
        if STANDARD_SCOPES.contains(&t.as_str()) || is_known_permission(t) {
            continue;
        }
        return Err(format!("unknown scope: {t}"));
    }
    Ok(())
}

fn effective_permissions(tokens: &[String], session_perms: &BTreeSet<String>) -> Vec<String> {
    let requested: Vec<String> = tokens
        .iter()
        .filter(|t| is_known_permission(t))
        .cloned()
        .collect();
    if requested.is_empty() {
        session_perms.iter().cloned().collect()
    } else {
        requested
    }
}

fn consent_matches(consent_scope: &str, required: &[String]) -> bool {
    let have: HashSet<String> = parse_scope(consent_scope).into_iter().collect();
    required.iter().all(|r| have.contains(r))
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct ClientRow {
    client_id: String,
    client_secret_hash: String,
    client_name: Option<String>,
    redirect_uris: Vec<String>,
    grant_types: Vec<String>,
    scope: String,
    token_endpoint_auth_method: String,
}

async fn load_client(state: &AppState, client_id: &str) -> Result<Option<ClientRow>, ApiError> {
    let row: Option<ClientRow> = sqlx::query_as(
        "SELECT client_id, client_secret_hash, client_name, redirect_uris, grant_types, scope, token_endpoint_auth_method FROM oauth_clients WHERE client_id=$1",
    )
    .bind(client_id)
    .fetch_optional(&state.pool)
    .await?;
    Ok(row)
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn append_query(base: &str, pairs: &[(&str, &str)]) -> String {
    let relative = base.starts_with('/') && !base.starts_with("//");
    let target = if relative {
        format!("http://cue-store.invalid{base}")
    } else {
        base.to_string()
    };
    match url::Url::parse(&target) {
        Ok(mut url) => {
            {
                let mut qp = url.query_pairs_mut();
                for (k, v) in pairs {
                    qp.append_pair(k, v);
                }
            }
            if relative {
                let mut out = url.path().to_string();
                if let Some(q) = url.query() {
                    out.push('?');
                    out.push_str(q);
                }
                if let Some(f) = url.fragment() {
                    out.push('#');
                    out.push_str(f);
                }
                out
            } else {
                url.to_string()
            }
        }
        Err(_) => base.to_string(),
    }
}

fn error_redirect(
    redirect_uri: &str,
    state_param: Option<&str>,
    error: &str,
    desc: &str,
    issuer: &str,
) -> Response {
    let mut pairs: Vec<(&str, &str)> = vec![("error", error), ("error_description", desc)];
    if let Some(s) = state_param {
        pairs.push(("state", s));
    }
    pairs.push(("iss", issuer));
    let loc = append_query(redirect_uri, &pairs);
    redirect_to(&loc, Vec::new())
}

fn redirect_to(location: &str, cookies: Vec<String>) -> Response {
    let mut resp = (
        StatusCode::FOUND,
        [(header::LOCATION, location.to_string())],
    )
        .into_response();
    for c in cookies {
        if let Ok(v) = HeaderValue::from_str(&c) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}

struct AuthorizeRequest {
    client: ClientRow,
    redirect_uri: String,
    state: Option<String>,
    scope_raw: String,
    tokens: Vec<String>,
    code_challenge: String,
    code_challenge_method: String,
}

enum AuthorizeParseError {
    Direct(Response),
    Redirect {
        redirect_uri: String,
        state: Option<String>,
        error: &'static str,
        desc: String,
    },
}

#[allow(clippy::too_many_arguments)]
async fn parse_authorize(
    state: &AppState,
    client_id: &str,
    redirect_uri: &str,
    response_type: Option<&str>,
    state_param: Option<&str>,
    scope_param: Option<&str>,
    code_challenge: Option<&str>,
    code_challenge_method: Option<&str>,
) -> Result<AuthorizeRequest, AuthorizeParseError> {
    let client = match load_client(state, client_id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return Err(AuthorizeParseError::Direct(oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_client",
                "unknown client_id",
            )))
        }
        Err(e) => return Err(AuthorizeParseError::Direct(e.into_response())),
    };
    if redirect_uri.is_empty() || !client.redirect_uris.iter().any(|u| u == redirect_uri) {
        return Err(AuthorizeParseError::Direct(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "redirect_uri is not registered for this client",
        )));
    }
    let issuer = state.config.public_origin.clone();
    let redirect_err = |error: &'static str, desc: &str| AuthorizeParseError::Redirect {
        redirect_uri: redirect_uri.to_string(),
        state: state_param.map(|s| s.to_string()),
        error,
        desc: desc.to_string(),
    };
    if response_type.unwrap_or("") != "code" {
        return Err(redirect_err(
            "unsupported_response_type",
            "response_type must be code",
        ));
    }
    let challenge = code_challenge.unwrap_or("").trim().to_string();
    if challenge.is_empty() {
        return Err(redirect_err(
            "invalid_request",
            "code_challenge is required (PKCE)",
        ));
    }
    if challenge.len() < 43 || challenge.len() > 128 {
        return Err(redirect_err("invalid_request", "code_challenge is invalid"));
    }
    let method = code_challenge_method.unwrap_or("").trim().to_string();
    if method != "S256" {
        return Err(redirect_err(
            "invalid_request",
            "code_challenge_method must be S256",
        ));
    }
    let scope_raw = scope_param
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| client.scope.clone());
    let tokens = parse_scope(&scope_raw);
    if validate_scope_tokens(&tokens).is_err() {
        return Err(redirect_err(
            "invalid_scope",
            "requested scope is not supported",
        ));
    }
    let registered: Vec<String> = parse_scope(&client.scope);
    if tokens.iter().any(|t| !registered.contains(t)) {
        return Err(redirect_err(
            "invalid_scope",
            "requested scope is not registered for this client",
        ));
    }
    let _ = issuer;
    Ok(AuthorizeRequest {
        client,
        redirect_uri: redirect_uri.to_string(),
        state: state_param.map(|s| s.to_string()),
        scope_raw,
        tokens,
        code_challenge: challenge,
        code_challenge_method: method,
    })
}

async fn issue_code(
    state: &AppState,
    req: &AuthorizeRequest,
    user_id: Uuid,
    oidc_sub: &str,
    email: &str,
    perms: &[String],
) -> Result<String, ApiError> {
    let raw = random_token();
    let hash = sha256_hex(&raw);
    let expires = OffsetDateTime::now_utc() + time::Duration::seconds(60);
    sqlx::query(
        r#"INSERT INTO oauth_codes
           (code, client_id, redirect_uri, scope, code_challenge, code_challenge_method,
            user_id, oidc_sub, scopes, email, expires_at, consumed)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,false)"#,
    )
    .bind(&hash)
    .bind(&req.client.client_id)
    .bind(&req.redirect_uri)
    .bind(&req.scope_raw)
    .bind(&req.code_challenge)
    .bind(&req.code_challenge_method)
    .bind(user_id)
    .bind(oidc_sub)
    .bind(perms.to_vec())
    .bind(email)
    .bind(expires)
    .execute(&state.pool)
    .await?;
    Ok(raw)
}

fn csrf_cookie(state: &AppState, token: &str) -> String {
    let cfg = &state.config;
    let mut c = cookie::Cookie::new("cue_store_oauth_csrf".to_string(), token.to_string());
    c.set_path("/oauth");
    c.set_http_only(true);
    c.set_same_site(cookie::SameSite::Lax);
    if cfg.cookie_secure {
        c.set_secure(true);
    }
    c.set_max_age(cookie::time::Duration::seconds(600));
    c.to_string()
}

const CONSENT_HTML_HEAD: &str = r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Authorize cue-store</title><style>
:root{color-scheme:dark}
*{box-sizing:border-box}
body{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;background:#121212;color:#ffffff;font-family:Inter,system-ui,-apple-system,Segoe UI,Roboto,sans-serif;padding:24px}
.card{width:100%;max-width:440px;background:#181818;border:1px solid #2a2a2a;border-radius:16px;padding:32px}
.brand{display:inline-flex;align-items:center;font-size:12px;letter-spacing:.12em;text-transform:uppercase;color:#1ed760;font-weight:700;margin-bottom:16px}
h1{font-size:24px;line-height:1.25;margin:0 0 8px}
p{color:#b3b3b3;font-size:14px;line-height:1.5;margin:0 0 18px}
.client{color:#ffffff;font-weight:600}
ul{list-style:none;padding:0;margin:0 0 24px;display:flex;flex-wrap:wrap;gap:8px}
li{background:#1f1f1f;color:#b3b3b3;border:1px solid #2a2a2a;border-radius:9999px;padding:8px 12px;font-size:12px}
.actions{display:flex;gap:12px;justify-content:flex-end}
button{border:0;border-radius:9999px;padding:12px 22px;font-size:14px;font-weight:600;cursor:pointer}
.approve{background:#1ed760;color:#121212}
.deny{background:#1f1f1f;color:#ffffff;border:1px solid #2a2a2a}
.foot{margin-top:18px;font-size:12px;color:#7a7a7a}
</style></head><body><main class="card">"#;
const CONSENT_HTML_TAIL: &str = "</main></body></html>";

// ---------------- Authorize (consent) ----------------

pub async fn authorize_get(
    State(state): State<Arc<AppState>>,
    OriginalUri(original_uri): OriginalUri,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let issuer = state.config.public_origin.clone();
    let client_id = params.get("client_id").map(|s| s.as_str()).unwrap_or("");
    let redirect_uri = params.get("redirect_uri").map(|s| s.as_str()).unwrap_or("");
    let state_param = params.get("state").map(|s| s.as_str());
    let req = match parse_authorize(
        &state,
        client_id,
        redirect_uri,
        params.get("response_type").map(|s| s.as_str()),
        state_param,
        params.get("scope").map(|s| s.as_str()),
        params.get("code_challenge").map(|s| s.as_str()),
        params.get("code_challenge_method").map(|s| s.as_str()),
    )
    .await
    {
        Ok(r) => r,
        Err(AuthorizeParseError::Direct(resp)) => return Ok(resp),
        Err(AuthorizeParseError::Redirect {
            redirect_uri,
            state,
            error,
            desc,
        }) => {
            return Ok(error_redirect(
                &redirect_uri,
                state.as_deref(),
                error,
                &desc,
                &issuer,
            ))
        }
    };

    let Some((user_id, oidc_sub, email, tenant_id, perms, _sid)) =
        web_cookie_session(&state, &headers).await
    else {
        let return_to = original_uri.to_string();
        let loc = append_query("/auth/login", &[("return_to", return_to.as_str())]);
        return Ok(redirect_to(&loc, Vec::new()));
    };
    let effective = effective_permissions(&req.tokens, &perms);
    if effective.iter().any(|p| !perms.contains(p)) {
        return Ok(error_redirect(
            &req.redirect_uri,
            req.state.as_deref(),
            "invalid_scope",
            "user is not permitted the requested scope",
            &issuer,
        ));
    }
    let standard: Vec<String> = req
        .tokens
        .iter()
        .filter(|t| STANDARD_SCOPES.contains(&t.as_str()))
        .cloned()
        .collect();
    let mut required: Vec<String> = standard.clone();
    for p in &effective {
        if !required.contains(p) {
            required.push(p.clone());
        }
    }

    // Reuse an existing consent for this user/client/scope.
    let existing: Option<String> =
        sqlx::query_scalar("SELECT scope FROM oauth_consents WHERE user_id=$1 AND client_id=$2")
            .bind(user_id)
            .bind(&req.client.client_id)
            .fetch_optional(&state.pool)
            .await?;
    if let Some(consent_scope) = existing {
        if consent_matches(&consent_scope, &required) {
            let code = issue_code(&state, &req, user_id, &oidc_sub, &email, &effective).await?;
            let mut pairs: Vec<(&str, &str)> = vec![("code", code.as_str())];
            if let Some(st) = req.state.as_deref() {
                pairs.push(("state", st));
            }
            pairs.push(("iss", issuer.as_str()));
            let loc = append_query(&req.redirect_uri, &pairs);
            audit(
                &state.pool,
                &tenant_id,
                &email,
                "oauth.consent.reused",
                Some(&req.client.client_id),
                json!({"scopes": effective}),
            )
            .await;
            return Ok(redirect_to(&loc, Vec::new()));
        }
    }

    let csrf = random_token();
    let client_name = req
        .client
        .client_name
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| req.client.client_id.clone());
    let mut perms_html = String::new();
    for p in if effective.is_empty() {
        &required
    } else {
        &effective
    } {
        perms_html.push_str(&format!("<li>{}</li>", html_escape(p)));
    }
    let hidden = format!(
        r#"<form method="post" action="/oauth/authorize">
<input type="hidden" name="csrf" value="{}">
<input type="hidden" name="response_type" value="code">
<input type="hidden" name="client_id" value="{}">
<input type="hidden" name="redirect_uri" value="{}">
<input type="hidden" name="scope" value="{}">
<input type="hidden" name="state" value="{}">
<input type="hidden" name="code_challenge" value="{}">
<input type="hidden" name="code_challenge_method" value="{}">
<div class="actions"><button class="deny" type="submit" name="decision" value="deny">Deny</button><button class="approve" type="submit" name="decision" value="approve">Approve</button></div>
</form>"#,
        html_escape(&csrf),
        html_escape(&req.client.client_id),
        html_escape(&req.redirect_uri),
        html_escape(&req.scope_raw),
        html_escape(req.state.as_deref().unwrap_or("")),
        html_escape(&req.code_challenge),
        html_escape(&req.code_challenge_method),
    );
    let html = format!(
        "{CONSENT_HTML_HEAD}<div class=\"brand\">cue-store</div><h1>Authorize <span class=\"client\">{}</span></h1><p>This application is requesting access to your cue-store memory database. You can revoke access later by signing out.</p><ul>{}</ul>{}<div class=\"foot\">Signed in as {}</div>{CONSENT_HTML_TAIL}",
        html_escape(&client_name),
        perms_html,
        hidden,
        html_escape(&email),
    );
    let mut resp = axum::response::Html(html).into_response();
    if let Ok(v) = HeaderValue::from_str(&csrf_cookie(&state, &csrf)) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    Ok(resp)
}

pub async fn authorize_post(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let issuer = state.config.public_origin.clone();
    let client_id = form.get("client_id").map(|s| s.as_str()).unwrap_or("");
    let redirect_uri = form.get("redirect_uri").map(|s| s.as_str()).unwrap_or("");
    let state_param = form
        .get("state")
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty());
    let req = match parse_authorize(
        &state,
        client_id,
        redirect_uri,
        form.get("response_type").map(|s| s.as_str()),
        state_param,
        form.get("scope").map(|s| s.as_str()),
        form.get("code_challenge").map(|s| s.as_str()),
        form.get("code_challenge_method").map(|s| s.as_str()),
    )
    .await
    {
        Ok(r) => r,
        Err(AuthorizeParseError::Direct(resp)) => return Ok(resp),
        Err(AuthorizeParseError::Redirect {
            redirect_uri,
            state,
            error,
            desc,
        }) => {
            return Ok(error_redirect(
                &redirect_uri,
                state.as_deref(),
                error,
                &desc,
                &issuer,
            ))
        }
    };
    let Some((user_id, oidc_sub, email, tenant_id, perms, _sid)) =
        web_cookie_session(&state, &headers).await
    else {
        return Ok(ApiError::Unauthenticated("login required".into()).into_response());
    };
    let cookies = parse_cookies(&headers);
    let cookie_csrf = cookies
        .get("cue_store_oauth_csrf")
        .map(|s| s.as_str())
        .unwrap_or("");
    let form_csrf = form.get("csrf").map(|s| s.as_str()).unwrap_or("");
    if cookie_csrf.is_empty() || form_csrf.is_empty() || !constant_time_eq(cookie_csrf, form_csrf) {
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "invalid csrf token",
        ));
    }
    let decision = form.get("decision").map(|s| s.as_str()).unwrap_or("");
    if decision != "approve" {
        return Ok(error_redirect(
            &req.redirect_uri,
            req.state.as_deref(),
            "access_denied",
            "user denied the request",
            &issuer,
        ));
    }
    let effective = effective_permissions(&req.tokens, &perms);
    if effective.iter().any(|p| !perms.contains(p)) {
        return Ok(error_redirect(
            &req.redirect_uri,
            req.state.as_deref(),
            "invalid_scope",
            "user is not permitted the requested scope",
            &issuer,
        ));
    }
    let standard: Vec<String> = req
        .tokens
        .iter()
        .filter(|t| STANDARD_SCOPES.contains(&t.as_str()))
        .cloned()
        .collect();
    let mut consent_scope: Vec<String> = standard;
    for p in &effective {
        if !consent_scope.contains(p) {
            consent_scope.push(p.clone());
        }
    }
    let consent_scope_str = consent_scope.join(" ");
    sqlx::query(
        r#"INSERT INTO oauth_consents (id, user_id, client_id, scope, granted_at, updated_at)
           VALUES ($1,$2,$3,$4,now(),now())
           ON CONFLICT (user_id, client_id) DO UPDATE SET scope=excluded.scope, updated_at=now()"#,
    )
    .bind(new_id())
    .bind(user_id)
    .bind(&req.client.client_id)
    .bind(&consent_scope_str)
    .execute(&state.pool)
    .await?;
    let code = issue_code(&state, &req, user_id, &oidc_sub, &email, &effective).await?;
    let mut pairs: Vec<(&str, &str)> = vec![("code", code.as_str())];
    if let Some(st) = req.state.as_deref() {
        pairs.push(("state", st));
    }
    pairs.push(("iss", issuer.as_str()));
    let loc = append_query(&req.redirect_uri, &pairs);
    audit(
        &state.pool,
        &tenant_id,
        &email,
        "oauth.consent.granted",
        Some(&req.client.client_id),
        json!({"scopes": effective}),
    )
    .await;
    let mut resp = redirect_to(&loc, Vec::new());
    {
        let v = HeaderValue::from_static(
            "cue_store_oauth_csrf=; Path=/oauth; Max-Age=0; HttpOnly; SameSite=Lax",
        );
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
    Ok(resp)
}

// ---------------- Token endpoint ----------------

fn decode_basic(headers: &HeaderMap) -> Option<Result<(String, String), ()>> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let lower = raw.to_ascii_lowercase();
    if !lower.starts_with("basic ") {
        return None;
    }
    let b64 = raw[6..].trim();
    let bytes = match STANDARD.decode(b64) {
        Ok(b) => b,
        Err(_) => return Some(Err(())),
    };
    let s = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(_) => return Some(Err(())),
    };
    match s.split_once(':') {
        Some((id, secret)) => Some(Ok((id.to_string(), secret.to_string()))),
        None => Some(Err(())),
    }
}

async fn authenticate_client(
    state: &AppState,
    headers: &HeaderMap,
    form: &HashMap<String, String>,
) -> Result<ClientRow, Response> {
    let basic = decode_basic(headers);
    let basic_present = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim_start().to_ascii_lowercase().starts_with("basic "))
        .unwrap_or(false);
    if basic_present && matches!(basic, None | Some(Err(()))) {
        return Err(oauth_error_basic(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "malformed client authentication",
        ));
    }
    let (client_id, supplied_secret, used_basic) = if let Some(Ok((id, secret))) = basic {
        let form_id = form.get("client_id").map(|s| s.as_str());
        if let Some(fid) = form_id {
            if !fid.is_empty() && fid != id {
                return Err(oauth_error_basic(
                    StatusCode::UNAUTHORIZED,
                    "invalid_client",
                    "client_id mismatch",
                ));
            }
        }
        (id, Some(secret), true)
    } else {
        let id = form
            .get("client_id")
            .cloned()
            .filter(|s| !s.trim().is_empty());
        let Some(id) = id else {
            return Err(oauth_error(
                StatusCode::UNAUTHORIZED,
                "invalid_client",
                "client authentication required",
            ));
        };
        let secret = form.get("client_secret").cloned().filter(|s| !s.is_empty());
        (id, secret, false)
    };
    let client = match load_client(state, &client_id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return Err(oauth_error_basic(
                StatusCode::UNAUTHORIZED,
                "invalid_client",
                "unknown client",
            ))
        }
        Err(e) => return Err(e.into_response()),
    };
    let method = client.token_endpoint_auth_method.as_str();
    let ok = match method {
        "none" => !used_basic && supplied_secret.is_none(),
        "client_secret_basic" => {
            used_basic
                && supplied_secret
                    .as_deref()
                    .map(|s| {
                        !client.client_secret_hash.is_empty()
                            && constant_time_eq(&sha256_hex(s), &client.client_secret_hash)
                    })
                    .unwrap_or(false)
        }
        "client_secret_post" => {
            !used_basic
                && supplied_secret
                    .as_deref()
                    .map(|s| {
                        !client.client_secret_hash.is_empty()
                            && constant_time_eq(&sha256_hex(s), &client.client_secret_hash)
                    })
                    .unwrap_or(false)
        }
        _ => false,
    };
    if !ok {
        if used_basic || method == "client_secret_basic" {
            return Err(oauth_error_basic(
                StatusCode::UNAUTHORIZED,
                "invalid_client",
                "client authentication failed",
            ));
        }
        return Err(oauth_error(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
            "client authentication failed",
        ));
    }
    Ok(client)
}

#[allow(clippy::too_many_arguments)]
fn sign_bridge_access(
    state: &AppState,
    user_id: Uuid,
    oidc_sub: &str,
    email: &str,
    tenant_id: &str,
    family_id: Uuid,
    client_id: &str,
    scopes: &[String],
) -> Result<String, ApiError> {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let exp = now + state.config.oauth_access_token_minutes * 60;
    let claims = json!({
        "iss": state.config.mcp_issuer(),
        "aud": state.config.mcp_audience(),
        "typ": "access",
        "sub": oidc_sub,
        "uid": user_id.to_string(),
        "email": email,
        "tenant": tenant_id,
        "sid": family_id.to_string(),
        "client_id": client_id,
        "scopes": scopes,
        "jti": new_id().to_string(),
        "iat": now,
        "exp": exp,
    });
    state
        .jwt
        .sign(&claims)
        .map_err(|e| ApiError::Internal(format!("sign bridge token: {e}")))
}

fn token_success(
    state: &AppState,
    access_token: String,
    refresh_token: String,
    scopes: &[String],
) -> Response {
    no_store_json(
        StatusCode::OK,
        json!({
            "access_token": access_token,
            "token_type": "Bearer",
            "expires_in": state.config.oauth_access_token_minutes * 60,
            "refresh_token": refresh_token,
            "scope": scopes.join(" "),
        }),
    )
}

pub async fn token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let grant_type = form.get("grant_type").map(|s| s.as_str()).unwrap_or("");
    let client = match authenticate_client(&state, &headers, &form).await {
        Ok(c) => c,
        Err(resp) => return Ok(resp),
    };
    if !client.grant_types.contains(&grant_type.to_string()) {
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "unauthorized_client",
            "grant_type is not allowed for this client",
        ));
    }
    match grant_type {
        "authorization_code" => token_authorization_code(state, form, client).await,
        "refresh_token" => token_refresh(state, form, client).await,
        _ => Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "unsupported grant_type",
        )),
    }
}

async fn token_authorization_code(
    state: Arc<AppState>,
    form: HashMap<String, String>,
    client: ClientRow,
) -> Result<Response, ApiError> {
    let code = match form.get("code").filter(|s| !s.is_empty()) {
        Some(c) => c.clone(),
        None => {
            return Ok(oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "code is required",
            ))
        }
    };
    let redirect_uri = match form.get("redirect_uri").filter(|s| !s.is_empty()) {
        Some(r) => r.clone(),
        None => {
            return Ok(oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "redirect_uri is required",
            ))
        }
    };
    let verifier = match form.get("code_verifier").filter(|s| !s.is_empty()) {
        Some(v) => v.clone(),
        None => {
            return Ok(oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "code_verifier is required",
            ))
        }
    };
    #[derive(sqlx::FromRow)]
    struct CodeRow {
        client_id: String,
        redirect_uri: String,
        code_challenge: Option<String>,
        code_challenge_method: Option<String>,
        scopes: Vec<String>,
        expires_at: OffsetDateTime,
        consumed: bool,
    }
    let code_hash = sha256_hex(&code);
    let row: Option<CodeRow> = sqlx::query_as(
        r#"SELECT client_id, redirect_uri, scope, code_challenge, code_challenge_method,
                  user_id, oidc_sub, scopes, email, expires_at, consumed
           FROM oauth_codes WHERE code=$1"#,
    )
    .bind(&code_hash)
    .fetch_optional(&state.pool)
    .await?;
    let Some(row) = row else {
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "authorization code is invalid",
        ));
    };
    let now = OffsetDateTime::now_utc();
    if row.consumed
        || row.expires_at <= now
        || row.client_id != client.client_id
        || row.redirect_uri != redirect_uri
        || row.code_challenge_method.as_deref() != Some("S256")
        || row.code_challenge.as_deref().unwrap_or("").is_empty()
        || !constant_time_eq(
            row.code_challenge.as_deref().unwrap_or(""),
            &pkce_challenge(&verifier),
        )
    {
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "authorization code is invalid or expired",
        ));
    }
    // Single-use: atomically consume before issuing tokens.
    let consumed: Option<Uuid> = sqlx::query_scalar(
        "UPDATE oauth_codes SET consumed=true WHERE code=$1 AND consumed=false AND expires_at > now() RETURNING user_id",
    )
    .bind(&code_hash)
    .fetch_optional(&state.pool)
    .await?;
    let Some(user_id) = consumed else {
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "authorization code was already used",
        ));
    };
    let user: Option<(String, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT oidc_sub, email, tenant_id, oidc_sub, display_name FROM users WHERE id=$1",
    )
    .bind(user_id)
    .fetch_optional(&state.pool)
    .await?;
    let Some((oidc_sub, email, tenant_id, _sub2, _display)) = user else {
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "user no longer exists",
        ));
    };
    let scopes: Vec<String> = if row.scopes.is_empty() {
        all_permissions().into_iter().collect()
    } else {
        row.scopes.clone()
    };
    let family_id = new_id();
    let refresh_raw = random_token();
    let refresh_expires =
        OffsetDateTime::now_utc() + time::Duration::days(state.config.oauth_refresh_idle_days);
    sqlx::query(
        r#"INSERT INTO refresh_tokens
           (id, family_id, family_created_at, kind, tenant_id, user_id, client_id, scopes,
            token_hash, expires_at)
           VALUES ($1,$2,now(),'mcp',$3,$4,$5,$6,$7,$8)"#,
    )
    .bind(new_id())
    .bind(family_id)
    .bind(&tenant_id)
    .bind(user_id.to_string())
    .bind(&client.client_id)
    .bind(&scopes)
    .bind(token_hash(&refresh_raw))
    .bind(refresh_expires)
    .execute(&state.pool)
    .await?;
    let access = sign_bridge_access(
        &state,
        user_id,
        &oidc_sub,
        &email,
        &tenant_id,
        family_id,
        &client.client_id,
        &scopes,
    )?;
    audit(
        &state.pool,
        &tenant_id,
        &email,
        "oauth.token.issued",
        Some(&client.client_id),
        json!({"grant_type": "authorization_code", "scopes": scopes}),
    )
    .await;
    Ok(token_success(&state, access, refresh_raw, &scopes))
}

async fn token_refresh(
    state: Arc<AppState>,
    form: HashMap<String, String>,
    client: ClientRow,
) -> Result<Response, ApiError> {
    let raw = match form.get("refresh_token").filter(|s| !s.is_empty()) {
        Some(t) => t.clone(),
        None => {
            return Ok(oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "refresh_token is required",
            ))
        }
    };
    #[derive(sqlx::FromRow)]
    struct Row {
        id: Uuid,
        family_id: Uuid,
        family_created_at: OffsetDateTime,
        tenant_id: String,
        user_id: String,
        client_id: String,
        scopes: Vec<String>,
        expires_at: OffsetDateTime,
        rotated_at: Option<OffsetDateTime>,
        revoked_at: Option<OffsetDateTime>,
    }
    let hash = token_hash(&raw);
    let mut tx = state.pool.begin().await?;
    let row: Option<Row> = sqlx::query_as(
        r#"SELECT id, family_id, family_created_at, kind, tenant_id, user_id, client_id,
                  scopes, expires_at, rotated_at, revoked_at
           FROM refresh_tokens WHERE token_hash=$1 AND kind='mcp' FOR UPDATE"#,
    )
    .bind(&hash)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "refresh token is invalid",
        ));
    };
    if row.client_id != client.client_id {
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "refresh token was issued to a different client",
        ));
    }
    let now = OffsetDateTime::now_utc();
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
        .bind(json!({"family_id": row.family_id, "token_id": row.id, "via": "oauth"}))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        state
            .metrics
            .inc("auth_failures_total", &[("reason", "refresh_reuse")]);
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "refresh token reuse detected",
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
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "refresh token expired",
        ));
    }
    if state.config.oauth_refresh_absolute_days > 0
        && now
            > row.family_created_at + time::Duration::days(state.config.oauth_refresh_absolute_days)
    {
        sqlx::query(
            "UPDATE refresh_tokens SET revoked_at=now(), revoked_reason='absolute_cap' WHERE family_id=$1 AND revoked_at IS NULL",
        )
        .bind(row.family_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "refresh token expired",
        ));
    }
    let uid = match Uuid::parse_str(&row.user_id) {
        Ok(u) => u,
        Err(_) => {
            return Ok(oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "invalid token subject",
            ))
        }
    };
    let user: Option<(String, String, String)> =
        sqlx::query_as("SELECT oidc_sub, email, tenant_id FROM users WHERE id=$1")
            .bind(uid)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((oidc_sub, email, tenant_id)) = user else {
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "user no longer exists",
        ));
    };
    if tenant_id != row.tenant_id {
        return Ok(oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "token tenant mismatch",
        ));
    }
    sqlx::query(
        "UPDATE refresh_tokens SET rotated_at=now(), revoked_at=now(), revoked_reason='rotated', last_used_at=now() WHERE id=$1",
    )
    .bind(row.id)
    .execute(&mut *tx)
    .await?;
    let new_raw = random_token();
    let new_hash = token_hash(&new_raw);
    let new_expires = now + time::Duration::days(state.config.oauth_refresh_idle_days);
    sqlx::query(
        r#"INSERT INTO refresh_tokens
           (id, family_id, family_created_at, kind, tenant_id, user_id, client_id, scopes,
            token_hash, parent_id, expires_at)
           VALUES ($1,$2,$3,'mcp',$4,$5,$6,$7,$8,$9,$10)"#,
    )
    .bind(new_id())
    .bind(row.family_id)
    .bind(row.family_created_at)
    .bind(&row.tenant_id)
    .bind(&row.user_id)
    .bind(&client.client_id)
    .bind(&row.scopes)
    .bind(&new_hash)
    .bind(row.id)
    .bind(new_expires)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let access = sign_bridge_access(
        &state,
        uid,
        &oidc_sub,
        &email,
        &tenant_id,
        row.family_id,
        &client.client_id,
        &row.scopes,
    )?;
    Ok(token_success(&state, access, new_raw, &row.scopes))
}

// ---------------- Revocation (RFC 7009) ----------------

pub async fn revoke(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let _client = match authenticate_client(&state, &headers, &form).await {
        Ok(c) => c,
        Err(resp) => return Ok(resp),
    };
    if let Some(token) = form.get("token").filter(|s| !s.is_empty()) {
        let hash = token_hash(token);
        let fam: Option<Uuid> = sqlx::query_scalar(
            "UPDATE refresh_tokens SET revoked_at=now(), revoked_reason='revoked' WHERE token_hash=$1 AND revoked_at IS NULL RETURNING family_id",
        )
        .bind(&hash)
        .fetch_optional(&state.pool)
        .await?;
        if let Some(family_id) = fam {
            let _ = sqlx::query(
                "UPDATE refresh_tokens SET revoked_at=now(), revoked_reason='revoked' WHERE family_id=$1 AND revoked_at IS NULL",
            )
            .bind(family_id)
            .execute(&state.pool)
            .await;
        }
    }
    let mut resp = StatusCode::OK.into_response();
    {
        let v = HeaderValue::from_static("no-store");
        resp.headers_mut().insert(header::CACHE_CONTROL, v);
    }
    Ok(resp)
}

// ---------------- CLI: oauth-client add ----------------

pub async fn cli_oauth_client(args: &[String]) -> Result<(), String> {
    if args.first().map(|s| s.as_str()) != Some("add") {
        return Err("usage: cue-store oauth-client add --name NAME --redirect-uri URI [--redirect-uri URI] [--scope SCOPE] [--auth-method none|client_secret_basic|client_secret_post]".into());
    }
    let mut name: Option<String> = None;
    let mut redirect_uris: Vec<String> = Vec::new();
    let mut scope: Option<String> = None;
    let mut auth_method = "client_secret_basic".to_string();
    let mut i = 1;
    while i < args.len() {
        let key = args[i].as_str();
        let val = args
            .get(i + 1)
            .ok_or_else(|| format!("missing value for {key}"))?
            .clone();
        match key {
            "--name" => name = Some(val),
            "--redirect-uri" => redirect_uris.push(val),
            "--scope" => scope = Some(val),
            "--auth-method" => auth_method = val,
            other => return Err(format!("unknown option: {other}")),
        }
        i += 2;
    }
    if !["none", "client_secret_basic", "client_secret_post"].contains(&auth_method.as_str()) {
        return Err("unsupported --auth-method".into());
    }
    let name = name
        .filter(|s| !s.trim().is_empty())
        .ok_or("--name is required")?;
    if redirect_uris.is_empty() {
        return Err("at least one --redirect-uri is required".into());
    }
    for uri in &redirect_uris {
        if uri.len() > 2048 || uri.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("invalid redirect URI".into());
        }
        let parsed = url::Url::parse(uri).map_err(|_| "invalid redirect URI".to_string())?;
        if parsed.fragment().is_some() {
            return Err("redirect URI must not contain a fragment".into());
        }
    }
    let scope_raw = scope.unwrap_or_else(|| DEFAULT_CLIENT_SCOPE.to_string());
    let tokens = parse_scope(&scope_raw);
    if validate_scope_tokens(&tokens).is_err() {
        return Err("invalid --scope".into());
    }
    let canonical_scope = tokens.join(" ");
    let db_url =
        std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL must be set".to_string())?;
    let pool = sqlx::PgPool::connect(&db_url)
        .await
        .map_err(|e| format!("connect postgres: {e}"))?;
    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .map_err(|e| format!("migrate: {e}"))?;
    let client_id = format!("cue_{}", random_str(24));
    let (secret, secret_hash) = if auth_method == "none" {
        (None, String::new())
    } else {
        let s = random_token();
        let h = sha256_hex(&s);
        (Some(s), h)
    };
    sqlx::query(
        r#"INSERT INTO oauth_clients
           (client_id, client_secret_hash, client_name, redirect_uris, grant_types, response_types, scope, token_endpoint_auth_method)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8)"#,
    )
    .bind(&client_id)
    .bind(&secret_hash)
    .bind(name.trim())
    .bind(&redirect_uris)
    .bind(vec!["authorization_code".to_string(), "refresh_token".to_string()])
    .bind(vec!["code".to_string()])
    .bind(&canonical_scope)
    .bind(&auth_method)
    .execute(&pool)
    .await
    .map_err(|e| format!("insert client: {e}"))?;
    println!("client_id={client_id}");
    if let Some(s) = secret {
        println!("client_secret={s}");
    }
    println!("redirect_uris={}", redirect_uris.join(","));
    println!("scope={canonical_scope}");
    println!("token_endpoint_auth_method={auth_method}");
    println!("Store the client_secret now; only its hash is stored.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::append_query;

    #[test]
    fn append_query_preserves_relative_return_to() {
        let loc = append_query(
            "/auth/login",
            &[("return_to", "/oauth/authorize?client_id=abc")],
        );
        assert_eq!(
            loc,
            "/auth/login?return_to=%2Foauth%2Fauthorize%3Fclient_id%3Dabc"
        );
    }

    #[test]
    fn append_query_handles_absolute_redirect() {
        let loc = append_query(
            "http://127.0.0.1:57035/callback?x=1",
            &[("code", "c"), ("state", "s")],
        );
        assert_eq!(loc, "http://127.0.0.1:57035/callback?x=1&code=c&state=s");
    }
}
