use serde_json::{json, Value};
use sqlx::{Postgres, Transaction};
use std::collections::HashSet;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::auth::{audit, AppState, AuthUser};
use crate::cleanup;
use crate::db::safe_sql;
use crate::embed::sparse_bm25;
use crate::error::ApiError;
use crate::idempotency::{self, IdempotencyMeta};
use crate::ids::{new_id, rfc3339};
use crate::models::{parse_time_field, CreateMemoryRequest, MEMORY_KINDS};
use crate::outbox;
use crate::spaces;
use crate::vectors::{self, PointInput, FAR_FUTURE_TS};

pub const MAX_MEMORY_BATCH: usize = 100;

pub const MEMORY_COLS: &str = "id, tenant_id, user_id, space_id, kind, text, subject_id, predicate, object_id, subject_label, object_label, valid_from, valid_to, created_at, supersedes_id, superseded_by, source";

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MemoryRow {
    pub id: Uuid,
    pub tenant_id: String,
    pub user_id: String,
    pub space_id: Uuid,
    pub kind: String,
    pub text: String,
    pub subject_id: Option<Uuid>,
    pub predicate: Option<String>,
    pub object_id: Option<Uuid>,
    pub subject_label: Option<String>,
    pub object_label: Option<String>,
    pub valid_from: OffsetDateTime,
    pub valid_to: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
    pub supersedes_id: Option<Uuid>,
    pub superseded_by: Option<Uuid>,
    pub source: Option<String>,
}

impl MemoryRow {
    pub fn is_valid_at(&self, at: OffsetDateTime) -> bool {
        self.valid_from <= at && self.valid_to.map(|t| at < t).unwrap_or(true)
    }
}

pub fn memory_projection(
    row: &MemoryRow,
    include: &[String],
    as_of: OffsetDateTime,
    default_all: bool,
) -> Value {
    let inc = |f: &str| -> bool {
        if default_all && include.is_empty() {
            true
        } else {
            include.iter().any(|x| x == f)
        }
    };
    let mut obj = serde_json::Map::new();
    obj.insert("id".into(), json!(row.id));
    obj.insert("space_id".into(), json!(row.space_id));
    obj.insert("valid_from".into(), json!(rfc3339(row.valid_from)));
    obj.insert(
        "valid_to".into(),
        match row.valid_to {
            Some(t) => json!(rfc3339(t)),
            None => Value::Null,
        },
    );
    if inc("kind") {
        obj.insert("kind".into(), json!(row.kind));
    }
    if inc("text") {
        obj.insert("text".into(), json!(row.text));
    }
    if inc("valid") {
        obj.insert(
            "valid".into(),
            json!({
                "from": rfc3339(row.valid_from),
                "to": row.valid_to.map(rfc3339),
                "as_of": rfc3339(as_of),
                "is_valid": row.is_valid_at(as_of),
            }),
        );
    }
    if inc("superseded_by") {
        obj.insert("superseded_by".into(), json!(row.superseded_by));
    }
    if inc("source") {
        obj.insert("source".into(), json!(row.source));
    }
    if inc("created_at") {
        obj.insert("created_at".into(), json!(rfc3339(row.created_at)));
    }
    if inc("supersedes") || default_all {
        obj.insert("supersedes_id".into(), json!(row.supersedes_id));
    }
    Value::Object(obj)
}

pub async fn history_for(state: &AppState, row: &MemoryRow) -> Vec<Value> {
    let mut items: Vec<Value> = Vec::new();
    // Walk backwards through supersedes_id.
    let mut cur = row.clone();
    let mut seen = std::collections::HashSet::new();
    seen.insert(cur.id);
    for _ in 0..32 {
        let Some(prev_id) = cur.supersedes_id else {
            break;
        };
        if !seen.insert(prev_id) {
            break;
        }
        match sqlx::query_as::<_, MemoryRow>(safe_sql(format!(
            "SELECT {MEMORY_COLS} FROM memories WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND predicate IS NULL"
        )))
        .bind(prev_id)
        .bind(&row.tenant_id)
        .bind(&row.user_id)
        .fetch_optional(&state.pool)
        .await
        {
            Ok(Some(p)) => cur = p,
            _ => break,
        }
    }
    // cur is oldest; walk forward via superseded_by.
    let mut visited = std::collections::HashSet::new();
    loop {
        if !visited.insert(cur.id) {
            break;
        }
        items.push(json!({
            "id": cur.id,
            "kind": cur.kind,
            "text": cur.text,
            "valid_from": rfc3339(cur.valid_from),
            "valid_to": cur.valid_to.map(rfc3339),
            "created_at": rfc3339(cur.created_at),
            "supersedes_id": cur.supersedes_id,
            "superseded_by": cur.superseded_by,
        }));
        let Some(next_id) = cur.superseded_by else {
            break;
        };
        match sqlx::query_as::<_, MemoryRow>(safe_sql(format!(
            "SELECT {MEMORY_COLS} FROM memories WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND predicate IS NULL"
        )))
        .bind(next_id)
        .bind(&row.tenant_id)
        .bind(&row.user_id)
        .fetch_optional(&state.pool)
        .await
        {
            Ok(Some(n)) => cur = n,
            _ => break,
        }
    }
    items
}

