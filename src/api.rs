use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::auth::{self, AppState, AuthUser, ReadyReport};
use crate::cursor;
use crate::documents::{self, DetailOptions};
use crate::error::ApiError;
use crate::graph;
use crate::idempotency::{self, IdempotencyMeta};
use crate::imports;
use crate::memories::{self, ListMemoryParams};
use crate::models::{
    get_includes, parse_json, parse_time_field, AddVersionRequest, AddVersionsBatchRequest,
    BatchDeleteRelationsRequest, CreateApiKeyRequest, CreateDocumentRequest,
    CreateDocumentsBatchRequest, CreateImportRequest, CreateMemoriesBatchRequest,
    CreateMemoryRequest, CreateRelationRequest, CreateRelationsBatchRequest, CreateSpaceRequest,
    DeleteDocumentsBatchRequest, DeleteMemoriesBatchRequest, QueryRequest, TraverseRequest,
    UpdateSpaceRequest, DOCUMENT_GET_INCLUDES, MEMORY_GET_INCLUDES, MEMORY_KINDS,
};
use crate::query;
use crate::relations::{self, ListRelationsParams};
use crate::spaces;
use crate::vectors;

async fn require_user(
    state: &AppState,
    headers: &HeaderMap,
    is_mcp: bool,
) -> Result<AuthUser, ApiError> {
    auth::authenticate(state, headers, is_mcp).await
}

fn parse_query_params(uri: &Uri, allowed: &[&str]) -> Result<HashMap<String, String>, ApiError> {
    let mut out = HashMap::new();
    if let Some(q) = uri.query() {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            let key = k.to_string();
            if !allowed.contains(&key.as_str()) {
                return Err(ApiError::validation(format!(
                    "unknown query parameter: {key}"
                )));
            }
            out.insert(key, v.to_string());
        }
    }
    Ok(out)
}

fn parse_uuid_param(raw: &str, what: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw.trim()).map_err(|_| ApiError::validation(format!("{what} must be a UUID")))
}

fn optional_space_param(params: &HashMap<String, String>) -> Result<Option<Uuid>, ApiError> {
    match params
        .get("space_id")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Ok(Some(parse_uuid_param(raw, "space_id")?)),
        None => Ok(None),
    }
}

fn csv_param(v: Option<&String>) -> Option<Vec<String>> {
    v.map(|s| {
        s.split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
    })
    .filter(|v| !v.is_empty())
}

// ---------------- Idempotency ----------------

fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    match headers.get("idempotency-key") {
        None => Ok(None),
        Some(v) => {
            let s = v
                .to_str()
                .map_err(|_| ApiError::validation("Idempotency-Key header is invalid"))?
                .trim();
            if s.is_empty() {
                return Ok(None);
            }
            if s.len() > 255 || s.chars().any(|c| c.is_control()) {
                return Err(ApiError::validation(
                    "Idempotency-Key is too long or invalid",
                ));
            }
            Ok(Some(s.to_string()))
        }
    }
}

fn replay_response(status: StatusCode, body: Value) -> Response {
    let mut resp = (status, Json(body)).into_response();
    {
        let v = HeaderValue::from_static("true");
        resp.headers_mut().insert("idempotency-replayed", v);
    }
    resp
}

// ---------------- Public probes / metadata ----------------

pub async fn healthz(State(state): State<Arc<AppState>>) -> Response {
    state.metrics.observe_probe("/healthz");
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "ok",
    )
        .into_response()
}

fn check_json(ok: bool, started: std::time::Instant, skipped: bool, error: Option<&str>) -> Value {
    let mut o = serde_json::Map::new();
    o.insert("ok".into(), json!(ok));
    o.insert(
        "latency_ms".into(),
        json!(started.elapsed().as_secs_f64() * 1000.0),
    );
    if skipped {
        o.insert("skipped".into(), json!(true));
    }
    if let Some(e) = error {
        if !ok && !skipped {
            o.insert("error".into(), json!(e));
        }
    }
    Value::Object(o)
}

async fn probe_postgres(state: &AppState) -> Value {
    let started = std::time::Instant::now();
    let fut = sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&state.pool);
    let ok = matches!(
        tokio::time::timeout(Duration::from_secs(1), fut).await,
        Ok(Ok(1))
    );
    check_json(
        ok,
        started,
        false,
        if ok { None } else { Some("unavailable") },
    )
}

async fn probe_qdrant(state: &AppState) -> Value {
    let started = std::time::Instant::now();
    let url = format!("{}/readyz", state.config.qdrant_url);
    let mut req = state.http.get(&url).timeout(Duration::from_secs(1));
    if let Some(k) = &state.config.qdrant_api_key {
        req = req.header("api-key", k);
    }
    let ok = match req.send().await {
        Ok(r) => r.status().is_success(),
        Err(_) => false,
    };
    check_json(
        ok,
        started,
        false,
        if ok { None } else { Some("unavailable") },
    )
}

async fn probe_dgraph(state: &AppState) -> Value {
    let started = std::time::Instant::now();
    let url = format!("{}/health", state.config.dgraph_url);
    let mut req = state.http.get(&url).timeout(Duration::from_secs(1));
    if let Some(t) = &state.config.dgraph_auth_token {
        req = req.header("X-Dgraph-AuthToken", t);
    }
    let ok = match req.send().await {
        Ok(r) => r.status().is_success(),
        Err(_) => false,
    };
    check_json(
        ok,
        started,
        false,
        if ok { None } else { Some("unavailable") },
    )
}

async fn probe_embedder(state: &AppState) -> Value {
    let started = std::time::Instant::now();
    if !state.config.readyz_require_embedder {
        return check_json(true, started, true, None);
    }
    let url = format!("{}/health", state.config.embedding_base_url);
    let ok = match state
        .http
        .get(&url)
        .timeout(Duration::from_secs(1))
        .send()
        .await
    {
        Ok(r) => r.status().is_success(),
        Err(_) => false,
    };
    check_json(
        ok,
        started,
        false,
        if ok { None } else { Some("unavailable") },
    )
}

pub async fn readyz(State(state): State<Arc<AppState>>) -> Response {
    state.metrics.observe_probe("/readyz");
    if state.is_draining() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ready": false, "draining": true, "checks": {}})),
        )
            .into_response();
    }
    {
        let cache = state.ready_cache.read().await;
        if let Some((at, report)) = &*cache {
            if at.elapsed() < Duration::from_secs(2) {
                let status = if report.ready {
                    StatusCode::OK
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                };
                return (
                    status,
                    Json(json!({"ready": report.ready, "checks": report.checks})),
                )
                    .into_response();
            }
        }
    }
    let (pg, qd, dg, emb) = tokio::join!(
        probe_postgres(&state),
        probe_qdrant(&state),
        probe_dgraph(&state),
        probe_embedder(&state)
    );
    let pg_ok = pg["ok"].as_bool().unwrap_or(false);
    let qd_ok = qd["ok"].as_bool().unwrap_or(false);
    let dg_ok = dg["ok"].as_bool().unwrap_or(false);
    let emb_ok = emb["ok"].as_bool().unwrap_or(false);
    let ready = pg_ok && qd_ok && dg_ok && emb_ok;
    let checks = json!({
        "postgres": pg,
        "qdrant": qd,
        "dgraph": dg,
        "embedder": emb,
    });
    let report = ReadyReport {
        ready,
        checks: checks.clone(),
    };
    {
        let mut cache = state.ready_cache.write().await;
        *cache = Some((std::time::Instant::now(), report));
    }
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(json!({"ready": ready, "checks": checks}))).into_response()
}

