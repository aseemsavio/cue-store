use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::auth::{
    access_cookie, all_permissions, audit, auth_cookie_name, clear_auth_cookies, constant_time_eq,
    create_web_session, get_refresh_cookie, make_cookie, pkce_challenge, random_token,
    refresh_cookie, revoke_web_refresh, rotate_web_refresh, upsert_user, validate_oidc_token,
    AppState, WebAccessClaims,
};
use crate::error::ApiError;

fn redirect_response(location: &str, cookies: Vec<String>) -> Response {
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

fn attach_cookies(mut resp: Response, cookies: &[String]) -> Response {
    for c in cookies {
        if let Ok(v) = HeaderValue::from_str(c) {
            resp.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    resp
}

fn sanitize_return_to(raw: Option<&str>) -> String {
    match raw {
        Some(s) => {
            let t = s.trim();
            if t.starts_with('/') && !t.starts_with("//") && !t.contains('\r') && !t.contains('\n')
            {
                t.to_string()
            } else {
                "/".to_string()
            }
        }
        None => "/".to_string(),
    }
}

fn auth_cookie(config: &crate::config::Config, payload: &Value) -> String {
    let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap_or_default());
    make_cookie(config, &auth_cookie_name(config), &encoded, "/auth", 600)
}

fn decode_auth_cookie(headers: &HeaderMap, config: &crate::config::Config) -> Option<Value> {
    let cookies = crate::auth::parse_cookies(headers);
    let pref = auth_cookie_name(config);
    let raw = cookies
        .get(&pref)
        .or_else(|| cookies.get("cue_store_auth"))
        .filter(|s| !s.is_empty())?;
    let bytes = URL_SAFE_NO_PAD.decode(raw).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// GET /auth/login: generate state/nonce/PKCE verifier, store in a short-lived
/// Path=/auth cookie, and redirect to the OIDC authorization endpoint.
pub async fn login(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let cfg = &state.config;
    if cfg.disable_auth {
        return Ok(redirect_response("/", vec![]));
    }
    if !cfg.oidc_enabled() {
        return Err(ApiError::Unauthenticated(
            "OIDC is not configured; set OIDC_ISSUER and OIDC_CLIENT_ID or DISABLE_AUTH=true for local dev"
                .into(),
        ));
    }
    let issuer = cfg
        .server_issuer()
        .ok_or_else(|| ApiError::Internal("OIDC issuer missing".into()))?;
    let issuer_norm = issuer.trim_end_matches('/').to_string();
    let authz = state
        .discovery(false)
        .await
        .and_then(|d| {
            d.get("authorization_endpoint")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| format!("{issuer_norm}/oauth/v2/authorize"));

    let st = random_token();
    let nonce = random_token();
    let verifier = random_token();
    let challenge = pkce_challenge(&verifier);
    let return_to = sanitize_return_to(params.get("return_to").map(|s| s.as_str()));
    let cookie_payload = json!({
        "state": st,
        "nonce": nonce,
        "verifier": verifier,
        "return_to": return_to,
    });
    let cookie = auth_cookie(cfg, &cookie_payload);
    let client_id = cfg.oidc_client_id.clone().unwrap_or_default();
    let redirect_uri = cfg.effective_redirect_uri();

    let mut url = url::Url::parse(&authz)
        .map_err(|e| ApiError::Internal(format!("bad authorization endpoint: {e}")))?;
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("response_type", "code");
        qp.append_pair("client_id", &client_id);
        qp.append_pair("redirect_uri", &redirect_uri);
        qp.append_pair("scope", &cfg.oidc_scopes);
        qp.append_pair("state", &st);
        qp.append_pair("nonce", &nonce);
        qp.append_pair("code_challenge", &challenge);
        qp.append_pair("code_challenge_method", "S256");
    }
    Ok(redirect_response(url.as_str(), vec![cookie]))
}

/// GET /auth/callback: verify state, exchange the code at the IdP token
/// endpoint, validate the ID token (nonce included), create a sliding web
/// session, and set access/refresh cookies.
pub async fn callback(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let cfg = &state.config;
    let cookie = decode_auth_cookie(&headers, cfg).ok_or_else(|| {
        ApiError::Unauthenticated("login state cookie is missing or expired".into())
    })?;
    let expected_state = cookie.get("state").and_then(|v| v.as_str()).unwrap_or("");
    let nonce = cookie
        .get("nonce")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let verifier = cookie
        .get("verifier")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let return_to = sanitize_return_to(cookie.get("return_to").and_then(|v| v.as_str()));
    let clear_cookie = crate::auth::clear_cookie(cfg, &auth_cookie_name(cfg), "/auth");

    if let Some(err) = params.get("error") {
        let desc: String = err
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(64)
            .collect();
        let loc = format!("/?auth_error={desc}");
        return Ok(redirect_response(&loc, vec![clear_cookie]));
    }
    let got_state = params.get("state").map(|s| s.as_str()).unwrap_or("");
    if expected_state.is_empty() || !constant_time_eq(expected_state, got_state) {
        return Err(ApiError::validation("invalid OAuth state"));
    }
    let code = params
        .get("code")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::validation("authorization code missing"))?;

    let disc = state
        .discovery(false)
        .await
        .ok_or_else(|| ApiError::Unauthenticated("OIDC discovery unavailable".into()))?;
    let token_endpoint = disc
        .get("token_endpoint")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            format!(
                "{}/oauth/v2/token",
                cfg.server_issuer()
                    .unwrap_or_default()
                    .trim_end_matches('/')
            )
        });
    let token_url = cfg.rewrite_to_server(&token_endpoint);
    let client_id = cfg.oidc_client_id.clone().unwrap_or_default();
    let mut form: Vec<(&str, String)> = vec![
        ("grant_type", "authorization_code".to_string()),
        ("code", code.to_string()),
        ("redirect_uri", cfg.effective_redirect_uri()),
        ("client_id", client_id.clone()),
        ("code_verifier", verifier),
    ];
    if let Some(secret) = &cfg.oidc_client_secret {
        form.push(("client_secret", secret.clone()));
    }
    let mut req = state
        .http
        .post(&token_url)
        .timeout(Duration::from_secs(5))
        .form(&form);
    if let Some(h) = cfg.host_override() {
        req = req.header("host", h);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| ApiError::Unauthenticated(format!("token endpoint unavailable: {e}")))?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    if !status.is_success() {
        let err = body
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("token_exchange_failed");
        let desc = body
            .get("error_description")
            .and_then(|v| v.as_str())
            .unwrap_or("token exchange failed");
        tracing::warn!(
            status = status.as_u16(),
            error = err,
            "OIDC token exchange failed"
        );
        return Err(ApiError::Unauthenticated(format!(
            "token exchange failed: {err}: {desc}"
        )));
    }
    let access_token = body
        .get("access_token")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let id_token = body
        .get("id_token")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let token_to_validate = id_token
        .clone()
        .or_else(|| access_token.clone())
        .ok_or_else(|| ApiError::Unauthenticated("token response missing tokens".into()))?;

    let identity = validate_oidc_token(
        &state,
        &token_to_validate,
        access_token.as_deref(),
        Some(&nonce),
    )
    .await?;
    let user_id = upsert_user(
        &state.pool,
        &identity.tenant_id,
        &identity.sub,
        &identity.email,
        identity.display_name.as_deref(),
        identity.is_admin,
    )
    .await?;
    // Re-read effective admin flag after upsert (existing admins stay admin).
    let db_admin: bool = sqlx::query_scalar("SELECT is_admin FROM users WHERE id=$1")
        .bind(user_id)
        .fetch_optional(&state.pool)
        .await?
        .unwrap_or(identity.is_admin);
    let permissions = if db_admin {
        all_permissions()
    } else {
        identity.permissions.clone()
    };
    let session = create_web_session(
        &state,
        user_id,
        &identity.sub,
        &identity.email,
        &identity.tenant_id,
        &permissions,
    )
    .await?;
    audit(
        &state.pool,
        &identity.tenant_id,
        &identity.email,
        "session.login",
        Some(&user_id.to_string()),
        json!({"via": "oidc", "family_id": session.family_id}),
    )
    .await;
    let cookies = vec![
        access_cookie(cfg, &session.access_token),
        refresh_cookie(cfg, &session.refresh_token),
        clear_cookie,
    ];
    Ok(redirect_response(&return_to, cookies))
}