pub fn valid_memory_payload(row: &MemoryRow) -> Value {
    let mut p = serde_json::Map::new();
    p.insert("tenant_id".into(), json!(row.tenant_id));
    p.insert("user_id".into(), json!(row.user_id));
    p.insert("space_id".into(), json!(row.space_id.to_string()));
    p.insert("kind".into(), json!("memory"));
    p.insert("memory_kind".into(), json!(row.kind));
    p.insert("memory_id".into(), json!(row.id));
    p.insert(
        "valid_from_ts".into(),
        json!(row.valid_from.unix_timestamp()),
    );
    p.insert(
        "valid_to_ts".into(),
        json!(row
            .valid_to
            .map(|t| t.unix_timestamp())
            .unwrap_or(FAR_FUTURE_TS)),
    );
    if let Some(pred) = &row.predicate {
        p.insert("predicate".into(), json!(pred));
    }
    if let Some(s) = row.subject_id {
        p.insert("subject_id".into(), json!(s.to_string()));
    }
    if let Some(o) = row.object_id {
        p.insert("object_id".into(), json!(o.to_string()));
    }
    if let Some(src) = &row.source {
        p.insert("source".into(), json!(src));
    }
    Value::Object(p)
}

async fn revert_failed_memory(
    state: &AppState,
    new_id_value: Uuid,
    tenant_id: &str,
    old: Option<(&MemoryRow, Option<OffsetDateTime>)>,
) {
    let mut tx = match state.pool.begin().await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error=%e, "rollback begin failed");
            return;
        }
    };
    let _ = sqlx::query("DELETE FROM memories WHERE id=$1 AND tenant_id=$2")
        .bind(new_id_value)
        .bind(tenant_id)
        .execute(&mut *tx)
        .await;
    if let Some((old_row, old_valid_to)) = old {
        let _ = sqlx::query(
            "UPDATE memories SET valid_to=$1, superseded_by=NULL, expired_at=NULL WHERE id=$2 AND tenant_id=$3",
        )
        .bind(old_valid_to)
        .bind(old_row.id)
        .bind(tenant_id)
        .execute(&mut *tx)
        .await;
    }
    if let Err(e) = tx.commit().await {
        tracing::error!(error=%e, "rollback commit failed");
    }
}

