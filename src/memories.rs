use serde_json::{json, Value};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::auth::{audit, AppState, AuthUser};
use crate::cleanup;
use crate::db::safe_sql;
use crate::embed::sparse_bm25;
use crate::entity::{canonical_predicate, derive_triple_text, resolve_entity};
use crate::error::ApiError;
use crate::graph::{self, MemoryGraphInput};
use crate::ids::{new_id, rfc3339};
use crate::models::{parse_time_field, CreateMemoryRequest, MEMORY_GET_INCLUDES, MEMORY_KINDS};
use crate::vectors::{self, PointInput, FAR_FUTURE_TS};

pub const MEMORY_COLS: &str = "id, tenant_id, user_id, kind, text, subject_id, predicate, object_id, subject_label, object_label, valid_from, valid_to, created_at, supersedes_id, superseded_by, source";

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MemoryRow {
    pub id: Uuid,
    pub tenant_id: String,
    pub user_id: String,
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
    pub fn triple_json(&self) -> Option<Value> {
        match (&self.subject_label, &self.predicate, &self.object_label) {
            (Some(s), Some(p), Some(o)) => Some(json!({
                "subject": s,
                "predicate": p,
                "object": o,
                "subject_id": self.subject_id,
                "object_id": self.object_id,
            })),
            _ => None,
        }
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
    if inc("triple") {
        obj.insert("triple".into(), row.triple_json().unwrap_or(Value::Null));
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
    let sql = format!(
        "SELECT {MEMORY_COLS} FROM memories WHERE tenant_id=$1 AND user_id=$2 AND (id=$3 OR id=$4) LIMIT 2"
    );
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
            "SELECT {MEMORY_COLS} FROM memories WHERE id=$1 AND tenant_id=$2 AND user_id=$3"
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
            "SELECT {MEMORY_COLS} FROM memories WHERE id=$1 AND tenant_id=$2 AND user_id=$3"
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
    let _ = sql;
    items
}

pub fn valid_memory_payload(row: &MemoryRow) -> Value {
    let mut p = serde_json::Map::new();
    p.insert("tenant_id".into(), json!(row.tenant_id));
    p.insert("user_id".into(), json!(row.user_id));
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

    if req.text.is_some() == req.triple.is_some() {
        return Err(ApiError::validation(
            "provide exactly one of text or triple",
        ));
    }

    let mut resolved: Option<(
        crate::entity::ResolvedEntity,
        String,
        crate::entity::ResolvedEntity,
    )> = None;
    let text = if let Some(t) = &req.text {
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
    } else {
        let triple = match &req.triple {
            Some(t) => t,
            None => return Err(ApiError::validation("triple is required")),
        };
        let pred = canonical_predicate(&state.pool, &triple.predicate).await?;
        let subj = resolve_entity(&state.pool, &actor.tenant_id, &triple.subject, true)
            .await?
            .ok_or_else(|| ApiError::validation("subject is required"))?;
        let obj = resolve_entity(&state.pool, &actor.tenant_id, &triple.object, true)
            .await?
            .ok_or_else(|| ApiError::validation("object is required"))?;
        let derived = derive_triple_text(&subj.display_name, &pred, &obj.display_name);
        if derived.len() > cfg.max_inline_text_bytes {
            return Err(ApiError::PayloadTooLarge(format!(
                "derived text exceeds MAX_INLINE_TEXT_BYTES ({})",
                cfg.max_inline_text_bytes
            )));
        }
        resolved = Some((subj, pred, obj));
        derived
    };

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
            "SELECT {MEMORY_COLS} FROM memories WHERE id=$1 AND tenant_id=$2 AND user_id=$3 FOR UPDATE"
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
                "UPDATE memories SET valid_to=$1, superseded_by=$2, expired_at=now() WHERE id=$3 AND tenant_id=$4 AND user_id=$5 AND superseded_by IS NULL",
            )
            .bind(valid_from)
            .bind(id)
            .bind(old.id)
            .bind(&actor.tenant_id)
            .bind(actor.user_id.to_string())
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() == 0 {
                return Err(ApiError::Superseded("memory is already superseded".into()));
            }
        }
        sqlx::query(
            r#"
            INSERT INTO memories
              (id, tenant_id, user_id, agent_id, kind, text, subject_id, predicate, object_id,
               subject_label, object_label, valid_from, valid_to, supersedes_id, source,
               content_hash, embedding_model)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17)
            "#,
        )
        .bind(id)
        .bind(&actor.tenant_id)
        .bind(actor.user_id.to_string())
        .bind(&agent_id)
        .bind(&kind)
        .bind(&text)
        .bind(resolved.as_ref().map(|r| r.0.id))
        .bind(resolved.as_ref().map(|r| r.1.clone()))
        .bind(resolved.as_ref().map(|r| r.2.id))
        .bind(resolved.as_ref().map(|r| r.0.display_name.clone()))
        .bind(resolved.as_ref().map(|r| r.2.display_name.clone()))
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
            kind: kind.clone(),
            text: text.clone(),
            subject_id: resolved.as_ref().map(|r| r.0.id),
            predicate: resolved.as_ref().map(|r| r.1.clone()),
            object_id: resolved.as_ref().map(|r| r.2.id),
            subject_label: resolved.as_ref().map(|r| r.0.display_name.clone()),
            object_label: resolved.as_ref().map(|r| r.2.display_name.clone()),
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

    if let Some((subj, pred, obj)) = &resolved {
        let graph_input = MemoryGraphInput {
            tenant_id: &actor.tenant_id,
            user_id: &actor.user_id.to_string(),
            memory_id: id,
            kind: &kind,
            predicate: pred,
            source: source.as_deref(),
            valid_from,
            valid_to,
            subject_id: subj.id,
            subject_name: &subj.display_name,
            subject_canonical: &subj.canonical_name,
            subject_type: "entity",
            object_id: obj.id,
            object_name: &obj.display_name,
            object_canonical: &obj.canonical_name,
            object_type: "entity",
        };
        let uid_str = actor.user_id.to_string();
        let graph_input = MemoryGraphInput {
            user_id: &uid_str,
            ..graph_input
        };
        if let Err(e) = graph::upsert_memory(state, &graph_input).await {
            let _ = vectors::delete_points(state, &[id]).await;
            revert_failed_memory(
                state,
                id,
                &actor.tenant_id,
                old_row.as_ref().map(|o| (o, old_old_valid_to)),
            )
            .await;
            cleanup::enqueue_qdrant_point(&state.pool, &actor.tenant_id, id).await;
            cleanup::enqueue_dgraph_memory(&state.pool, &actor.tenant_id, id).await;
            return Err(e);
        }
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
            if let Some((subj, pred, obj)) = &resolved {
                let uid_str = actor.user_id.to_string();
                let gi = MemoryGraphInput {
                    tenant_id: &actor.tenant_id,
                    user_id: &uid_str,
                    memory_id: id,
                    kind: &kind,
                    predicate: pred,
                    source: source.as_deref(),
                    valid_from,
                    valid_to,
                    subject_id: subj.id,
                    subject_name: &subj.display_name,
                    subject_canonical: &subj.canonical_name,
                    subject_type: "entity",
                    object_id: obj.id,
                    object_name: &obj.display_name,
                    object_canonical: &obj.canonical_name,
                    object_type: "entity",
                };
                let _ = graph::delete_memory(state, &actor.tenant_id, id).await;
                let _ = gi;
            }
            revert_failed_memory(state, id, &actor.tenant_id, Some((old, old_old_valid_to))).await;
            // Best-effort restore of the old point payload.
            let restore_to = old_old_valid_to
                .map(|t| t.unix_timestamp())
                .unwrap_or(FAR_FUTURE_TS);
            let _ =
                vectors::set_payload(state, &[old.id], json!({"valid_to_ts": restore_to})).await;
            cleanup::enqueue_qdrant_point(&state.pool, &actor.tenant_id, id).await;
            cleanup::enqueue_dgraph_memory(&state.pool, &actor.tenant_id, id).await;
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
        json!({"kind": kind, "user_id": actor.user_id, "impersonating": actor.impersonating}),
    )
    .await;
    Ok(new_row)
}