/// POST /auth/refresh: rotate the refresh token with reuse detection and
/// issue a fresh access cookie. Clears cookies on failure.
pub async fn refresh(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let cfg = &state.config;
    let raw = match get_refresh_cookie(&headers, cfg) {
        Some(r) => r,
        None => {
            return ApiError::Unauthenticated("refresh token missing".into()).into_response();
        }
    };
    match rotate_web_refresh(&state, &raw).await {
        Ok(rot) => {
            audit(
                &state.pool,
                &rot.tenant_id,
                &rot.email,
                "session.refresh",
                Some(&rot.user_id.to_string()),
                json!({"family_id": rot.family_id}),
            )
            .await;
            let cookies = vec![
                access_cookie(cfg, &rot.access_token),
                refresh_cookie(cfg, &rot.refresh_token),
            ];
            let mut resp = Json(json!({
                "ok": true,
                "user_id": rot.user_id,
                "email": rot.email,
                "tenant_id": rot.tenant_id,
                "permissions": rot.permissions,
            }))
            .into_response();
            resp = attach_cookies(resp, &cookies);
            {
                let v = HeaderValue::from_static("no-store");
                resp.headers_mut().insert(header::CACHE_CONTROL, v);
            }
            resp
        }
        Err(e) => {
            let mut resp = (e.status(), Json(e.body())).into_response();
            resp = attach_cookies(resp, &clear_auth_cookies(cfg));
            {
                let v = HeaderValue::from_static("no-store");
                resp.headers_mut().insert(header::CACHE_CONTROL, v);
            }
            resp
        }
    }
}

/// POST /auth/logout: revoke the refresh family and clear all auth cookies.
pub async fn logout(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let cfg = &state.config;
    if let Some(raw) = get_refresh_cookie(&headers, cfg) {
        revoke_web_refresh(&state, &raw, "logout").await;
    } else if let Some(access) = crate::auth::get_access_cookie(&headers, cfg) {
        // Best-effort: derive family id from the access cookie and revoke it.
        if let Some(WebAccessClaims { sid, .. }) = crate::auth::verify_web_access(&state, &access) {
            let _ = sqlx::query(
                "UPDATE refresh_tokens SET revoked_at=now(), revoked_reason='logout' WHERE family_id=$1 AND revoked_at IS NULL",
            )
            .bind(sid)
            .execute(&state.pool)
            .await;
        }
    }
    let mut resp = StatusCode::NO_CONTENT.into_response();
    resp = attach_cookies(resp, &clear_auth_cookies(cfg));
    resp
}

/// GET /auth/config: small public bootstrap payload for the SPA.
pub async fn auth_config(State(state): State<Arc<AppState>>) -> Json<Value> {
    let cfg = &state.config;
    Json(json!({
        "oidc_enabled": cfg.oidc_enabled(),
        "disable_auth": cfg.disable_auth,
        "impersonation_enabled": cfg.impersonation_enabled,
        "version": crate::metrics::version(),
        "login_url": "/auth/login",
    }))
}