pub async fn create_memory(
    state: &AppState,
    actor: &AuthUser,
    req: &CreateMemoryRequest,
) -> Result<MemoryRow, ApiError> {
    let cfg = &state.config;
    let kind = req
        .kind
        .as_deref()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "fact".to_string());
    if !MEMORY_KINDS.contains(&kind.as_str()) {
        return Err(ApiError::validation(format!(
            "kind must be one of: {}",
            MEMORY_KINDS.join(", ")
        )));
    }
    let valid_from = parse_time_field(req.valid_from.as_deref(), "valid_from")?
        .unwrap_or_else(OffsetDateTime::now_utc);
    let valid_to = parse_time_field(req.valid_to.as_deref(), "valid_to")?;
    if let Some(to) = valid_to {
        if to <= valid_from {
            return Err(ApiError::validation("valid_to must be after valid_from"));
        }
    }
    let source = req
        .source
        .as_deref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(s) = &source {
        if s.chars().count() > 256 {
            return Err(ApiError::validation("source is too long"));
        }
    }

    let text = match &req.text {
        Some(t) => {
            let trimmed = t.trim();
            if trimmed.is_empty() {
                return Err(ApiError::validation("text must not be empty"));
            }
            if trimmed.len() > cfg.max_inline_text_bytes {
                return Err(ApiError::PayloadTooLarge(format!(
                    "text exceeds MAX_INLINE_TEXT_BYTES ({})",
                    cfg.max_inline_text_bytes
                )));
            }
            trimmed.to_string()
        }
        None => return Err(ApiError::validation("text is required")),
    };
    let space_id = spaces::resolve_write_space(state, actor, req.space_id).await?;

    // Embedding failure aborts writes with 503 before durable memory state.
    let mut dense_vecs = state
        .embedder
        .embed_batched(std::slice::from_ref(&text))
        .await
        .map_err(|e| {
            state
                .metrics
                .inc("indexing_failures_total", &[("store", "embedder")]);
            tracing::warn!(error = %e, "embedding failed during memory create");
            ApiError::IndexingUnavailable("embedding service unavailable".into())
        })?;
    let dense = dense_vecs.pop().ok_or_else(|| {
        ApiError::IndexingUnavailable("embedding service returned no vector".into())
    })?;
    if dense.len() != cfg.embedding_dim {
        return Err(ApiError::IndexingUnavailable(
            "embedding dimension mismatch".into(),
        ));
    }
    let sparse = sparse_bm25(&text);

    let old_row: Option<MemoryRow> = if let Some(sup_id) = req.supersedes {
        let old: Option<MemoryRow> = sqlx::query_as(safe_sql(format!(
            "SELECT {MEMORY_COLS} FROM memories WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND predicate IS NULL FOR UPDATE"
        )))
        .bind(sup_id)
        .bind(&actor.tenant_id)
        .bind(actor.user_id.to_string())
        .fetch_optional(&state.pool)
        .await?;
        let old = old.ok_or_else(|| ApiError::not_found("memory to supersede not found"))?;
        if old.superseded_by.is_some() {
            return Err(ApiError::Superseded("memory is already superseded".into()));
        }
        if old.space_id != space_id {
            return Err(ApiError::Conflict(
                "cannot supersede a memory in another space".into(),
            ));
        }
        if valid_from <= old.valid_from {
            return Err(ApiError::validation(
                "valid_from must be after the superseded memory's valid_from",
            ));
        }
        if let Some(old_to) = old.valid_to {
            if valid_from >= old_to {
                return Err(ApiError::Superseded(
                    "memory is already expired at the new valid_from".into(),
                ));
            }
        }
        Some(old)
    } else {
        None
    };

    let id = new_id();
    let content_hash = crate::auth::sha256_bytes(text.as_bytes());
    let agent_id = actor.agent.clone();

    let new_row = {
        let mut tx = state.pool.begin().await?;
        if let Some(old) = &old_row {
            let updated = sqlx::query(
                "UPDATE memories SET valid_to=$1, superseded_by=$2, expired_at=now() WHERE id=$3 AND tenant_id=$4 AND user_id=$5 AND space_id=$6 AND predicate IS NULL AND superseded_by IS NULL",
            )
            .bind(valid_from)
            .bind(id)
            .bind(old.id)
            .bind(&actor.tenant_id)
            .bind(actor.user_id.to_string())
            .bind(space_id)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() == 0 {
                return Err(ApiError::Superseded("memory is already superseded".into()));
            }
        }
        sqlx::query(
            r#"
            INSERT INTO memories
              (id, tenant_id, user_id, space_id, agent_id, kind, text, valid_from, valid_to,
               supersedes_id, source, content_hash, embedding_model)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
            "#,
        )
        .bind(id)
        .bind(&actor.tenant_id)
        .bind(actor.user_id.to_string())
        .bind(space_id)
        .bind(&agent_id)
        .bind(&kind)
        .bind(&text)
        .bind(valid_from)
        .bind(valid_to)
        .bind(req.supersedes)
        .bind(&source)
        .bind(&content_hash)
        .bind(state.embedder.model())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        MemoryRow {
            id,
            tenant_id: actor.tenant_id.clone(),
            user_id: actor.user_id.to_string(),
            space_id,
            kind: kind.clone(),
            text: text.clone(),
            subject_id: None,
            predicate: None,
            object_id: None,
            subject_label: None,
            object_label: None,
            valid_from,
            valid_to,
            created_at: OffsetDateTime::now_utc(),
            supersedes_id: req.supersedes,
            superseded_by: None,
            source: source.clone(),
        }
    };

    let payload = valid_memory_payload(&new_row);
    let point = PointInput {
        id,
        dense,
        sparse,
        payload,
    };
    let old_old_valid_to = old_row.as_ref().and_then(|o| o.valid_to);

    if let Err(e) = vectors::upsert_points(state, std::slice::from_ref(&point)).await {
        revert_failed_memory(
            state,
            id,
            &actor.tenant_id,
            old_row.as_ref().map(|o| (o, old_old_valid_to)),
        )
        .await;
        cleanup::enqueue_qdrant_point(&state.pool, &actor.tenant_id, id).await;
        return Err(e);
    }

    // Truncate the superseded point's validity in Qdrant so validity filters exclude it.
    if let Some(old) = &old_row {
        if let Err(e) = vectors::set_payload(
            state,
            &[old.id],
            json!({"valid_to_ts": valid_from.unix_timestamp()}),
        )
        .await
        {
            let _ = vectors::delete_points(state, &[id]).await;
            revert_failed_memory(state, id, &actor.tenant_id, Some((old, old_old_valid_to))).await;
            // Best-effort restore of the old point payload.
            let restore_to = old_old_valid_to
                .map(|t| t.unix_timestamp())
                .unwrap_or(FAR_FUTURE_TS);
            let _ =
                vectors::set_payload(state, &[old.id], json!({"valid_to_ts": restore_to})).await;
            cleanup::enqueue_qdrant_point(&state.pool, &actor.tenant_id, id).await;
            return Err(e);
        }
    }

    state.metrics.inc("memories_created_total", &[]);
    audit(
        &state.pool,
        &actor.tenant_id,
        &actor.actor_email,
        "memory.create",
        Some(&id.to_string()),
        json!({"kind": kind, "space_id": space_id, "user_id": actor.user_id, "impersonating": actor.impersonating}),
    )
    .await;
    Ok(new_row)
}