pub struct ListMemoryParams {
    pub kinds: Option<Vec<String>>,
    pub predicate: Option<String>,
    pub entity_id: Option<Uuid>,
    pub source: Option<String>,
    pub as_of: OffsetDateTime,
    pub limit: usize,
    pub offset: usize,
}

pub async fn list_memories(
    state: &AppState,
    actor: &AuthUser,
    p: &ListMemoryParams,
) -> Result<(Vec<MemoryRow>, bool), ApiError> {
    let entity_impossible = p.entity_id.is_none() && p.source.is_some() && false;
    let _ = entity_impossible;
    let rows: Vec<MemoryRow> = sqlx::query_as(safe_sql(format!(
        r#"SELECT {MEMORY_COLS} FROM memories
           WHERE tenant_id=$1 AND user_id=$2
             AND ($3::text[] IS NULL OR kind = ANY($3))
             AND ($4::text IS NULL OR predicate=$4)
             AND ($5::uuid IS NULL OR subject_id=$5 OR object_id=$5)
             AND ($6::text IS NULL OR source=$6)
             AND valid_from <= $7 AND (valid_to IS NULL OR valid_to > $7)
           ORDER BY created_at DESC, id DESC
           LIMIT $8 OFFSET $9"#
    )))
    .bind(&actor.tenant_id)
    .bind(actor.user_id.to_string())
    .bind(&p.kinds)
    .bind(&p.predicate)
    .bind(p.entity_id)
    .bind(&p.source)
    .bind(p.as_of)
    .bind((p.limit + 1) as i64)
    .bind(p.offset as i64)
    .fetch_all(&state.pool)
    .await?;
    let has_more = rows.len() > p.limit;
    let mut rows = rows;
    rows.truncate(p.limit);
    Ok((rows, has_more))
}