pub async fn version(State(state): State<Arc<AppState>>) -> Json<Value> {
    let mut v = serde_json::Map::new();
    v.insert("name".into(), json!("cue-store"));
    v.insert("version".into(), json!(crate::metrics::version()));
    if let Some(sha) = crate::metrics::GIT_SHA {
        v.insert("git_sha".into(), json!(sha));
    }
    v.insert(
        "repo".into(),
        json!("https://github.com/aseemsavio/cue-store"),
    );
    v.insert("public_origin".into(), json!(state.config.public_origin));
    Json(Value::Object(v))
}

pub async fn metrics(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(expected) = &state.config.metrics_token {
        let supplied = auth::get_bearer(&headers)
            .or_else(|| {
                headers
                    .get("x-metrics-token")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string())
            })
            .unwrap_or_default();
        if !auth::constant_time_eq(&supplied, expected) {
            return (
                StatusCode::UNAUTHORIZED,
                [(
                    header::WWW_AUTHENTICATE,
                    "Bearer realm=\"cue-store-metrics\"",
                )],
                "unauthorized",
            )
                .into_response();
        }
    }
    state.metrics.observe_probe("/metrics");
    let pool_size = state.pool.size();
    let idle = state.pool.num_idle();
    let body = state.metrics.render(idle, pool_size);
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response()
}

pub async fn jwks(State(state): State<Arc<AppState>>) -> Response {
    let mut resp = Json(state.jwt.jwks()).into_response();
    {
        let v = HeaderValue::from_static("public, max-age=300");
        resp.headers_mut().insert(header::CACHE_CONTROL, v);
    }
    resp
}

// ---------------- v1 API ----------------

pub fn whoami_json(actor: &AuthUser) -> Value {
    let impersonating = if actor.impersonating.is_some() {
        json!({
            "actor_id": actor.actor_id,
            "actor_email": actor.actor_email,
            "target_user_id": actor.user_id,
            "target_email": actor.email,
        })
    } else {
        Value::Null
    };
    json!({
        "user_id": actor.user_id,
        "actor_id": actor.actor_id,
        "oidc_sub": actor.oidc_sub,
        "email": actor.email,
        "display_name": actor.display_name,
        "tenant_id": actor.tenant_id,
        "is_admin": actor.is_admin,
        "can_impersonate": actor.can_impersonate,
        "permissions": actor.permissions.iter().cloned().collect::<Vec<_>>(),
        "via": actor.via,
        "impersonating": impersonating,
        "impersonating_email": actor.impersonating,
    })
}

pub async fn whoami(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    Ok(Json(whoami_json(&actor)))
}

#[derive(sqlx::FromRow)]
struct StatsRow {
    memories: i64,
    facts: i64,
    preferences: i64,
    events: i64,
    skills: i64,
    notes: i64,
    relations: i64,
    entities: i64,
    documents: i64,
    versions: i64,
    chunks: i64,
}

pub async fn stats_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    let params = parse_query_params(&uri, &["space_id"])?;
    let requested = optional_space_param(&params)?;
    let space_id = spaces::resolve_read_space(&state, &actor, requested).await?;
    let user_id = actor.user_id.to_string();
    let row: StatsRow = sqlx::query_as(
        r#"WITH active_memories AS (
             SELECT kind
             FROM memories
             WHERE tenant_id=$1 AND user_id=$2
               AND predicate IS NULL
               AND ($3::uuid IS NULL OR space_id=$3)
               AND valid_from <= now() AND (valid_to IS NULL OR valid_to > now())
           ),
           active_relations AS (
             SELECT subject_id, object_id
             FROM memories
             WHERE tenant_id=$1 AND user_id=$2
               AND predicate IS NOT NULL
               AND ($3::uuid IS NULL OR space_id=$3)
               AND valid_from <= now() AND (valid_to IS NULL OR valid_to > now())
           ),
           memory_counts AS (
             SELECT
               count(*) AS memories,
               count(*) FILTER (WHERE kind='fact') AS facts,
               count(*) FILTER (WHERE kind='preference') AS preferences,
               count(*) FILTER (WHERE kind='event') AS events,
               count(*) FILTER (WHERE kind='skill') AS skills,
               count(*) FILTER (WHERE kind='note') AS notes
             FROM active_memories
           ),
           scoped_entities AS (
             SELECT subject_id AS entity_id FROM active_relations WHERE subject_id IS NOT NULL
             UNION
             SELECT object_id AS entity_id FROM active_relations WHERE object_id IS NOT NULL
           )
           SELECT
             mc.memories, mc.facts, mc.preferences, mc.events, mc.skills, mc.notes,
             (SELECT count(*) FROM active_relations) AS relations,
             (SELECT count(DISTINCT entity_id) FROM scoped_entities) AS entities,
             (SELECT count(*) FROM documents WHERE tenant_id=$1 AND user_id=$2
                AND ($3::uuid IS NULL OR space_id=$3)) AS documents,
             (SELECT count(*) FROM document_versions dv JOIN documents d ON d.id=dv.doc_id
                WHERE dv.tenant_id=$1 AND dv.user_id=$2 AND d.tenant_id=$1 AND d.user_id=$2
                  AND ($3::uuid IS NULL OR d.space_id=$3)) AS versions,
             (SELECT count(*) FROM chunks c JOIN document_versions dv ON dv.id=c.doc_version_id
                JOIN documents d ON d.id=dv.doc_id
                WHERE dv.tenant_id=$1 AND dv.user_id=$2 AND d.tenant_id=$1 AND d.user_id=$2
                  AND ($3::uuid IS NULL OR d.space_id=$3)) AS chunks
           FROM memory_counts mc"#,
    )
    .bind(&actor.tenant_id)
    .bind(&user_id)
    .bind(space_id)
    .fetch_one(&state.pool)
    .await?;
    let fallback_vectors = row.memories.saturating_add(row.chunks);
    let vectors = vectors::count_for_scope(&state, &actor.tenant_id, &user_id, space_id)
        .await
        .unwrap_or(fallback_vectors);
    Ok(Json(json!({
        "memories": row.memories,
        "kinds": {
            "fact": row.facts,
            "preference": row.preferences,
            "event": row.events,
            "skill": row.skills,
            "note": row.notes,
        },
        "relations": row.relations,
        "entities": row.entities,
        "documents": row.documents,
        "versions": row.versions,
        "chunks": row.chunks,
        "vectors": vectors,
    })))
}

// ---------------- Spaces ----------------

pub async fn list_spaces_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    let _ = spaces::ensure_default_space(&state, &actor).await?;
    let out = spaces::list_spaces(&state, &actor).await?;
    Ok(Json(out))
}

pub async fn create_space_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    let req: CreateSpaceRequest = parse_json(&body)?;
    let out = spaces::create_space(&state, &actor, &req).await?;
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

pub async fn get_space_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    let id = parse_uuid_param(&id, "space id")?;
    let out = spaces::get_space(&state, &actor, id).await?;
    Ok(Json(out))
}

pub async fn update_space_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    let id = parse_uuid_param(&id, "space id")?;
    let req: UpdateSpaceRequest = parse_json(&body)?;
    let out = spaces::update_space(&state, &actor, id, &req).await?;
    Ok(Json(out))
}