pub struct PreparedMemory {
    pub id: Uuid,
    pub space_id: Uuid,
    kind: String,
    text: String,
    valid_from: OffsetDateTime,
    valid_to: Option<OffsetDateTime>,
    supersedes: Option<Uuid>,
    source: Option<String>,
    content_hash: Vec<u8>,
    agent_id: Option<String>,
}

pub fn memory_row_from_prepared(
    p: &PreparedMemory,
    actor: &AuthUser,
    created_at: OffsetDateTime,
) -> MemoryRow {
    MemoryRow {
        id: p.id,
        tenant_id: actor.tenant_id.clone(),
        user_id: actor.user_id.to_string(),
        space_id: p.space_id,
        kind: p.kind.clone(),
        text: p.text.clone(),
        subject_id: None,
        predicate: None,
        object_id: None,
        subject_label: None,
        object_label: None,
        valid_from: p.valid_from,
        valid_to: p.valid_to,
        created_at,
        supersedes_id: p.supersedes,
        superseded_by: None,
        source: p.source.clone(),
    }
}

pub fn memory_batch_json(row: &MemoryRow, as_of: OffsetDateTime) -> Value {
    memory_projection(row, &[], as_of, true)
}

/// Validate all requested memories and embed their texts before any durable
/// state is written. Fails fast with 400/413/503 and no partial writes.
pub async fn prepare_memories(
    state: &AppState,
    actor: &AuthUser,
    reqs: &[CreateMemoryRequest],
    fallback_space: Option<Uuid>,
) -> Result<Vec<PreparedMemory>, ApiError> {
    if reqs.is_empty() {
        return Err(ApiError::validation("memories must not be empty"));
    }
    if reqs.len() > MAX_MEMORY_BATCH {
        return Err(ApiError::validation(format!(
            "memories must not exceed {MAX_MEMORY_BATCH} items"
        )));
    }
    let cfg = &state.config;
    let mut metas = Vec::with_capacity(reqs.len());
    let mut texts = Vec::with_capacity(reqs.len());
    let mut supersede_ids: HashSet<Uuid> = HashSet::new();
    for req in reqs {
        let kind = req
            .kind
            .as_deref()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "fact".to_string());
        if !MEMORY_KINDS.contains(&kind.as_str()) {
            return Err(ApiError::validation(format!(
                "kind must be one of: {}",
                MEMORY_KINDS.join(", ")
            )));
        }
        let valid_from = parse_time_field(req.valid_from.as_deref(), "valid_from")?
            .unwrap_or_else(OffsetDateTime::now_utc);
        let valid_to = parse_time_field(req.valid_to.as_deref(), "valid_to")?;
        if let Some(to) = valid_to {
            if to <= valid_from {
                return Err(ApiError::validation("valid_to must be after valid_from"));
            }
        }
        let source = req
            .source
            .as_deref()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(s) = &source {
            if s.chars().count() > 256 {
                return Err(ApiError::validation("source is too long"));
            }
        }
        if let Some(sup) = req.supersedes {
            if !supersede_ids.insert(sup) {
                return Err(ApiError::validation(
                    "two memories in the batch cannot supersede the same memory",
                ));
            }
        }
        let text = match &req.text {
            Some(t) => {
                let trimmed = t.trim();
                if trimmed.is_empty() {
                    return Err(ApiError::validation("text must not be empty"));
                }
                if trimmed.len() > cfg.max_inline_text_bytes {
                    return Err(ApiError::PayloadTooLarge(format!(
                        "text exceeds MAX_INLINE_TEXT_BYTES ({})",
                        cfg.max_inline_text_bytes
                    )));
                }
                trimmed.to_string()
            }
            None => return Err(ApiError::validation("text is required")),
        };
        let space_id =
            spaces::resolve_item_space(state, actor, req.space_id, fallback_space).await?;
        texts.push(text.clone());
        metas.push((
            kind,
            text,
            valid_from,
            valid_to,
            req.supersedes,
            source,
            space_id,
        ));
    }

    let dense_vecs = state.embedder.embed_batched(&texts).await.map_err(|e| {
        state
            .metrics
            .inc("indexing_failures_total", &[("store", "embedder")]);
        tracing::warn!(error = %e, "embedding failed during memory batch");
        ApiError::IndexingUnavailable("embedding service unavailable".into())
    })?;
    if dense_vecs.len() != metas.len() || dense_vecs.iter().any(|v| v.len() != cfg.embedding_dim) {
        return Err(ApiError::IndexingUnavailable(
            "embedding response shape mismatch".into(),
        ));
    }
    drop(dense_vecs);
    let mut prepared = Vec::with_capacity(metas.len());
    for (kind, text, valid_from, valid_to, supersedes, source, space_id) in metas {
        prepared.push(PreparedMemory {
            id: new_id(),
            space_id,
            kind,
            content_hash: crate::auth::sha256_bytes(text.as_bytes()),
            text,
            valid_from,
            valid_to,
            supersedes,
            source,
            agent_id: actor.agent.clone(),
        });
    }
    Ok(prepared)
}

