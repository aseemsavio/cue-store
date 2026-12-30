use serde_json::{json, Value};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::auth::{self, AppState, AuthUser};
use crate::cleanup;
use crate::db::safe_sql;
use crate::error::ApiError;
use crate::graph;
use crate::ids::{new_id, rfc3339};
use crate::models::{CreateSpaceRequest, UpdateSpaceRequest};
use crate::vectors;

pub const MAX_SPACE_NAME_CHARS: usize = 100;
pub const MAX_SPACE_DESCRIPTION_CHARS: usize = 500;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SpaceRow {
    pub id: Uuid,
    #[allow(dead_code)]
    pub tenant_id: String,
    #[allow(dead_code)]
    pub user_id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub is_default: bool,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

impl SpaceRow {
    pub fn json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "description": self.description,
            "is_default": self.is_default,
            "created_at": rfc3339(self.created_at),
            "updated_at": rfc3339(self.updated_at),
        })
    }
}

const SPACE_COLS: &str =
    "id, tenant_id, user_id, name, description, is_default, created_at, updated_at";

fn validate_name(raw: &str) -> Result<String, ApiError> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(ApiError::validation("name is required"));
    }
    if name.chars().count() > MAX_SPACE_NAME_CHARS {
        return Err(ApiError::validation(format!(
            "name must be at most {MAX_SPACE_NAME_CHARS} characters"
        )));
    }
    if name.chars().any(|c| c.is_control()) {
        return Err(ApiError::validation("name contains invalid characters"));
    }
    if name.eq_ignore_ascii_case("global") {
        return Err(ApiError::validation("Global is a reserved name"));
    }
    Ok(name.to_string())
}

fn validate_description(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(s) = raw else {
        return Ok(None);
    };
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    if s.chars().count() > MAX_SPACE_DESCRIPTION_CHARS {
        return Err(ApiError::validation(format!(
            "description must be at most {MAX_SPACE_DESCRIPTION_CHARS} characters"
        )));
    }
    if s.chars().any(|c| c.is_control()) {
        return Err(ApiError::validation(
            "description contains invalid characters",
        ));
    }
    Ok(Some(s.to_string()))
}

/// Ensure the immutable Default space exists for a user and return its id.
/// Safe to call from auth provisioning and request paths.
pub async fn ensure_default_space_for(
    pool: &PgPool,
    tenant_id: &str,
    user_id: Uuid,
) -> Result<Uuid, ApiError> {
    if let Some(id) = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM spaces WHERE tenant_id=$1 AND user_id=$2 AND is_default",
    )
    .bind(tenant_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?
    {
        return Ok(id);
    }
    let id = new_id();
    let inserted = sqlx::query(
        r#"INSERT INTO spaces (id, tenant_id, user_id, name, description, is_default)
           VALUES ($1,$2,$3,'Default','Default space for new memories and documents',true)
           ON CONFLICT DO NOTHING"#,
    )
    .bind(id)
    .bind(tenant_id)
    .bind(user_id)
    .execute(pool)
    .await?;
    if inserted.rows_affected() == 1 {
        return Ok(id);
    }
    sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM spaces WHERE tenant_id=$1 AND user_id=$2 AND is_default",
    )
    .bind(tenant_id)
    .bind(user_id)
    .fetch_one(pool)
    .await
    .map_err(ApiError::from)
}

pub async fn ensure_default_space(state: &AppState, actor: &AuthUser) -> Result<Uuid, ApiError> {
    ensure_default_space_for(&state.pool, &actor.tenant_id, actor.user_id).await
}

/// Validate an explicit space id (tenant + user scoped). Missing/foreign spaces
/// are reported as 404 to avoid leaking existence across tenants.
pub async fn validate_space(state: &AppState, actor: &AuthUser, id: Uuid) -> Result<(), ApiError> {
    let found: Option<(Uuid,)> =
        sqlx::query_as("SELECT id FROM spaces WHERE id=$1 AND tenant_id=$2 AND user_id=$3")
            .bind(id)
            .bind(&actor.tenant_id)
            .bind(actor.user_id)
            .fetch_optional(&state.pool)
            .await?;
    if found.is_none() {
        return Err(ApiError::not_found("space not found"));
    }
    Ok(())
}