pub async fn delete_space_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    let id = parse_uuid_param(&id, "space id")?;
    spaces::delete_space(&state, &actor, id).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub async fn admin_users(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require_admin()?;
    let params = parse_query_params(&uri, &["q"])?;
    let q = params
        .get("q")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if q.chars().count() > 200 {
        return Err(ApiError::validation("q is too long"));
    }
    let pat = format!(
        "%{}%",
        q.replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    );
    #[derive(sqlx::FromRow)]
    struct Row {
        id: Uuid,
        email: String,
        display_name: Option<String>,
        oidc_sub: String,
        tenant_id: String,
        is_admin: bool,
        created_at: OffsetDateTime,
    }
    let rows: Vec<Row> = sqlx::query_as(
        r#"SELECT id, email, display_name, oidc_sub, tenant_id, is_admin, created_at
           FROM users
           WHERE tenant_id=$1
             AND ($2 = '' OR email ILIKE $3 ESCAPE '\' OR coalesce(display_name,'') ILIKE $3 ESCAPE '\' OR oidc_sub ILIKE $3 ESCAPE '\')
           ORDER BY created_at DESC, id DESC
           LIMIT 100"#,
    )
    .bind(&actor.tenant_id)
    .bind(&q)
    .bind(&pat)
    .fetch_all(&state.pool)
    .await?;
    let users: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.id,
                "email": r.email,
                "display_name": r.display_name,
                "oidc_sub": r.oidc_sub,
                "tenant_id": r.tenant_id,
                "is_admin": r.is_admin,
                "created_at": crate::ids::rfc3339(r.created_at),
            })
        })
        .collect();
    Ok(Json(json!({"users": users})))
}

// ---------------- API keys (session-only management) ----------------

#[derive(sqlx::FromRow)]
struct ApiKeyRow {
    id: Uuid,
    name: String,
    prefix: String,
    permissions: Vec<String>,
    created_at: OffsetDateTime,
    last_used_at: Option<OffsetDateTime>,
    expires_at: Option<OffsetDateTime>,
    revoked_at: Option<OffsetDateTime>,
}

fn api_key_json(r: &ApiKeyRow) -> Value {
    json!({
        "id": r.id,
        "name": r.name,
        "prefix": r.prefix,
        "permissions": r.permissions,
        "created_at": crate::ids::rfc3339(r.created_at),
        "last_used_at": r.last_used_at.map(crate::ids::rfc3339),
        "expires_at": r.expires_at.map(crate::ids::rfc3339),
        "revoked_at": r.revoked_at.map(crate::ids::rfc3339),
    })
}

fn require_api_key_manager(actor: &AuthUser) -> Result<(), ApiError> {
    if actor.via != "cookie" && actor.via != "dev" {
        return Err(ApiError::Forbidden(
            "API key management requires a user session".into(),
        ));
    }
    if actor.impersonating.is_some() {
        return Err(ApiError::Forbidden(
            "cannot manage API keys while impersonating".into(),
        ));
    }
    Ok(())
}

pub async fn create_api_key(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    require_api_key_manager(&actor)?;
    let req: CreateApiKeyRequest = parse_json(&body)?;

    let name = req.name.trim().to_string();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(ApiError::validation(
            "name must be between 1 and 100 characters",
        ));
    }
    if name.chars().any(|c| c.is_control()) {
        return Err(ApiError::validation("name contains invalid characters"));
    }
    if req.permissions.is_empty() {
        return Err(ApiError::validation(
            "permissions must contain at least one permission",
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for p in &req.permissions {
        if !auth::is_known_permission(p) {
            return Err(ApiError::validation(format!("unknown permission: {p}")));
        }
        if !actor.can(p) {
            return Err(ApiError::Forbidden(format!(
                "cannot grant permission you do not hold: {p}"
            )));
        }
        if !seen.insert(p.as_str()) {
            return Err(ApiError::validation(format!("duplicate permission: {p}")));
        }
    }
    let expires_at = match req.expires_in_days {
        None => None,
        Some(days) if (1..=365).contains(&days) => {
            Some(OffsetDateTime::now_utc() + time::Duration::days(days))
        }
        Some(_) => {
            return Err(ApiError::validation(
                "expires_in_days must be between 1 and 365",
            ))
        }
    };
    let permissions: Vec<String> = auth::ALL_PERMISSIONS
        .iter()
        .filter(|p| seen.contains(*p))
        .map(|p| p.to_string())
        .collect();

    let key = auth::generate_api_key();
    let row: ApiKeyRow = sqlx::query_as(
        r#"INSERT INTO api_keys
             (id, tenant_id, user_id, name, prefix, key_hash, permissions, expires_at)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8)
           RETURNING id, name, prefix, permissions, created_at, last_used_at, expires_at, revoked_at"#,
    )
    .bind(key.id)
    .bind(&actor.tenant_id)
    .bind(actor.user_id)
    .bind(&name)
    .bind(&key.prefix)
    .bind(&key.key_hash)
    .bind(&permissions)
    .bind(expires_at)
    .fetch_one(&state.pool)
    .await?;

    auth::audit(
        &state.pool,
        &actor.tenant_id,
        &actor.user_id.to_string(),
        "api_key.create",
        Some(&row.id.to_string()),
        json!({"name": row.name, "permissions": row.permissions}),
    )
    .await;

    Ok((
        StatusCode::CREATED,
        Json(json!({"api_key": api_key_json(&row), "secret": key.raw})),
    )
        .into_response())
}

pub async fn list_api_keys(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    require_api_key_manager(&actor)?;
    let rows: Vec<ApiKeyRow> = sqlx::query_as(
        r#"SELECT id, name, prefix, permissions, created_at, last_used_at, expires_at, revoked_at
           FROM api_keys
           WHERE tenant_id=$1 AND user_id=$2
           ORDER BY created_at DESC, id DESC
           LIMIT 200"#,
    )
    .bind(&actor.tenant_id)
    .bind(actor.user_id)
    .fetch_all(&state.pool)
    .await?;
    let keys: Vec<Value> = rows.iter().map(api_key_json).collect();
    Ok(Json(json!({"api_keys": keys})))
}

pub async fn delete_api_key(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    require_api_key_manager(&actor)?;
    let key_id = parse_uuid_param(&id, "id")?;
    let row: Option<ApiKeyRow> = sqlx::query_as(
        r#"UPDATE api_keys
           SET revoked_at=now(), revoked_reason='revoked'
           WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND revoked_at IS NULL
           RETURNING id, name, prefix, permissions, created_at, last_used_at, expires_at, revoked_at"#,
    )
    .bind(key_id)
    .bind(&actor.tenant_id)
    .bind(actor.user_id)
    .fetch_optional(&state.pool)
    .await?;
    let row = row.ok_or_else(|| ApiError::not_found("API key not found"))?;
    auth::audit(
        &state.pool,
        &actor.tenant_id,
        &actor.user_id.to_string(),
        "api_key.revoke",
        Some(&row.id.to_string()),
        json!({}),
    )
    .await;
    Ok(Json(json!({"api_key": api_key_json(&row)})))
}

pub async fn create_memory(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_MEMORIES_WRITE)?;
    let req: CreateMemoryRequest = parse_json(&body)?;
    let idem = idempotency_key(&headers)?;
    if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        if let Some((status, body)) =
            idempotency::lookup(&state.pool, &actor.tenant_id, key, &hash).await?
        {
            return Ok(replay_response(status, body));
        }
    }
    let row = memories::create_memory(&state, &actor, &req).await?;
    let out = memories::memory_detail_json(
        &state,
        &row,
        &MEMORY_GET_INCLUDES
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
        OffsetDateTime::now_utc(),
    )
    .await;
    if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        idempotency::store_pool(
            &state.pool,
            &actor.tenant_id,
            key,
            &hash,
            StatusCode::CREATED,
            &out,
        )
        .await?;
    }
    let _ = uri;
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