/// Insert prepared memories inside the caller's transaction, locking and
/// closing superseded rows. Returns the inserted rows and closed superseded IDs.
pub async fn insert_prepared_memories(
    state: &AppState,
    tx: &mut Transaction<'_, Postgres>,
    actor: &AuthUser,
    prepared: &[PreparedMemory],
    now: OffsetDateTime,
) -> Result<(Vec<MemoryRow>, Vec<Uuid>), ApiError> {
    let user_id = actor.user_id.to_string();
    let mut supersede_ids: Vec<Uuid> = prepared.iter().filter_map(|p| p.supersedes).collect();
    supersede_ids.sort();
    supersede_ids.dedup();
    let old_rows: Vec<MemoryRow> = if supersede_ids.is_empty() {
        Vec::new()
    } else {
        let rows: Vec<MemoryRow> = sqlx::query_as(safe_sql(format!(
            "SELECT {MEMORY_COLS} FROM memories WHERE id = ANY($1) AND tenant_id=$2 AND user_id=$3 AND predicate IS NULL ORDER BY id FOR UPDATE"
        )))
        .bind(&supersede_ids)
        .bind(&actor.tenant_id)
        .bind(&user_id)
        .fetch_all(&mut **tx)
        .await?;
        if rows.len() != supersede_ids.len() {
            let found: HashSet<Uuid> = rows.iter().map(|r| r.id).collect();
            let missing: Vec<String> = supersede_ids
                .iter()
                .filter(|id| !found.contains(id))
                .map(|id| id.to_string())
                .collect();
            return Err(ApiError::not_found(format!(
                "memory to supersede not found: {}",
                missing.join(", ")
            )));
        }
        rows
    };
    let old_by_id: std::collections::HashMap<Uuid, &MemoryRow> =
        old_rows.iter().map(|r| (r.id, r)).collect();

    for p in prepared {
        if let Some(old_id) = p.supersedes {
            let Some(old) = old_by_id.get(&old_id) else {
                return Err(ApiError::not_found("memory to supersede not found"));
            };
            if old.superseded_by.is_some() {
                return Err(ApiError::Superseded("memory is already superseded".into()));
            }
            if old.space_id != p.space_id {
                return Err(ApiError::Conflict(
                    "cannot supersede a memory in another space".into(),
                ));
            }
            if p.valid_from <= old.valid_from {
                return Err(ApiError::validation(
                    "valid_from must be after the superseded memory's valid_from",
                ));
            }
            if let Some(old_to) = old.valid_to {
                if p.valid_from >= old_to {
                    return Err(ApiError::Superseded(
                        "memory is already expired at the new valid_from".into(),
                    ));
                }
            }
            let updated = sqlx::query(
                "UPDATE memories SET valid_to=$1, superseded_by=$2, expired_at=now() WHERE id=$3 AND tenant_id=$4 AND user_id=$5 AND space_id=$6 AND predicate IS NULL AND superseded_by IS NULL",
            )
            .bind(p.valid_from)
            .bind(p.id)
            .bind(old.id)
            .bind(&actor.tenant_id)
            .bind(&user_id)
            .bind(p.space_id)
            .execute(&mut **tx)
            .await?;
            if updated.rows_affected() == 0 {
                return Err(ApiError::Superseded("memory is already superseded".into()));
            }
        }
        sqlx::query(
            r#"
            INSERT INTO memories
              (id, tenant_id, user_id, space_id, agent_id, kind, text, valid_from, valid_to,
               supersedes_id, source, content_hash, embedding_model, created_at)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)
            "#,
        )
        .bind(p.id)
        .bind(&actor.tenant_id)
        .bind(&user_id)
        .bind(p.space_id)
        .bind(&p.agent_id)
        .bind(&p.kind)
        .bind(&p.text)
        .bind(p.valid_from)
        .bind(p.valid_to)
        .bind(p.supersedes)
        .bind(&p.source)
        .bind(&p.content_hash)
        .bind(state.embedder.model())
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }
    let rows: Vec<MemoryRow> = prepared
        .iter()
        .map(|p| memory_row_from_prepared(p, actor, now))
        .collect();
    Ok((rows, supersede_ids))
}