pub async fn get_memory_row(
    state: &AppState,
    actor: &AuthUser,
    id: Uuid,
) -> Result<MemoryRow, ApiError> {
    let row: Option<MemoryRow> = sqlx::query_as(safe_sql(format!(
        "SELECT {MEMORY_COLS} FROM memories WHERE id=$1 AND tenant_id=$2 AND user_id=$3"
    )))
    .bind(id)
    .bind(&actor.tenant_id)
    .bind(actor.user_id.to_string())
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
    let _ = MEMORY_GET_INCLUDES;
    v
}

/// Hard delete a memory: remove Qdrant point, Dgraph node, then the row. Any
/// external failure restores what was removed and returns 503.
pub async fn delete_memory(state: &AppState, actor: &AuthUser, id: Uuid) -> Result<(), ApiError> {
    let row = get_memory_row(state, actor, id).await?;
    let vectors_map = vectors::retrieve_vectors(state, &[id]).await?;
    let dense = vectors_map.get(&id).cloned();
    let payload = valid_memory_payload(&row);

    vectors::delete_points(state, &[id]).await?;

    let mut dgraph_deleted = false;
    if row.subject_id.is_some() && row.predicate.is_some() && row.object_id.is_some() {
        if let Err(e) = graph::delete_memory(state, &actor.tenant_id, id).await {
            // Restore the vector point so the memory remains searchable.
            if let Some(d) = dense {
                let pt = PointInput {
                    id,
                    dense: d,
                    sparse: sparse_bm25(&row.text),
                    payload,
                };
                let _ = vectors::upsert_points(state, std::slice::from_ref(&pt)).await;
            } else if let Ok(mut v) = state
                .embedder
                .embed_batched(std::slice::from_ref(&row.text))
                .await
            {
                if let Some(d) = v.pop() {
                    let pt = PointInput {
                        id,
                        dense: d,
                        sparse: sparse_bm25(&row.text),
                        payload,
                    };
                    let _ = vectors::upsert_points(state, std::slice::from_ref(&pt)).await;
                }
            }
            return Err(e);
        }
        dgraph_deleted = true;
    }

    let del = sqlx::query("DELETE FROM memories WHERE id=$1 AND tenant_id=$2 AND user_id=$3")
        .bind(id)
        .bind(&actor.tenant_id)
        .bind(actor.user_id.to_string())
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
        if dgraph_deleted {
            let _ = graph::delete_memory(state, &actor.tenant_id, id).await;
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