pub async fn list_memories_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_MEMORIES_READ)?;
    let params = parse_query_params(
        &uri,
        &[
            "kind", "kinds", "source", "space_id", "as_of", "limit", "cursor", "include",
        ],
    )?;
    let kinds = match (
        csv_param(params.get("kind")),
        csv_param(params.get("kinds")),
    ) {
        (Some(mut a), Some(b)) => {
            for k in b {
                if !a.contains(&k) {
                    a.push(k);
                }
            }
            Some(a)
        }
        (a, b) => a.or(b),
    };
    if let Some(ks) = &kinds {
        for k in ks {
            if !MEMORY_KINDS.contains(&k.to_lowercase().as_str()) {
                return Err(ApiError::validation(format!("unknown memory kind: {k}")));
            }
        }
    }
    let source = params
        .get("source")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let as_of = parse_time_field(params.get("as_of").map(|s| s.as_str()), "as_of")?
        .unwrap_or_else(OffsetDateTime::now_utc);
    let limit = match params.get("limit") {
        None => 50usize,
        Some(s) => {
            let n = s
                .trim()
                .parse::<usize>()
                .map_err(|_| ApiError::validation("limit must be a positive integer"))?;
            if n == 0 || n > 100 {
                return Err(ApiError::validation("limit must be between 1 and 100"));
            }
            n
        }
    };
    let requested_space = optional_space_param(&params)?;
    let space_id = spaces::resolve_read_space(&state, &actor, requested_space).await?;
    let cursor_binding = serde_json::to_string(&json!({
        "kinds": kinds,
        "source": source,
        "space_id": space_id,
    }))
    .unwrap_or_default();
    let offset = cursor::offset_from_cursor_bound(
        &state.config.cursor_hmac_secret,
        params.get("cursor").map(|s| s.as_str()),
        &cursor_binding,
    )?;
    let include = get_includes(
        params.get("include").map(|s| s.as_str()),
        MEMORY_GET_INCLUDES,
    )?;
    let default_include = vec![
        "kind",
        "text",
        "valid",
        "superseded_by",
        "source",
        "created_at",
    ]
    .into_iter()
    .map(|s| s.to_string())
    .collect::<Vec<_>>();
    let effective_include = if params.contains_key("include") {
        include.clone()
    } else {
        default_include
    };

    let (rows, has_more) = memories::list_memories(
        &state,
        &actor,
        &ListMemoryParams {
            kinds: kinds.map(|v| v.into_iter().map(|k| k.to_lowercase()).collect()),
            source,
            space_id,
            as_of,
            limit,
            offset,
        },
    )
    .await?;
    let mut items = Vec::with_capacity(rows.len());
    for r in &rows {
        let mut v = memories::memory_detail_json(&state, r, &effective_include, as_of).await;
        if !params.contains_key("include") {
            if let Some(o) = v.as_object_mut() {
                o.remove("history");
            }
        }
        items.push(v);
    }
    let next_cursor = if has_more {
        Some(cursor::cursor_for_offset_bound(
            &state.config.cursor_hmac_secret,
            offset + items.len(),
            &cursor_binding,
        ))
    } else {
        None
    };
    Ok(Json(json!({"memories": items, "next_cursor": next_cursor})))
}

pub async fn get_memory_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_MEMORIES_READ)?;
    let id = parse_uuid_param(&id, "memory id")?;
    let params = parse_query_params(&uri, &["include", "as_of", "space_id"])?;
    let requested_space = optional_space_param(&params)?;
    let space_id = spaces::resolve_read_space(&state, &actor, requested_space).await?;
    let include = match params.get("include") {
        None => MEMORY_GET_INCLUDES.iter().map(|s| s.to_string()).collect(),
        Some(s) => get_includes(Some(s.as_str()), MEMORY_GET_INCLUDES)?,
    };
    let as_of = parse_time_field(params.get("as_of").map(|s| s.as_str()), "as_of")?
        .unwrap_or_else(OffsetDateTime::now_utc);
    let row = memories::get_memory_row_in_space(&state, &actor, id, space_id).await?;
    let v = memories::memory_detail_json(&state, &row, &include, as_of).await;
    Ok(Json(v))
}

pub async fn delete_memory_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_MEMORIES_DELETE)?;
    let id = parse_uuid_param(&id, "memory id")?;
    let params = parse_query_params(&uri, &["space_id"])?;
    let requested_space = optional_space_param(&params)?;
    let space_filter = spaces::resolve_read_space(&state, &actor, requested_space).await?;
    memories::delete_memory(&state, &actor, id, space_filter).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

fn idem_meta<'a>(
    tenant_id: &'a str,
    key: &'a str,
    request_hash: &'a [u8],
    status: StatusCode,
) -> IdempotencyMeta<'a> {
    IdempotencyMeta {
        tenant_id,
        key,
        request_hash,
        status_code: status.as_u16() as i32,
    }
}

pub async fn create_memories_batch_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_MEMORIES_WRITE)?;
    let req: CreateMemoriesBatchRequest = parse_json(&body)?;
    let idem = idempotency_key(&headers)?;
    let out = if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        if let Some((status, body)) =
            idempotency::lookup(&state.pool, &actor.tenant_id, key, &hash).await?
        {
            return Ok(replay_response(status, body));
        }
        let meta = idem_meta(&actor.tenant_id, key, &hash, StatusCode::CREATED);
        let batch_space = req.space_id;
        memories::create_memories_batch(&state, &actor, &req.memories, batch_space, Some(meta))
            .await?
    } else {
        let batch_space = req.space_id;
        memories::create_memories_batch(&state, &actor, &req.memories, batch_space, None).await?
    };
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

pub async fn delete_memories_batch_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_MEMORIES_DELETE)?;
    let req: DeleteMemoriesBatchRequest = parse_json(&body)?;
    let idem = idempotency_key(&headers)?;
    let batch_id = idem.clone().unwrap_or_else(|| Uuid::now_v7().to_string());
    let space_filter = spaces::resolve_read_space(&state, &actor, req.space_id).await?;
    let out = if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        if let Some((status, body)) =
            idempotency::lookup(&state.pool, &actor.tenant_id, key, &hash).await?
        {
            return Ok(replay_response(status, body));
        }
        let meta = idem_meta(&actor.tenant_id, key, &hash, StatusCode::OK);
        memories::delete_memories_batch(
            &state,
            &actor,
            &req.ids,
            &batch_id,
            space_filter,
            Some(meta),
        )
        .await?
    } else {
        memories::delete_memories_batch(&state, &actor, &req.ids, &batch_id, space_filter, None)
            .await?
    };
    Ok((StatusCode::OK, Json(out)).into_response())
}

pub async fn create_documents_batch_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_DOCUMENTS_WRITE)?;
    let req: CreateDocumentsBatchRequest = parse_json(&body)?;
    let idem = idempotency_key(&headers)?;
    let out = if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        if let Some((status, body)) =
            idempotency::lookup(&state.pool, &actor.tenant_id, key, &hash).await?
        {
            return Ok(replay_response(status, body));
        }
        let meta = idem_meta(&actor.tenant_id, key, &hash, StatusCode::CREATED);
        let batch_space = req.space_id;
        documents::create_documents_batch(&state, &actor, &req.documents, batch_space, Some(meta))
            .await?
    } else {
        let batch_space = req.space_id;
        documents::create_documents_batch(&state, &actor, &req.documents, batch_space, None).await?
    };
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