async fn enqueue_memory_upsert(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
    new_ids: &[Uuid],
    old_ids: &[Uuid],
) -> Result<(), ApiError> {
    let mut ids: Vec<String> = new_ids.iter().map(|id| id.to_string()).collect();
    ids.extend(old_ids.iter().map(|id| id.to_string()));
    outbox::enqueue_tx(
        tx,
        tenant_id,
        "qdrant",
        "memories.upsert",
        json!({"memory_ids": ids}),
    )
    .await
}

/// Create a bounded batch of text memories atomically. Postgres rows, the
/// idempotency record, and Qdrant outbox entries commit in one transaction.
pub async fn create_memories_batch(
    state: &AppState,
    actor: &AuthUser,
    reqs: &[CreateMemoryRequest],
    batch_space: Option<Uuid>,
    idem: Option<IdempotencyMeta<'_>>,
) -> Result<Value, ApiError> {
    let prepared = prepare_memories(state, actor, reqs, batch_space).await?;
    let now = OffsetDateTime::now_utc();
    let preview: Vec<MemoryRow> = prepared
        .iter()
        .map(|p| memory_row_from_prepared(p, actor, now))
        .collect();
    let items: Vec<Value> = preview.iter().map(|r| memory_batch_json(r, now)).collect();
    let response = json!({"memories": items, "count": items.len()});
    let new_ids: Vec<Uuid> = prepared.iter().map(|p| p.id).collect();

    let mut tx = state.pool.begin().await?;
    let (rows, old_ids) = insert_prepared_memories(state, &mut tx, actor, &prepared, now).await?;
    enqueue_memory_upsert(&mut tx, &actor.tenant_id, &new_ids, &old_ids).await?;
    if let Some(meta) = &idem {
        idempotency::store_tx(&mut tx, meta, &response).await?;
    }
    tx.commit().await?;

    for _ in &rows {
        state.metrics.inc("memories_created_total", &[]);
    }
    audit(
        &state.pool,
        &actor.tenant_id,
        &actor.actor_email,
        "memory.batch_create",
        None,
        json!({"count": rows.len(), "user_id": actor.user_id, "impersonating": actor.impersonating}),
    )
    .await;
    Ok(response)
}