/// Resolve an optional read filter: None spans all spaces (Global), Some must
/// exist and belong to the actor.
pub async fn resolve_read_space(
    state: &AppState,
    actor: &AuthUser,
    space_id: Option<Uuid>,
) -> Result<Option<Uuid>, ApiError> {
    match space_id {
        None => Ok(None),
        Some(id) => {
            validate_space(state, actor, id).await?;
            Ok(Some(id))
        }
    }
}

/// Resolve the write target: explicit space if supplied, otherwise Default.
pub async fn resolve_write_space(
    state: &AppState,
    actor: &AuthUser,
    space_id: Option<Uuid>,
) -> Result<Uuid, ApiError> {
    match space_id {
        Some(id) => {
            validate_space(state, actor, id).await?;
            Ok(id)
        }
        None => ensure_default_space(state, actor).await,
    }
}

pub async fn list_spaces(state: &AppState, actor: &AuthUser) -> Result<Value, ApiError> {
    let rows: Vec<SpaceRow> = sqlx::query_as(safe_sql(format!(
        "SELECT {SPACE_COLS} FROM spaces
         WHERE tenant_id=$1 AND user_id=$2
         ORDER BY is_default DESC, created_at ASC, id ASC"
    )))
    .bind(&actor.tenant_id)
    .bind(actor.user_id)
    .fetch_all(&state.pool)
    .await?;
    Ok(json!({"spaces": rows.iter().map(SpaceRow::json).collect::<Vec<_>>()}))
}

pub async fn get_space(state: &AppState, actor: &AuthUser, id: Uuid) -> Result<Value, ApiError> {
    let row: Option<SpaceRow> = sqlx::query_as(safe_sql(format!(
        "SELECT {SPACE_COLS} FROM spaces WHERE id=$1 AND tenant_id=$2 AND user_id=$3"
    )))
    .bind(id)
    .bind(&actor.tenant_id)
    .bind(actor.user_id)
    .fetch_optional(&state.pool)
    .await?;
    let row = row.ok_or_else(|| ApiError::not_found("space not found"))?;
    Ok(json!({"space": row.json()}))
}

fn map_unique_violation(err: sqlx::Error) -> ApiError {
    if let sqlx::Error::Database(db) = &err {
        if db.code().as_deref() == Some("23505") {
            return ApiError::Conflict("a space with this name already exists".into());
        }
    }
    ApiError::from(err)
}

pub async fn create_space(
    state: &AppState,
    actor: &AuthUser,
    req: &CreateSpaceRequest,
) -> Result<Value, ApiError> {
    let name = validate_name(&req.name)?;
    let description = validate_description(req.description.as_deref())?;
    // Make sure Default exists first so the list is complete even for new users.
    let _ = ensure_default_space(state, actor).await?;
    let id = new_id();
    let row: Option<SpaceRow> = sqlx::query_as(safe_sql(format!(
        "INSERT INTO spaces (id, tenant_id, user_id, name, description, is_default)
         VALUES ($1,$2,$3,$4,$5,false)
         ON CONFLICT DO NOTHING
         RETURNING {SPACE_COLS}"
    )))
    .bind(id)
    .bind(&actor.tenant_id)
    .bind(actor.user_id)
    .bind(&name)
    .bind(&description)
    .fetch_optional(&state.pool)
    .await
    .map_err(map_unique_violation)?;
    let row =
        row.ok_or_else(|| ApiError::Conflict("a space with this name already exists".into()))?;
    auth::audit(
        &state.pool,
        &actor.tenant_id,
        &actor.actor_email,
        "space.create",
        Some(&row.id.to_string()),
        json!({"name": row.name, "user_id": actor.user_id}),
    )
    .await;
    Ok(json!({"space": row.json()}))
}