pub async fn add_document_versions_batch_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(doc_id): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_DOCUMENTS_WRITE)?;
    let doc_id = parse_uuid_param(&doc_id, "document id")?;
    let req: AddVersionsBatchRequest = parse_json(&body)?;
    let idem = idempotency_key(&headers)?;
    let out = if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        if let Some((status, body)) =
            idempotency::lookup(&state.pool, &actor.tenant_id, key, &hash).await?
        {
            return Ok(replay_response(status, body));
        }
        let meta = idem_meta(&actor.tenant_id, key, &hash, StatusCode::CREATED);
        let space_filter = req.space_id;
        documents::add_document_versions_batch(
            &state,
            &actor,
            doc_id,
            &req.versions,
            space_filter,
            Some(meta),
        )
        .await?
    } else {
        let space_filter = req.space_id;
        documents::add_document_versions_batch(
            &state,
            &actor,
            doc_id,
            &req.versions,
            space_filter,
            None,
        )
        .await?
    };
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

pub async fn delete_documents_batch_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_DOCUMENTS_DELETE)?;
    let req: DeleteDocumentsBatchRequest = parse_json(&body)?;
    let idem = idempotency_key(&headers)?;
    let batch_id = idem.clone().unwrap_or_else(|| Uuid::now_v7().to_string());
    let space_filter = spaces::resolve_read_space(&state, &actor, req.space_id).await?;
    let out = if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        if let Some((status, body)) =
            idempotency::lookup(&state.pool, &actor.tenant_id, key, &hash).await?
        {
            return Ok(replay_response(status, body));
        }
        let meta = idem_meta(&actor.tenant_id, key, &hash, StatusCode::OK);
        documents::delete_documents_batch(
            &state,
            &actor,
            &req.ids,
            &batch_id,
            space_filter,
            Some(meta),
        )
        .await?
    } else {
        documents::delete_documents_batch(&state, &actor, &req.ids, &batch_id, space_filter, None)
            .await?
    };
    Ok((StatusCode::OK, Json(out)).into_response())
}

pub async fn create_import_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    let req: CreateImportRequest = parse_json(&body)?;
    let idem = idempotency_key(&headers)?;
    let out = if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        if let Some((status, body)) =
            idempotency::lookup(&state.pool, &actor.tenant_id, key, &hash).await?
        {
            return Ok(replay_response(status, body));
        }
        let meta = idem_meta(&actor.tenant_id, key, &hash, StatusCode::ACCEPTED);
        imports::enqueue(&state, &actor, &req, Some(meta)).await?
    } else {
        imports::enqueue(&state, &actor, &req, None).await?
    };
    Ok((StatusCode::ACCEPTED, Json(out)).into_response())
}

pub async fn get_import_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    let id = parse_uuid_param(&id, "import id")?;
    let out = imports::get_status(&state, &actor, id).await?;
    Ok(Json(out))
}

pub async fn create_relation_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_MEMORIES_WRITE)?;
    let req: CreateRelationRequest = parse_json(&body)?;
    let idem = idempotency_key(&headers)?;
    if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        if let Some((status, body)) =
            idempotency::lookup(&state.pool, &actor.tenant_id, key, &hash).await?
        {
            return Ok(replay_response(status, body));
        }
    }
    let rows =
        relations::create_relations(&state, &actor, std::slice::from_ref(&req), None).await?;
    let row = rows
        .first()
        .ok_or_else(|| ApiError::Internal("relation create returned no row".into()))?;
    let out = relations::relation_json(row, OffsetDateTime::now_utc());
    if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        idempotency::store_pool(
            &state.pool,
            &actor.tenant_id,
            key,
            &hash,
            StatusCode::CREATED,
            &out,
        )
        .await?;
    }
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

pub async fn create_relations_batch_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_MEMORIES_WRITE)?;
    let req: CreateRelationsBatchRequest = parse_json(&body)?;
    let idem = idempotency_key(&headers)?;
    if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        if let Some((status, body)) =
            idempotency::lookup(&state.pool, &actor.tenant_id, key, &hash).await?
        {
            return Ok(replay_response(status, body));
        }
    }
    let rows = relations::create_relations(&state, &actor, &req.relations, req.space_id).await?;
    let now = OffsetDateTime::now_utc();
    let items: Vec<Value> = rows
        .iter()
        .map(|r| relations::relation_json(r, now))
        .collect();
    let out = json!({"relations": items, "count": items.len()});
    if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        idempotency::store_pool(
            &state.pool,
            &actor.tenant_id,
            key,
            &hash,
            StatusCode::CREATED,
            &out,
        )
        .await?;
    }
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

pub async fn list_relations_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_MEMORIES_READ)?;
    let params = parse_query_params(
        &uri,
        &[
            "subject_id",
            "object_id",
            "predicate",
            "source",
            "space_id",
            "as_of",
            "limit",
            "cursor",
        ],
    )?;
    let subject_id = params
        .get("subject_id")
        .filter(|s| !s.trim().is_empty())
        .map(|s| parse_uuid_param(s, "subject_id"))
        .transpose()?;
    let object_id = params
        .get("object_id")
        .filter(|s| !s.trim().is_empty())
        .map(|s| parse_uuid_param(s, "object_id"))
        .transpose()?;
    let predicate = match params.get("predicate").filter(|s| !s.trim().is_empty()) {
        Some(p) => Some(crate::entity::canonical_predicate_read(&state.pool, p).await?),
        None => None,
    };
    let source = params
        .get("source")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let as_of = parse_time_field(params.get("as_of").map(|s| s.as_str()), "as_of")?
        .unwrap_or_else(OffsetDateTime::now_utc);
    let limit = match params.get("limit") {
        None => 50usize,
        Some(s) => {
            let n = s
                .trim()
                .parse::<usize>()
                .map_err(|_| ApiError::validation("limit must be a positive integer"))?;
            if n == 0 || n > 100 {
                return Err(ApiError::validation("limit must be between 1 and 100"));
            }
            n
        }
    };
    let requested_space = optional_space_param(&params)?;
    let space_id = spaces::resolve_read_space(&state, &actor, requested_space).await?;
    let cursor_binding = serde_json::to_string(&json!({
        "subject_id": subject_id,
        "object_id": object_id,
        "predicate": predicate,
        "source": source,
        "space_id": space_id,
    }))
    .unwrap_or_default();
    let offset = cursor::offset_from_cursor_bound(
        &state.config.cursor_hmac_secret,
        params.get("cursor").map(|s| s.as_str()),
        &cursor_binding,
    )?;
    let (rows, has_more) = relations::list_relations(
        &state,
        &actor,
        &ListRelationsParams {
            subject_id,
            object_id,
            predicate,
            source,
            space_id,
            as_of,
            limit,
            offset,
        },
    )
    .await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|r| relations::relation_json(r, as_of))
        .collect();
    let next_cursor = if has_more {
        Some(cursor::cursor_for_offset_bound(
            &state.config.cursor_hmac_secret,
            offset + items.len(),
            &cursor_binding,
        ))
    } else {
        None
    };
    Ok(Json(
        json!({"relations": items, "next_cursor": next_cursor}),
    ))
}