/// Delete a bounded batch of text memories atomically. Qdrant cleanup is
/// enqueued in the same transaction and applied by the cleanup worker.
pub async fn delete_memories_batch(
    state: &AppState,
    actor: &AuthUser,
    ids: &[Uuid],
    batch_id: &str,
    space_filter: Option<Uuid>,
    idem: Option<IdempotencyMeta<'_>>,
) -> Result<Value, ApiError> {
    if ids.is_empty() {
        return Err(ApiError::validation("ids must not be empty"));
    }
    if ids.len() > MAX_MEMORY_BATCH {
        return Err(ApiError::validation(format!(
            "ids must not exceed {MAX_MEMORY_BATCH} items"
        )));
    }
    let mut seen: HashSet<Uuid> = HashSet::new();
    for id in ids {
        if !seen.insert(*id) {
            return Err(ApiError::validation("ids must be unique"));
        }
    }
    let found: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT id FROM memories WHERE id = ANY($1) AND tenant_id=$2 AND user_id=$3 AND ($4::uuid IS NULL OR space_id=$4) AND predicate IS NULL",
    )
    .bind(ids)
    .bind(&actor.tenant_id)
    .bind(actor.user_id.to_string())
    .bind(space_filter)
    .fetch_all(&state.pool)
    .await?;
    if found.len() != ids.len() {
        let present: HashSet<Uuid> = found.iter().map(|(id,)| *id).collect();
        let missing: Vec<String> = ids
            .iter()
            .filter(|id| !present.contains(id))
            .map(|id| id.to_string())
            .collect();
        return Err(ApiError::not_found(format!(
            "memories not found: {}",
            missing.join(", ")
        )));
    }
    let results: Vec<Value> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| json!({"index": i, "id": id, "status": "deleted"}))
        .collect();
    let response = json!({
        "results": results,
        "batch_id": batch_id,
        "deleted": ids.len(),
    });
    let mut tx = state.pool.begin().await?;
    let res = sqlx::query(
        "DELETE FROM memories WHERE id = ANY($1) AND tenant_id=$2 AND user_id=$3 AND ($4::uuid IS NULL OR space_id=$4) AND predicate IS NULL",
    )
    .bind(ids)
    .bind(&actor.tenant_id)
    .bind(actor.user_id.to_string())
    .bind(space_filter)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() != ids.len() as u64 {
        return Err(ApiError::Internal(
            "concurrent memory delete affected unexpected rows".into(),
        ));
    }
    cleanup::enqueue_qdrant_points_tx(&mut tx, &actor.tenant_id, ids).await?;
    if let Some(meta) = &idem {
        idempotency::store_tx(&mut tx, meta, &response).await?;
    }
    tx.commit().await?;

    for _ in ids {
        state.metrics.inc("memories_deleted_total", &[]);
    }
    audit(
        &state.pool,
        &actor.tenant_id,
        &actor.actor_email,
        "memory.batch_delete",
        None,
        json!({"count": ids.len(), "user_id": actor.user_id, "impersonating": actor.impersonating}),
    )
    .await;
    Ok(response)
}

pub struct ListMemoryParams {
    pub kinds: Option<Vec<String>>,
    pub source: Option<String>,
    pub space_id: Option<Uuid>,
    pub as_of: OffsetDateTime,
    pub limit: usize,
    pub offset: usize,
}

pub async fn list_memories(
    state: &AppState,
    actor: &AuthUser,
    p: &ListMemoryParams,
) -> Result<(Vec<MemoryRow>, bool), ApiError> {
    let rows: Vec<MemoryRow> = sqlx::query_as(safe_sql(format!(
        r#"SELECT {MEMORY_COLS} FROM memories
           WHERE tenant_id=$1 AND user_id=$2
             AND predicate IS NULL
             AND ($3::text[] IS NULL OR kind = ANY($3))
             AND ($4::text IS NULL OR source=$4)
             AND ($8::uuid IS NULL OR space_id=$8)
             AND valid_from <= $5 AND (valid_to IS NULL OR valid_to > $5)
           ORDER BY created_at DESC, id DESC
           LIMIT $6 OFFSET $7"#
    )))
    .bind(&actor.tenant_id)
    .bind(actor.user_id.to_string())
    .bind(&p.kinds)
    .bind(&p.source)
    .bind(p.as_of)
    .bind((p.limit + 1) as i64)
    .bind(p.offset as i64)
    .bind(p.space_id)
    .fetch_all(&state.pool)
    .await?;
    let has_more = rows.len() > p.limit;
    let mut rows = rows;
    rows.truncate(p.limit);
    Ok((rows, has_more))
}

#[allow(dead_code)]
pub async fn get_memory_row(
    state: &AppState,
    actor: &AuthUser,
    id: Uuid,
) -> Result<MemoryRow, ApiError> {
    get_memory_row_in_space(state, actor, id, None).await
}

pub async fn get_memory_row_in_space(
    state: &AppState,
    actor: &AuthUser,
    id: Uuid,
    space_filter: Option<Uuid>,
) -> Result<MemoryRow, ApiError> {
    let row: Option<MemoryRow> = sqlx::query_as(safe_sql(format!(
        "SELECT {MEMORY_COLS} FROM memories WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND ($4::uuid IS NULL OR space_id=$4) AND predicate IS NULL"
    )))
    .bind(id)
    .bind(&actor.tenant_id)
    .bind(actor.user_id.to_string())
    .bind(space_filter)
    .fetch_optional(&state.pool)
    .await?;
    row.ok_or_else(|| ApiError::not_found("memory not found"))
}

pub async fn memory_detail_json(
    state: &AppState,
    row: &MemoryRow,
    include: &[String],
    as_of: OffsetDateTime,
) -> Value {
    let mut v = memory_projection(row, include, as_of, true);
    if include.iter().any(|x| x == "history") {
        if let Some(obj) = v.as_object_mut() {
            obj.insert("history".into(), json!(history_for(state, row).await));
        }
    }
    v
}

