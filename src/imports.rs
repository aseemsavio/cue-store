use serde_json::{json, Value};
use sqlx::pool::PoolConnection;
use sqlx::{FromRow, Postgres};
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;
use tokio::sync::watch;
use uuid::Uuid;

use crate::auth::{self, AppState, AuthUser};
use crate::documents;
use crate::error::ApiError;
use crate::idempotency::{self, IdempotencyMeta};
use crate::ids::{new_id, rfc3339};
use crate::memories;
use crate::models::{CreateDocumentRequest, CreateImportRequest, CreateMemoryRequest};
use crate::outbox;
use crate::spaces;

pub const MAX_IMPORT_ITEMS: usize = 5000;
pub const IMPORT_CLAIM_BATCH: i64 = 64;

fn import_actor(tenant_id: String, user_id: Uuid) -> AuthUser {
    AuthUser {
        actor_id: user_id,
        actor_email: "import@cue-store".into(),
        user_id,
        oidc_sub: String::new(),
        email: "import@cue-store".into(),
        display_name: None,
        tenant_id,
        is_admin: false,
        can_impersonate: false,
        impersonating: None,
        permissions: std::collections::BTreeSet::new(),
        via: "import".into(),
        sid: None,
        agent: Some("import".into()),
    }
}

/// Enqueue a bounded asynchronous import job. The job row, per-item payloads,
/// and idempotency record commit in one transaction.
pub async fn enqueue(
    state: &AppState,
    actor: &AuthUser,
    req: &CreateImportRequest,
    idem: Option<IdempotencyMeta<'_>>,
) -> Result<Value, ApiError> {
    let kind = req.kind.trim().to_lowercase();
    if let Some(space_id) = req.space_id {
        spaces::validate_space(state, actor, space_id).await?;
    }
    let inject_space = |items: Vec<Value>| -> Vec<Value> {
        let Some(space_id) = req.space_id else {
            return items;
        };
        items
            .into_iter()
            .map(|mut v| {
                if let Some(obj) = v.as_object_mut() {
                    if obj.get("space_id").map(|x| x.is_null()).unwrap_or(true) {
                        obj.insert("space_id".into(), json!(space_id));
                    }
                }
                v
            })
            .collect()
    };
    let payloads: Vec<Value> = match kind.as_str() {
        "memories" => {
            actor.require(auth::PERM_MEMORIES_WRITE)?;
            if req.documents.is_some() || req.memories.is_none() {
                return Err(ApiError::validation(
                    "kind=memories requires a memories array and no documents",
                ));
            }
            let items = req
                .memories
                .as_ref()
                .map(|items| {
                    items
                        .iter()
                        .map(serde_json::to_value)
                        .collect::<Result<Vec<_>, _>>()
                })
                .transpose()
                .map_err(|e| ApiError::validation(format!("invalid import item: {e}")))?
                .unwrap_or_default();
            inject_space(items)
        }
        "documents" => {
            actor.require(auth::PERM_DOCUMENTS_WRITE)?;
            if req.memories.is_some() || req.documents.is_none() {
                return Err(ApiError::validation(
                    "kind=documents requires a documents array and no memories",
                ));
            }
            let items = req
                .documents
                .as_ref()
                .map(|items| {
                    items
                        .iter()
                        .map(serde_json::to_value)
                        .collect::<Result<Vec<_>, _>>()
                })
                .transpose()
                .map_err(|e| ApiError::validation(format!("invalid import item: {e}")))?
                .unwrap_or_default();
            inject_space(items)
        }
        other => {
            return Err(ApiError::validation(format!(
                "kind must be one of: memories, documents (got {other})"
            )))
        }
    };
    if payloads.is_empty() {
        return Err(ApiError::validation("import items must not be empty"));
    }
    if payloads.len() > MAX_IMPORT_ITEMS {
        return Err(ApiError::validation(format!(
            "import items must not exceed {MAX_IMPORT_ITEMS}"
        )));
    }

    let job_id = new_id();
    let now = OffsetDateTime::now_utc();
    let response = json!({
        "id": job_id,
        "kind": kind,
        "status": "queued",
        "total": payloads.len(),
        "processed": 0,
        "failed": 0,
        "created_at": rfc3339(now),
        "updated_at": rfc3339(now),
    });

    let mut tx = state.pool.begin().await?;
    sqlx::query(
        "INSERT INTO import_jobs (id, tenant_id, user_id, kind, status, total, created_at, updated_at) VALUES ($1,$2,$3,$4,'queued',$5,$6,$6)",
    )
    .bind(job_id)
    .bind(&actor.tenant_id)
    .bind(actor.user_id)
    .bind(&kind)
    .bind(payloads.len() as i32)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    for (idx, payload) in payloads.iter().enumerate() {
        sqlx::query("INSERT INTO import_items (job_id, idx, payload) VALUES ($1,$2,$3)")
            .bind(job_id)
            .bind(idx as i32)
            .bind(payload)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(meta) = &idem {
        idempotency::store_tx(&mut tx, meta, &response).await?;
    }
    tx.commit().await?;

    auth::audit(
        &state.pool,
        &actor.tenant_id,
        &actor.actor_email,
        "import.create",
        Some(&job_id.to_string()),
        json!({"kind": kind, "total": payloads.len(), "user_id": actor.user_id}),
    )
    .await;
    Ok(response)
}

#[derive(Debug, FromRow)]
struct ImportJobRow {
    id: Uuid,
    kind: String,
    status: String,
    total: i32,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
}

pub async fn get_status(state: &AppState, actor: &AuthUser, id: Uuid) -> Result<Value, ApiError> {
    let job: Option<ImportJobRow> = sqlx::query_as(
        "SELECT id, kind, status, total, created_at, updated_at FROM import_jobs WHERE id=$1 AND tenant_id=$2",
    )
    .bind(id)
    .bind(&actor.tenant_id)
    .fetch_optional(&state.pool)
    .await?;
    let job = job.ok_or_else(|| ApiError::not_found("import job not found"))?;
    if job.kind == "memories" {
        actor.require(auth::PERM_MEMORIES_READ)?;
    } else {
        actor.require(auth::PERM_DOCUMENTS_READ)?;
    }
    let counts: (i64, i64, i64) = sqlx::query_as(
        r#"SELECT
             count(*) FILTER (WHERE status='done') AS done,
             count(*) FILTER (WHERE status='error') AS failed,
             count(*) FILTER (WHERE status IN ('pending','running')) AS pending
           FROM import_items WHERE job_id=$1"#,
    )
    .bind(id)
    .fetch_one(&state.pool)
    .await?;
    let status = if counts.2 == 0 {
        if counts.1 > 0 {
            "completed_with_errors"
        } else {
            "completed"
        }
    } else if job.status == "queued" && counts.0 == 0 && counts.1 == 0 {
        "queued"
    } else {
        "running"
    };
    let errors: Vec<(i32, Option<String>)> = sqlx::query_as(
        "SELECT idx, error FROM import_items WHERE job_id=$1 AND status='error' ORDER BY idx ASC LIMIT 50",
    )
    .bind(id)
    .fetch_all(&state.pool)
    .await?;
    let errors_json: Vec<Value> = errors
        .into_iter()
        .map(|(idx, error)| json!({"index": idx, "error": error.unwrap_or_else(|| "error".into())}))
        .collect();
    Ok(json!({
        "id": job.id,
        "kind": job.kind,
        "status": status,
        "total": job.total,
        "processed": counts.0,
        "failed": counts.1,
        "errors": errors_json,
        "created_at": rfc3339(job.created_at),
        "updated_at": rfc3339(job.updated_at),
    }))
}

#[derive(Debug, FromRow)]
struct ClaimedItem {
    item_id: i64,
    job_id: Uuid,
    payload: Value,
    tenant_id: String,
    user_id: Uuid,
    kind: String,
}

async fn mark_item_error(state: &AppState, item_id: i64, err: &str) {
    let _ = sqlx::query(
        "UPDATE import_items SET status='error', error=$1, locked_until=NULL WHERE id=$2",
    )
    .bind(err.chars().take(500).collect::<String>())
    .bind(item_id)
    .execute(&state.pool)
    .await;
}

async fn process_memory_item(
    state: &AppState,
    item: &ClaimedItem,
    actor: &AuthUser,
) -> Result<(), ApiError> {
    let req: CreateMemoryRequest = serde_json::from_value(item.payload.clone())
        .map_err(|e| ApiError::validation(format!("invalid import memory payload: {e}")))?;
    let prepared =
        memories::prepare_memories(state, actor, std::slice::from_ref(&req), None).await?;
    let now = OffsetDateTime::now_utc();
    let rows_preview: Vec<memories::MemoryRow> = prepared
        .iter()
        .map(|p| memories::memory_row_from_prepared(p, actor, now))
        .collect();
    let response = if let Some(row) = rows_preview.first() {
        memories::memory_batch_json(row, now)
    } else {
        json!({})
    };
    let new_ids: Vec<Uuid> = prepared.iter().map(|p| p.id).collect();
    let mut tx = state.pool.begin().await?;
    let (_, old_ids) =
        memories::insert_prepared_memories(state, &mut tx, actor, &prepared, now).await?;
    let mut ids: Vec<String> = new_ids.iter().map(|id| id.to_string()).collect();
    ids.extend(old_ids.iter().map(|id| id.to_string()));
    outbox::enqueue_tx(
        &mut tx,
        &actor.tenant_id,
        "qdrant",
        "memories.upsert",
        json!({"memory_ids": ids}),
    )
    .await?;
    sqlx::query(
        "UPDATE import_items SET status='done', result=$1, error=NULL, locked_until=NULL WHERE id=$2",
    )
    .bind(&response)
    .bind(item.item_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn process_document_item(
    state: &AppState,
    item: &ClaimedItem,
    actor: &AuthUser,
) -> Result<(), ApiError> {
    let req: CreateDocumentRequest = serde_json::from_value(item.payload.clone())
        .map_err(|e| ApiError::validation(format!("invalid import document payload: {e}")))?;
    let now = OffsetDateTime::now_utc();
    let prepared = documents::prepare_document_create(state, actor, &req, None, now).await?;
    let texts: Vec<String> = prepared.chunks.iter().map(|c| c.text.clone()).collect();
    documents::ensure_embedding_available(state, &texts).await?;
    let response = documents::prepared_document_detail(&prepared, now);
    let version_id = prepared.version.id;
    let mut tx = state.pool.begin().await?;
    documents::insert_prepared_documents_tx(&mut tx, std::slice::from_ref(&prepared)).await?;
    documents::enqueue_document_upsert_tx(&mut tx, &actor.tenant_id, &[version_id]).await?;
    sqlx::query(
        "UPDATE import_items SET status='done', result=$1, error=NULL, locked_until=NULL WHERE id=$2",
    )
    .bind(&response)
    .bind(item.item_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn try_lock_item(
    state: &AppState,
    item_id: i64,
) -> Result<Option<PoolConnection<Postgres>>, String> {
    let mut conn = state
        .pool
        .acquire()
        .await
        .map_err(|e| format!("import lock conn: {e}"))?;
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(item_id)
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| format!("import advisory lock: {e}"))?;
    if !locked {
        return Ok(None);
    }
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM import_items WHERE id=$1")
        .bind(item_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| format!("import status check: {e}"))?;
    let active = matches!(status.as_deref(), Some("pending") | Some("running"));
    if !active {
        let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(item_id)
            .execute(&mut *conn)
            .await;
        return Ok(None);
    }
    sqlx::query(
        "UPDATE import_items SET status='running', locked_until=now() + interval '5 minutes' WHERE id=$1",
    )
    .bind(item_id)
    .execute(&mut *conn)
    .await
    .map_err(|e| format!("import mark running: {e}"))?;
    Ok(Some(conn))
}

async fn unlock_item(conn: &mut PoolConnection<Postgres>, item_id: i64) {
    let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(item_id)
        .execute(&mut **conn)
        .await;
}

/// Find pending/running import items and process each under a Postgres
/// advisory lock held on a dedicated connection. A crashed worker's
/// connection closes and releases the lock immediately, so another replica
/// can safely resume unfinished items without duplicate work.
pub async fn process_imports_once(state: &AppState) -> Result<usize, String> {
    if state.is_draining() {
        return Ok(0);
    }
    let items: Vec<ClaimedItem> = sqlx::query_as(
        r#"SELECT i.id AS item_id, i.job_id, i.payload, j.tenant_id, j.user_id, j.kind
           FROM import_items i JOIN import_jobs j ON j.id = i.job_id
           WHERE i.status IN ('pending', 'running')
           ORDER BY i.id ASC
           LIMIT $1"#,
    )
    .bind(IMPORT_CLAIM_BATCH)
    .fetch_all(&state.pool)
    .await
    .map_err(|e| format!("import candidates: {e}"))?;
    if items.is_empty() {
        return Ok(0);
    }
    let mut job_ids: Vec<Uuid> = items.iter().map(|i| i.job_id).collect();
    job_ids.sort();
    job_ids.dedup();
    let mut processed = 0usize;

    for item in &items {
        if state.is_draining() {
            break;
        }
        let Some(mut lock_conn) = try_lock_item(state, item.item_id).await? else {
            continue;
        };
        let actor = import_actor(item.tenant_id.clone(), item.user_id);
        let result = match item.kind.as_str() {
            "memories" => process_memory_item(state, item, &actor).await,
            "documents" => process_document_item(state, item, &actor).await,
            other => Err(ApiError::validation(format!(
                "unknown import kind: {other}"
            ))),
        };
        if let Err(e) = result {
            mark_item_error(state, item.item_id, &e.description()).await;
        }
        unlock_item(&mut lock_conn, item.item_id).await;
        processed += 1;
    }

    let _ = sqlx::query(
        r#"UPDATE import_jobs j
           SET processed = c.done,
               failed = c.err,
               updated_at = now(),
               status = CASE
                 WHEN c.pending = 0 THEN CASE WHEN c.err > 0 THEN 'completed_with_errors' ELSE 'completed' END
                 ELSE 'running'
               END
           FROM (
             SELECT job_id,
                    count(*) FILTER (WHERE status='done') AS done,
                    count(*) FILTER (WHERE status='error') AS err,
                    count(*) FILTER (WHERE status IN ('pending','running')) AS pending
             FROM import_items
             WHERE job_id = ANY($1)
             GROUP BY job_id
           ) c
           WHERE j.id = c.job_id"#,
    )
    .bind(&job_ids)
    .execute(&state.pool)
    .await;

    Ok(processed)
}

pub async fn import_loop(state: Arc<AppState>, mut shutdown: watch::Receiver<bool>) {
    loop {
        if !*shutdown.borrow() {
            if let Err(e) = process_imports_once(&state).await {
                tracing::error!(error = %e, "import worker pass failed");
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() { break; }
            }
        }
    }
}