pub async fn delete_relation_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_MEMORIES_DELETE)?;
    let id = parse_uuid_param(&id, "relation id")?;
    let params = parse_query_params(&uri, &["space_id"])?;
    let requested_space = optional_space_param(&params)?;
    let space_filter = spaces::resolve_read_space(&state, &actor, requested_space).await?;
    relations::delete_relations(&state, &actor, &[id], space_filter).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub async fn batch_delete_relations_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_MEMORIES_DELETE)?;
    let req: BatchDeleteRelationsRequest = parse_json(&body)?;
    let idem = idempotency_key(&headers)?;
    if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        if let Some((status, body)) =
            idempotency::lookup(&state.pool, &actor.tenant_id, key, &hash).await?
        {
            return Ok(replay_response(status, body));
        }
    }
    let space_filter = spaces::resolve_read_space(&state, &actor, req.space_id).await?;
    let deleted = relations::delete_relations(&state, &actor, &req.ids, space_filter).await?;
    let results: Vec<Value> = req
        .ids
        .iter()
        .enumerate()
        .map(|(i, id)| json!({"index": i, "id": id, "status": "deleted"}))
        .collect();
    let batch_id = idem.clone().unwrap_or_else(|| Uuid::now_v7().to_string());
    let out = json!({"results": results, "batch_id": batch_id, "deleted": deleted.len()});
    if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        idempotency::store_pool(
            &state.pool,
            &actor.tenant_id,
            key,
            &hash,
            StatusCode::OK,
            &out,
        )
        .await?;
    }
    Ok((StatusCode::OK, Json(out)).into_response())
}

pub async fn list_entities_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_MEMORIES_READ)?;
    let params = parse_query_params(
        &uri,
        &["q", "type", "space_id", "limit", "cursor", "semantic"],
    )?;
    let q = params
        .get("q")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(q) = &q {
        if q.chars().count() > 200 {
            return Err(ApiError::validation("q is too long"));
        }
    }
    let semantic = match params.get("semantic").map(|s| s.trim()) {
        None | Some("") => false,
        Some(v) => match v.to_lowercase().as_str() {
            "true" | "1" => true,
            "false" | "0" => false,
            _ => return Err(ApiError::validation("semantic must be true or false")),
        },
    };
    let entity_type = params
        .get("type")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let limit = match params.get("limit") {
        None => 50usize,
        Some(s) => {
            let n = s
                .trim()
                .parse::<usize>()
                .map_err(|_| ApiError::validation("limit must be a positive integer"))?;
            if n == 0 || n > 100 {
                return Err(ApiError::validation("limit must be between 1 and 100"));
            }
            n
        }
    };
    let requested_space = optional_space_param(&params)?;
    let space_id = spaces::resolve_read_space(&state, &actor, requested_space).await?;
    if semantic {
        if params.contains_key("cursor") {
            return Err(ApiError::validation(
                "cursor is not supported for semantic search",
            ));
        }
        let query = match &q {
            Some(q) => q,
            None => return Err(ApiError::validation("q is required for semantic search")),
        };
        let (hits, degraded) = relations::semantic_entities(
            &state,
            &actor.tenant_id,
            &actor.user_id.to_string(),
            query,
            entity_type.as_deref(),
            space_id,
            limit,
        )
        .await?;
        let items: Vec<Value> = hits
            .into_iter()
            .map(|h| {
                let mut v = relations::entity_json(&h.entity);
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("score".into(), json!(h.score));
                }
                v
            })
            .collect();
        return Ok(Json(json!({
            "entities": items,
            "next_cursor": Value::Null,
            "degraded": degraded,
        })));
    }
    let cursor_binding = serde_json::to_string(&json!({
        "q": q,
        "type": entity_type,
        "space_id": space_id,
    }))
    .unwrap_or_default();
    let offset = cursor::offset_from_cursor_bound(
        &state.config.cursor_hmac_secret,
        params.get("cursor").map(|s| s.as_str()),
        &cursor_binding,
    )?;
    let (rows, has_more) = relations::list_entities(
        &state,
        &actor.tenant_id,
        &actor.user_id.to_string(),
        q.as_deref(),
        entity_type.as_deref(),
        space_id,
        limit,
        offset,
    )
    .await?;
    let items: Vec<Value> = rows.iter().map(relations::entity_json).collect();
    let next_cursor = if has_more {
        Some(cursor::cursor_for_offset_bound(
            &state.config.cursor_hmac_secret,
            offset + items.len(),
            &cursor_binding,
        ))
    } else {
        None
    };
    Ok(Json(json!({"entities": items, "next_cursor": next_cursor})))
}

pub async fn get_entity_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_MEMORIES_READ)?;
    let id = parse_uuid_param(&id, "entity id")?;
    let params = parse_query_params(&uri, &["as_of", "limit", "space_id"])?;
    let requested_space = optional_space_param(&params)?;
    let space_id = spaces::resolve_read_space(&state, &actor, requested_space).await?;
    let as_of = parse_time_field(params.get("as_of").map(|s| s.as_str()), "as_of")?
        .unwrap_or_else(OffsetDateTime::now_utc);
    let limit = match params.get("limit") {
        None => 50usize,
        Some(s) => {
            let n = s
                .trim()
                .parse::<usize>()
                .map_err(|_| ApiError::validation("limit must be a positive integer"))?;
            if n == 0 || n > 100 {
                return Err(ApiError::validation("limit must be between 1 and 100"));
            }
            n
        }
    };
    let out = relations::get_entity_detail(&state, &actor, id, as_of, limit, space_id).await?;
    Ok(Json(out))
}

pub async fn traverse_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_MEMORIES_READ)?;
    let req: TraverseRequest = parse_json(&body)?;
    let out = relations::traverse_relations(&state, &actor, &req).await?;
    Ok(Json(out))
}

pub async fn query_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_MEMORIES_READ)?;
    let req: QueryRequest = parse_json(&body)?;
    let wants_chunks = req
        .include
        .as_ref()
        .map(|v| v.iter().any(|x| x == "chunks"))
        .unwrap_or(true);
    if wants_chunks {
        actor.require(auth::PERM_DOCUMENTS_READ)?;
    }
    let out = query::run_query(&state, &actor, &req).await?;
    Ok(Json(out))
}

async fn create_document_response(
    state: &AppState,
    actor: &AuthUser,
    doc_id: Uuid,
) -> Result<Value, ApiError> {
    documents::document_detail(
        state,
        actor,
        doc_id,
        &DetailOptions {
            space_id: None,
            version: None,
            as_of: None,
            include: Vec::new(),
            explicit_include: false,
        },
    )
    .await
}

pub async fn create_document_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_DOCUMENTS_WRITE)?;
    let req: CreateDocumentRequest = parse_json(&body)?;
    let idem = idempotency_key(&headers)?;
    if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        if let Some((status, body)) =
            idempotency::lookup(&state.pool, &actor.tenant_id, key, &hash).await?
        {
            return Ok(replay_response(status, body));
        }
    }
    let (doc, _ver) = documents::create_document(&state, &actor, &req).await?;
    let out = create_document_response(&state, &actor, doc.id).await?;
    if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        idempotency::store_pool(
            &state.pool,
            &actor.tenant_id,
            key,
            &hash,
            StatusCode::CREATED,
            &out,
        )
        .await?;
    }
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

pub async fn add_document_version_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(doc_id): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_DOCUMENTS_WRITE)?;
    let doc_id = parse_uuid_param(&doc_id, "document id")?;
    let req: AddVersionRequest = parse_json(&body)?;
    let idem = idempotency_key(&headers)?;
    if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        if let Some((status, body)) =
            idempotency::lookup(&state.pool, &actor.tenant_id, key, &hash).await?
        {
            return Ok(replay_response(status, body));
        }
    }
    let (_doc, ver) = documents::add_document_version(&state, &actor, doc_id, &req).await?;
    let out = documents::document_detail(
        &state,
        &actor,
        doc_id,
        &DetailOptions {
            space_id: None,
            version: Some(ver.version),
            as_of: None,
            include: Vec::new(),
            explicit_include: false,
        },
    )
    .await?;
    if let Some(key) = &idem {
        let hash = cursor::body_hash(&body);
        idempotency::store_pool(
            &state.pool,
            &actor.tenant_id,
            key,
            &hash,
            StatusCode::CREATED,
            &out,
        )
        .await?;
    }
    Ok((StatusCode::CREATED, Json(out)).into_response())
}