/// Hard delete a text memory: remove its Qdrant point, then the row. Any
/// external failure restores what was removed and returns 503.
pub async fn delete_memory(
    state: &AppState,
    actor: &AuthUser,
    id: Uuid,
    space_filter: Option<Uuid>,
) -> Result<(), ApiError> {
    let row = get_memory_row_in_space(state, actor, id, space_filter).await?;
    let vectors_map = vectors::retrieve_vectors(state, &[id]).await?;
    let dense = vectors_map.get(&id).cloned();
    let payload = valid_memory_payload(&row);

    vectors::delete_points(state, &[id]).await?;

    let del = sqlx::query(
        "DELETE FROM memories WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND ($4::uuid IS NULL OR space_id=$4) AND predicate IS NULL",
    )
    .bind(id)
    .bind(&actor.tenant_id)
    .bind(actor.user_id.to_string())
    .bind(space_filter)
    .execute(&state.pool)
    .await;
    if let Err(e) = del {
        if let Some(d) = dense {
            let pt = PointInput {
                id,
                dense: d,
                sparse: sparse_bm25(&row.text),
                payload,
            };
            if vectors::upsert_points(state, std::slice::from_ref(&pt))
                .await
                .is_err()
            {
                cleanup::enqueue_qdrant_point(&state.pool, &actor.tenant_id, id).await;
            }
        }
        return Err(ApiError::Internal(format!("delete memory: {e}")));
    }

    state.metrics.inc("memories_deleted_total", &[]);
    audit(
        &state.pool,
        &actor.tenant_id,
        &actor.actor_email,
        "memory.delete",
        Some(&id.to_string()),
        json!({"user_id": actor.user_id, "impersonating": actor.impersonating}),
    )
    .await;
    Ok(())
}

/// Used by tests to validate temporal projection.
#[cfg(test)]
pub fn parse_as_of(raw: Option<&str>) -> Result<OffsetDateTime, ApiError> {
    match raw {
        None => Ok(OffsetDateTime::now_utc()),
        Some(s) => crate::ids::parse_rfc3339(s)
            .ok_or_else(|| ApiError::validation("as_of must be an RFC 3339 timestamp")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::parse_rfc3339;

    fn row() -> MemoryRow {
        MemoryRow {
            id: Uuid::nil(),
            tenant_id: "t".into(),
            user_id: "u".into(),
            space_id: Uuid::nil(),
            kind: "fact".into(),
            text: "hello".into(),
            subject_id: None,
            predicate: None,
            object_id: None,
            subject_label: None,
            object_label: None,
            valid_from: parse_rfc3339("2026-01-01T00:00:00Z").unwrap(),
            valid_to: Some(parse_rfc3339("2026-02-01T00:00:00Z").unwrap()),
            created_at: parse_rfc3339("2026-01-01T00:00:01Z").unwrap(),
            supersedes_id: None,
            superseded_by: None,
            source: Some("test".into()),
        }
    }

    #[test]
    fn half_open_validity_boundaries() {
        let r = row();
        assert!(!r.is_valid_at(parse_rfc3339("2025-12-31T23:59:59Z").unwrap()));
        assert!(r.is_valid_at(parse_rfc3339("2026-01-01T00:00:00Z").unwrap()));
        assert!(r.is_valid_at(parse_rfc3339("2026-01-31T23:59:59Z").unwrap()));
        assert!(!r.is_valid_at(parse_rfc3339("2026-02-01T00:00:00Z").unwrap()));
    }

    #[test]
    fn include_projection_filters_fields() {
        let r = row();
        let inc = vec!["kind".to_string(), "text".to_string()];
        let v = memory_projection(&r, &inc, OffsetDateTime::now_utc(), false);
        assert_eq!(v["id"], json!(Uuid::nil()));
        assert_eq!(v["kind"], "fact");
        assert_eq!(v["text"], "hello");
        assert!(v.get("source").is_none());
        let all = memory_projection(&r, &[], OffsetDateTime::now_utc(), true);
        assert_eq!(all["source"], "test");
        assert!(all.get("valid_from").is_some());
    }

    #[test]
    fn payload_uses_far_future_for_open_validity() {
        let mut r = row();
        r.valid_to = None;
        let p = valid_memory_payload(&r);
        assert_eq!(p["valid_to_ts"], FAR_FUTURE_TS);
        assert_eq!(p["kind"], "memory");
    }

    #[test]
    fn parse_as_of_rejects_garbage() {
        assert!(parse_as_of(Some("not-a-date")).is_err());
        assert!(parse_as_of(None).is_ok());
    }
}