pub async fn update_space(
    state: &AppState,
    actor: &AuthUser,
    id: Uuid,
    req: &UpdateSpaceRequest,
) -> Result<Value, ApiError> {
    let existing: Option<SpaceRow> = sqlx::query_as(safe_sql(format!(
        "SELECT {SPACE_COLS} FROM spaces WHERE id=$1 AND tenant_id=$2 AND user_id=$3"
    )))
    .bind(id)
    .bind(&actor.tenant_id)
    .bind(actor.user_id)
    .fetch_optional(&state.pool)
    .await?;
    let existing = existing.ok_or_else(|| ApiError::not_found("space not found"))?;
    if existing.is_default {
        return Err(ApiError::Conflict(
            "the Default space cannot be modified".into(),
        ));
    }
    if req.name.is_none() && req.description.is_none() {
        return Err(ApiError::validation(
            "provide at least one of name or description",
        ));
    }
    let name = match &req.name {
        Some(n) => validate_name(n)?,
        None => existing.name.clone(),
    };
    let description = match &req.description {
        Some(d) => validate_description(Some(d))?,
        None => existing.description.clone(),
    };
    let row: Option<SpaceRow> = sqlx::query_as(safe_sql(format!(
        "UPDATE spaces
         SET name=$1, description=$2, updated_at=now()
         WHERE id=$3 AND tenant_id=$4 AND user_id=$5 AND is_default=false
         RETURNING {SPACE_COLS}"
    )))
    .bind(&name)
    .bind(&description)
    .bind(id)
    .bind(&actor.tenant_id)
    .bind(actor.user_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(map_unique_violation)?;
    let row =
        row.ok_or_else(|| ApiError::Conflict("a space with this name already exists".into()))?;
    auth::audit(
        &state.pool,
        &actor.tenant_id,
        &actor.actor_email,
        "space.update",
        Some(&row.id.to_string()),
        json!({"name": row.name, "user_id": actor.user_id}),
    )
    .await;
    Ok(json!({"space": row.json()}))
}

pub async fn delete_space(state: &AppState, actor: &AuthUser, id: Uuid) -> Result<(), ApiError> {
    let existing: Option<SpaceRow> = sqlx::query_as(safe_sql(format!(
        "SELECT {SPACE_COLS} FROM spaces WHERE id=$1 AND tenant_id=$2 AND user_id=$3"
    )))
    .bind(id)
    .bind(&actor.tenant_id)
    .bind(actor.user_id)
    .fetch_optional(&state.pool)
    .await?;
    let existing = existing.ok_or_else(|| ApiError::not_found("space not found"))?;
    if existing.is_default {
        return Err(ApiError::Conflict(
            "the Default space cannot be deleted".into(),
        ));
    }

    let mut tx = state.pool.begin().await?;
    let deleted = sqlx::query(
        "DELETE FROM spaces WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND is_default=false",
    )
    .bind(id)
    .bind(&actor.tenant_id)
    .bind(actor.user_id)
    .execute(&mut *tx)
    .await?;
    if deleted.rows_affected() == 0 {
        return Err(ApiError::not_found("space not found"));
    }
    // Postgres cascades memories and documents (versions/chunks). Enqueue
    // external cleanup in the same transaction so it cannot be lost.
    cleanup::enqueue_tx(
        &mut tx,
        &actor.tenant_id,
        "qdrant",
        json!({"filter": {"must": [{"key": "space_id", "match": {"value": id.to_string()}}]}}),
    )
    .await?;
    cleanup::enqueue_tx(
        &mut tx,
        &actor.tenant_id,
        "dgraph",
        json!({"kind": "space", "space_id": id.to_string()}),
    )
    .await?;
    tx.commit().await?;

    // Best-effort immediate cleanup; the durable queue retries on failure.
    if let Err(e) = vectors::delete_by_filter(
        state,
        json!({"must": [{"key": "space_id", "match": {"value": id.to_string()}}]}),
    )
    .await
    {
        tracing::warn!(error = %e, "space qdrant cleanup deferred to worker");
    }
    if let Err(e) = graph::delete_space_memories(state, &actor.tenant_id, id).await {
        tracing::warn!(error = %e, "space dgraph cleanup deferred to worker");
    }

    auth::audit(
        &state.pool,
        &actor.tenant_id,
        &actor.actor_email,
        "space.delete",
        Some(&id.to_string()),
        json!({"name": existing.name, "user_id": actor.user_id}),
    )
    .await;
    Ok(())
}

/// Resolve the write target for an item, preferring an explicit item space,
/// then an optional batch/request fallback, then Default.
pub async fn resolve_item_space(
    state: &AppState,
    actor: &AuthUser,
    item_space: Option<Uuid>,
    fallback: Option<Uuid>,
) -> Result<Uuid, ApiError> {
    resolve_write_space(state, actor, item_space.or(fallback)).await
}