pub async fn list_documents_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_DOCUMENTS_READ)?;
    let params = parse_query_params(&uri, &["limit", "cursor", "include", "space_id"])?;
    if let Some(inc) = params.get("include") {
        let _ = get_includes(Some(inc.as_str()), DOCUMENT_GET_INCLUDES)?;
    }
    let limit = match params.get("limit") {
        None => 50usize,
        Some(s) => {
            let n = s
                .trim()
                .parse::<usize>()
                .map_err(|_| ApiError::validation("limit must be a positive integer"))?;
            if n == 0 || n > 100 {
                return Err(ApiError::validation("limit must be between 1 and 100"));
            }
            n
        }
    };
    let requested_space = optional_space_param(&params)?;
    let space_id = spaces::resolve_read_space(&state, &actor, requested_space).await?;
    let cursor_binding = serde_json::to_string(&json!({"space_id": space_id})).unwrap_or_default();
    let offset = cursor::offset_from_cursor_bound(
        &state.config.cursor_hmac_secret,
        params.get("cursor").map(|s| s.as_str()),
        &cursor_binding,
    )?;
    let (docs, has_more) = documents::list_documents(
        &state,
        &actor,
        &documents::ListDocsParams {
            space_id,
            limit,
            offset,
        },
    )
    .await?;
    let next_cursor = if has_more {
        Some(cursor::cursor_for_offset_bound(
            &state.config.cursor_hmac_secret,
            offset + docs.len(),
            &cursor_binding,
        ))
    } else {
        None
    };
    Ok(Json(json!({"documents": docs, "next_cursor": next_cursor})))
}

pub async fn get_document_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(doc_id): Path<String>,
    uri: Uri,
) -> Result<Json<Value>, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_DOCUMENTS_READ)?;
    let doc_id = parse_uuid_param(&doc_id, "document id")?;
    let params = parse_query_params(&uri, &["include", "version", "as_of", "space_id"])?;
    let requested_space = optional_space_param(&params)?;
    let space_id = spaces::resolve_read_space(&state, &actor, requested_space).await?;
    let (include, explicit) = match params.get("include") {
        None => (
            DOCUMENT_GET_INCLUDES
                .iter()
                .map(|s| s.to_string())
                .collect(),
            false,
        ),
        Some(s) => {
            let inc = get_includes(Some(s.as_str()), DOCUMENT_GET_INCLUDES)?;
            (inc, true)
        }
    };
    let version = match params.get("version") {
        None => None,
        Some(s) => Some(
            s.trim()
                .parse::<i32>()
                .map_err(|_| ApiError::validation("version must be a positive integer"))?,
        ),
    };
    let as_of = parse_time_field(params.get("as_of").map(|s| s.as_str()), "as_of")?;
    if version.is_some() && as_of.is_some() {
        return Err(ApiError::validation(
            "provide either version or as_of, not both",
        ));
    }
    let v = documents::document_detail(
        &state,
        &actor,
        doc_id,
        &DetailOptions {
            space_id,
            version,
            as_of,
            include,
            explicit_include: explicit,
        },
    )
    .await?;
    Ok(Json(v))
}

pub async fn delete_document_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(doc_id): Path<String>,
    uri: Uri,
) -> Result<Response, ApiError> {
    let actor = require_user(&state, &headers, false).await?;
    actor.require(auth::PERM_DOCUMENTS_DELETE)?;
    let doc_id = parse_uuid_param(&doc_id, "document id")?;
    let params = parse_query_params(&uri, &["space_id"])?;
    let requested_space = optional_space_param(&params)?;
    let space_filter = spaces::resolve_read_space(&state, &actor, requested_space).await?;
    documents::delete_document(&state, &actor, doc_id, space_filter).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

// ---------------- Background init for external stores ----------------

async fn ensure_external_once(state: &AppState) -> (bool, bool) {
    let memories = match vectors::ensure_collection(state).await {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(error = %e, "qdrant memories collection init failed; will retry");
            false
        }
    };
    let entities = match vectors::ensure_entities_collection(state).await {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(error = %e, "qdrant entities collection init failed; will retry");
            false
        }
    };
    let q = memories && entities;
    let d = match graph::ensure_schema(state).await {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(error = %e, "dgraph schema init failed; will retry");
            false
        }
    };
    (q, d)
}

pub async fn external_init_loop(
    state: Arc<AppState>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut qdone = false;
    let mut ddone = false;
    loop {
        if !qdone || !ddone {
            let (q, d) = ensure_external_once(&state).await;
            qdone = qdone || q;
            ddone = ddone || d;
        }
        if qdone && ddone {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() { break; }
            }
        }
    }
}

// ---------------- Static UI + SPA fallback ----------------

#[derive(rust_embed::RustEmbed)]
#[folder = "web/dist"]
struct Assets;

pub async fn static_handler(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path.starts_with("v1/")
        || path == "v1"
        || path.starts_with("auth/")
        || path.starts_with("oauth/")
        || path == "mcp"
        || path.starts_with(".well-known/")
    {
        return ApiError::not_found("not found").into_response();
    }
    let candidate = if path.is_empty() { "index.html" } else { path };
    if let Some(file) = Assets::get(candidate) {
        let mime = mime_guess::from_path(candidate).first_or_octet_stream();
        let mut resp = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime.as_ref())
            .body(Body::from(file.data.into_owned()))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        let cache = if candidate.starts_with("assets/") {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };
        if let Ok(v) = HeaderValue::from_str(cache) {
            resp.headers_mut().insert(header::CACHE_CONTROL, v);
        }
        return resp;
    }
    let has_extension = candidate
        .rsplit('/')
        .next()
        .map(|s| s.contains('.'))
        .unwrap_or(false);
    if has_extension {
        return ApiError::not_found("asset not found").into_response();
    }
    match Assets::get("index.html") {
        Some(file) => {
            let mime = mime_guess::from_path("index.html").first_or_octet_stream();
            let mut resp = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime.as_ref())
                .header(header::CACHE_CONTROL, "no-cache")
                .body(Body::from(file.data.into_owned()))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            resp
        }
        None => ApiError::not_found("UI bundle not found").into_response(),
    }
}

// ---------------- Observability, security headers, CSRF, timeout middleware ----------------

fn request_id(headers: &HeaderMap) -> String {
    if let Some(v) = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 64
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        })
    {
        return v.to_string();
    }
    Uuid::now_v7().to_string()
}

fn has_app_cookie(headers: &HeaderMap) -> bool {
    let cookies = auth::parse_cookies(headers);
    cookies.keys().any(|k| {
        k == "cue_store_access"
            || k == "cue_store_refresh"
            || k == "cue_store_auth"
            || k.ends_with("cue_store_access")
            || k.ends_with("cue_store_refresh")
            || k.ends_with("cue_store_auth")
    })
}

fn origin_allowed(state: &AppState, headers: &HeaderMap) -> bool {
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    if let Some(o) = origin {
        return o.trim_end_matches('/') == state.config.public_origin;
    }
    if let Some(referer) = headers.get(header::REFERER).and_then(|v| v.to_str().ok()) {
        return referer == state.config.public_origin
            || referer.starts_with(&format!("{}/", state.config.public_origin));
    }
    false
}

/// Chromium sends `Origin: null` for an HTML form POST from a document served
/// with `Referrer-Policy: no-referrer`. The OAuth consent form is the only
/// server-rendered form; its handler enforces a double-submit CSRF cookie and
/// token, so allow that one cross-origin-check exception.
fn cookie_mutation_origin_ok(
    state: &AppState,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
) -> bool {
    let has_origin_header =
        headers.contains_key(header::ORIGIN) || headers.contains_key(header::REFERER);
    if has_origin_header && origin_allowed(state, headers) {
        return true;
    }
    if *method == Method::POST && path == "/oauth/authorize" {
        if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
            if origin == "null" {
                return true;
            }
        }
    }
    false
}

pub async fn obs_middleware(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let started = std::time::Instant::now();
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let req_id = request_id(req.headers());
    let matched_route = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|p| p.as_str().to_string());
    let route_label = crate::metrics::route_label(&path, matched_route.as_deref());

    let mut resp = if state.is_draining() && path.starts_with("/v1/") {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "draining", "error_description": "server is shutting down"})),
        )
            .into_response()
    } else if method != Method::GET
        && method != Method::HEAD
        && method != Method::OPTIONS
        && auth::get_bearer(req.headers()).is_none()
        && has_app_cookie(req.headers())
        && !cookie_mutation_origin_ok(&state, &method, &path, req.headers())
    {
        (
            StatusCode::FORBIDDEN,
            Json(
                json!({"error": "forbidden", "error_description": "cross-origin request rejected"}),
            ),
        )
            .into_response()
    } else {
        let timeout = if method == Method::POST && path.starts_with("/v1/documents") {
            Duration::from_secs(300)
        } else {
            Duration::from_secs(30)
        };
        match tokio::time::timeout(timeout, next.run(req)).await {
            Ok(r) => r,
            Err(_) => (
                StatusCode::GATEWAY_TIMEOUT,
                Json(json!({"error": "timeout", "error_description": "request timed out"})),
            )
                .into_response(),
        }
    };

    if let Ok(v) = HeaderValue::from_str(&req_id) {
        resp.headers_mut().insert("x-request-id", v);
    }
    let hdrs = resp.headers_mut();
    let static_headers: [(&'static str, &'static str); 5] = [
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "no-referrer"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()",
        ),
        ("cross-origin-opener-policy", "same-origin"),
    ];
    for (k, v) in static_headers {
        hdrs.insert(
            header::HeaderName::from_static(k),
            HeaderValue::from_static(v),
        );
    }
    let is_html = hdrs
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.starts_with("text/html"))
        .unwrap_or(false);
    if is_html {
        // The OAuth consent page posts a form that 302s to the client's
        // (external or custom-scheme) redirect URI. Browsers enforce
        // form-action across that redirect, so omit it on the consent document
        // only; the SPA keeps the stricter form-action 'self'.
        let csp = if path == "/oauth/authorize" {
            "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'"
        } else {
            "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'"
        };
        let v = HeaderValue::from_static(csp);
        hdrs.insert(header::CONTENT_SECURITY_POLICY, v);
    }
    if state.config.public_origin.starts_with("https://") {
        {
            let v = HeaderValue::from_static("max-age=31536000; includeSubDomains");
            hdrs.insert(header::STRICT_TRANSPORT_SECURITY, v);
        }
    }
    if (path.starts_with("/v1/")
        || path == "/mcp"
        || path.starts_with("/oauth/token")
        || path.starts_with("/auth/"))
        && !hdrs.contains_key(header::CACHE_CONTROL)
    {
        hdrs.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }

    let status = resp.status();
    state.metrics.observe_http(
        method.as_str(),
        &route_label,
        status.as_u16(),
        started.elapsed().as_secs_f64(),
    );
    if status.is_client_error() || status.is_server_error() {
        state
            .metrics
            .observe_http_error(method.as_str(), &route_label, status.as_u16());
    }
    tracing::info!(
        request_id = %req_id,
        method = %method,
        route = %route_label,
        status = status.as_u16(),
        duration_ms = started.elapsed().as_secs_f64() * 1000.0,
        "request"
    );
    resp
}

// ---------------- MCP shared helpers used from mcp.rs ----------------

pub async fn mcp_list_memories(
    state: &AppState,
    actor: &AuthUser,
    params: &HashMap<String, String>,
) -> Result<Value, ApiError> {
    actor.require(auth::PERM_MEMORIES_READ)?;
    let kinds = csv_param(params.get("kinds")).or_else(|| csv_param(params.get("kind")));
    if let Some(ks) = &kinds {
        for k in ks {
            if !MEMORY_KINDS.contains(&k.to_lowercase().as_str()) {
                return Err(ApiError::validation(format!("unknown memory kind: {k}")));
            }
        }
    }
    let source = params
        .get("source")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let as_of = parse_time_field(params.get("as_of").map(|s| s.as_str()), "as_of")?
        .unwrap_or_else(OffsetDateTime::now_utc);
    let limit = match params.get("limit") {
        None => 50usize,
        Some(s) => {
            let n = s
                .trim()
                .parse::<usize>()
                .map_err(|_| ApiError::validation("limit must be a positive integer"))?;
            if n == 0 || n > 100 {
                return Err(ApiError::validation("limit must be between 1 and 100"));
            }
            n
        }
    };
    let requested_space = optional_space_param(params)?;
    let space_id = spaces::resolve_read_space(state, actor, requested_space).await?;
    let cursor_binding = serde_json::to_string(&json!({
        "kinds": kinds,
        "source": source,
        "space_id": space_id,
    }))
    .unwrap_or_default();
    let offset = cursor::offset_from_cursor_bound(
        &state.config.cursor_hmac_secret,
        params.get("cursor").map(|s| s.as_str()),
        &cursor_binding,
    )?;
    let default_include = vec![
        "kind",
        "text",
        "valid",
        "superseded_by",
        "source",
        "created_at",
    ]
    .into_iter()
    .map(|s| s.to_string())
    .collect::<Vec<_>>();
    let include = match params.get("include") {
        None => default_include,
        Some(s) => get_includes(Some(s.as_str()), MEMORY_GET_INCLUDES)?,
    };
    let (rows, has_more) = memories::list_memories(
        state,
        actor,
        &ListMemoryParams {
            kinds: kinds.map(|v| v.into_iter().map(|k| k.to_lowercase()).collect()),
            source,
            space_id,
            as_of,
            limit,
            offset,
        },
    )
    .await?;
    let mut items = Vec::with_capacity(rows.len());
    for r in &rows {
        items.push(memories::memory_detail_json(state, r, &include, as_of).await);
    }
    let next_cursor = if has_more {
        Some(cursor::cursor_for_offset_bound(
            &state.config.cursor_hmac_secret,
            offset + items.len(),
            &cursor_binding,
        ))
    } else {
        None
    };
    Ok(json!({"memories": items, "next_cursor": next_cursor}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn csv_parsing_trims_and_drops_empty() {
        assert_eq!(
            csv_param(Some(&" a, b ,,c ".to_string())),
            Some(vec!["a".to_string(), "b".to_string(), "c".to_string()])
        );
        assert_eq!(csv_param(Some(&"".to_string())), None);
        assert_eq!(csv_param(None), None);
    }

    #[test]
    fn parse_uuid_rejects_garbage() {
        assert!(parse_uuid_param("not-a-uuid", "id").is_err());
        assert!(parse_uuid_param(&Uuid::nil().to_string(), "id").is_ok());
    }

    #[test]
    fn all_permissions_sorted_in_whoami() {
        let set: BTreeSet<String> = auth::all_permissions();
        assert_eq!(set.len(), 6);
    }
}
