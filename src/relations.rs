use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::auth::{self, AppState, AuthUser};
use crate::cleanup;
use crate::db::safe_sql;
use crate::embed::{sparse_bm25, SparseVec};
use crate::entity::{self, ResolvedEntity};
use crate::error::ApiError;
use crate::graph::{self, MemoryGraphInput};
use crate::ids::{new_id, rfc3339};
use crate::memories::{self, MemoryRow, MEMORY_COLS};
use crate::models::{parse_time_field, CreateRelationRequest, EntityRef, TraverseRequest};
use crate::spaces;
use crate::vectors::{self, PointInput, FAR_FUTURE_TS};

pub const MAX_RELATION_BATCH: usize = 100;
pub const RELATION_KIND: &str = "fact";

/// Resolve an entity reference (name or id) for writes (creating by name) or
/// reads (requiring an existing entity). Missing entities are 404.
pub async fn resolve_entity_ref(
    state: &AppState,
    tenant_id: &str,
    r: &EntityRef,
    allow_create: bool,
) -> Result<ResolvedEntity, ApiError> {
    match r {
        EntityRef::ByName(name) => {
            if let Ok(id) = Uuid::parse_str(name.trim()) {
                return lookup_entity_by_id(state, tenant_id, id).await;
            }
            entity::resolve_entity(&state.pool, tenant_id, name, allow_create)
                .await?
                .ok_or_else(|| ApiError::not_found("entity not found"))
        }
        EntityRef::ById(idref) => lookup_entity_by_id(state, tenant_id, idref.id).await,
    }
}

async fn lookup_entity_by_id(
    state: &AppState,
    tenant_id: &str,
    id: Uuid,
) -> Result<ResolvedEntity, ApiError> {
    #[derive(sqlx::FromRow)]
    struct Row {
        id: Uuid,
        display_name: String,
        canonical_name: String,
    }
    let row: Option<Row> = sqlx::query_as(
        "SELECT id, display_name, canonical_name FROM entities WHERE id=$1 AND tenant_id=$2",
    )
    .bind(id)
    .bind(tenant_id)
    .fetch_optional(&state.pool)
    .await?;
    let row = row.ok_or_else(|| ApiError::not_found("entity not found"))?;
    Ok(ResolvedEntity {
        id: row.id,
        display_name: row.display_name,
        canonical_name: row.canonical_name.clone(),
        normalized: row.canonical_name,
    })
}

struct PreparedRelation {
    id: Uuid,
    space_id: Uuid,
    subject: ResolvedEntity,
    predicate: String,
    object: ResolvedEntity,
    text: String,
    valid_from: OffsetDateTime,
    valid_to: Option<OffsetDateTime>,
    supersedes: Option<Uuid>,
    source: Option<String>,
    content_hash: Vec<u8>,
    sparse: SparseVec,
}

async fn prepare_relation(
    state: &AppState,
    actor: &AuthUser,
    req: &CreateRelationRequest,
    fallback_space: Option<Uuid>,
) -> Result<PreparedRelation, ApiError> {
    let cfg = &state.config;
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
    let predicate = entity::canonical_predicate(&state.pool, &req.predicate).await?;
    let subject = resolve_entity_ref(state, &actor.tenant_id, &req.subject, true).await?;
    let object = resolve_entity_ref(state, &actor.tenant_id, &req.object, true).await?;
    let text = entity::derive_triple_text(&subject.display_name, &predicate, &object.display_name);
    if text.len() > cfg.max_inline_text_bytes {
        return Err(ApiError::PayloadTooLarge(format!(
            "derived text exceeds MAX_INLINE_TEXT_BYTES ({})",
            cfg.max_inline_text_bytes
        )));
    }
    let id = new_id();
    let space_id = spaces::resolve_item_space(state, actor, req.space_id, fallback_space).await?;
    let content_hash = auth::sha256_bytes(text.as_bytes());
    let sparse = sparse_bm25(&text);
    Ok(PreparedRelation {
        id,
        space_id,
        subject,
        predicate,
        object,
        text,
        valid_from,
        valid_to,
        supersedes: req.supersedes,
        source,
        content_hash,
        sparse,
    })
}

pub fn relation_json(row: &MemoryRow, as_of: OffsetDateTime) -> Value {
    json!({
        "id": row.id,
        "space_id": row.space_id,
        "subject": {"id": row.subject_id, "name": row.subject_label},
        "predicate": row.predicate,
        "object": {"id": row.object_id, "name": row.object_label},
        "valid_from": rfc3339(row.valid_from),
        "valid_to": row.valid_to.map(rfc3339),
        "valid": {
            "from": rfc3339(row.valid_from),
            "to": row.valid_to.map(rfc3339),
            "as_of": rfc3339(as_of),
            "is_valid": row.is_valid_at(as_of),
        },
        "supersedes_id": row.supersedes_id,
        "superseded_by": row.superseded_by,
        "source": row.source,
        "created_at": rfc3339(row.created_at),
    })
}

fn relation_point(row: &MemoryRow, dense: Vec<f32>, sparse: SparseVec) -> PointInput {
    PointInput {
        id: row.id,
        dense,
        sparse,
        payload: memories::valid_memory_payload(row),
    }
}

fn graph_input<'a>(
    row: &'a MemoryRow,
    prepared: &'a PreparedRelation,
    tenant_id: &'a str,
    user_id: &'a str,
) -> MemoryGraphInput<'a> {
    MemoryGraphInput {
        tenant_id,
        user_id,
        space_id: row.space_id,
        memory_id: row.id,
        kind: RELATION_KIND,
        predicate: &prepared.predicate,
        source: prepared.source.as_deref(),
        valid_from: row.valid_from,
        valid_to: row.valid_to,
        subject_id: prepared.subject.id,
        subject_name: &prepared.subject.display_name,
        subject_canonical: &prepared.subject.canonical_name,
        subject_type: "entity",
        object_id: prepared.object.id,
        object_name: &prepared.object.display_name,
        object_canonical: &prepared.object.canonical_name,
        object_type: "entity",
    }
}

async fn revert_relations(
    state: &AppState,
    tenant_id: &str,
    inserted: &[Uuid],
    old_rows: &[MemoryRow],
) {
    let mut tx = match state.pool.begin().await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error = %e, "relation rollback begin failed");
            return;
        }
    };
    let _ = sqlx::query(
        "DELETE FROM memories WHERE id = ANY($1) AND tenant_id=$2 AND predicate IS NOT NULL",
    )
    .bind(inserted)
    .bind(tenant_id)
    .execute(&mut *tx)
    .await;
    for old in old_rows {
        let _ = sqlx::query(
            "UPDATE memories SET valid_to=$1, superseded_by=NULL, expired_at=NULL WHERE id=$2 AND tenant_id=$3",
        )
        .bind(old.valid_to)
        .bind(old.id)
        .bind(tenant_id)
        .execute(&mut *tx)
        .await;
    }
    if let Err(e) = tx.commit().await {
        tracing::error!(error = %e, "relation rollback commit failed");
    }
}

async fn restore_old_payloads(state: &AppState, old_rows: &[MemoryRow]) {
    for old in old_rows {
        let restore_to = old
            .valid_to
            .map(|t| t.unix_timestamp())
            .unwrap_or(FAR_FUTURE_TS);
        let _ = vectors::set_payload(state, &[old.id], json!({"valid_to_ts": restore_to})).await;
    }
}

async fn fetch_entity_for_graph(
    state: &AppState,
    tenant_id: &str,
    id: Uuid,
) -> Option<(String, String, String)> {
    #[derive(sqlx::FromRow)]
    struct Row {
        display_name: String,
        canonical_name: String,
        entity_type: String,
    }
    sqlx::query_as::<_, Row>(
        "SELECT display_name, canonical_name, type AS entity_type FROM entities WHERE id=$1 AND tenant_id=$2",
    )
    .bind(id)
    .bind(tenant_id)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten()
    .map(|r| (r.display_name, r.canonical_name, r.entity_type))
}

async fn reindex_relation_graph(state: &AppState, row: &MemoryRow) -> Result<(), ApiError> {
    let (Some(subject_id), Some(object_id), Some(predicate)) =
        (row.subject_id, row.object_id, row.predicate.as_deref())
    else {
        return Ok(());
    };
    let Some((sub_name, sub_canon, sub_type)) =
        fetch_entity_for_graph(state, &row.tenant_id, subject_id).await
    else {
        return Ok(());
    };
    let Some((obj_name, obj_canon, obj_type)) =
        fetch_entity_for_graph(state, &row.tenant_id, object_id).await
    else {
        return Ok(());
    };
    graph::upsert_memory(
        state,
        &MemoryGraphInput {
            tenant_id: &row.tenant_id,
            user_id: &row.user_id,
            space_id: row.space_id,
            memory_id: row.id,
            kind: &row.kind,
            predicate,
            source: row.source.as_deref(),
            valid_from: row.valid_from,
            valid_to: row.valid_to,
            subject_id,
            subject_name: &sub_name,
            subject_canonical: &sub_canon,
            subject_type: &sub_type,
            object_id,
            object_name: &obj_name,
            object_canonical: &obj_canon,
            object_type: &obj_type,
        },
    )
    .await
}

/// Create one or more relations atomically. Postgres is the commit point; the
/// Qdrant points and Dgraph nodes are written synchronously and rolled back on
/// failure, with cleanup jobs enqueued for any external leftovers.
pub async fn create_relations(
    state: &AppState,
    actor: &AuthUser,
    reqs: &[CreateRelationRequest],
    batch_space: Option<Uuid>,
) -> Result<Vec<MemoryRow>, ApiError> {
    if reqs.is_empty() {
        return Err(ApiError::validation("relations must not be empty"));
    }
    if reqs.len() > MAX_RELATION_BATCH {
        return Err(ApiError::validation(format!(
            "relations must not exceed {MAX_RELATION_BATCH} items"
        )));
    }
    let mut prepared = Vec::with_capacity(reqs.len());
    for r in reqs {
        prepared.push(prepare_relation(state, actor, r, batch_space).await?);
    }
    let mut supersede_ids: HashSet<Uuid> = HashSet::new();
    for p in &prepared {
        if let Some(s) = p.supersedes {
            if !supersede_ids.insert(s) {
                return Err(ApiError::validation(
                    "two relations in the batch cannot supersede the same relation",
                ));
            }
        }
    }

    let texts: Vec<String> = prepared.iter().map(|p| p.text.clone()).collect();
    let dense_vecs = state.embedder.embed_batched(&texts).await.map_err(|e| {
        state
            .metrics
            .inc("indexing_failures_total", &[("store", "embedder")]);
        tracing::warn!(error = %e, "embedding failed during relation create");
        ApiError::IndexingUnavailable("embedding service unavailable".into())
    })?;
    if dense_vecs.len() != prepared.len()
        || dense_vecs
            .iter()
            .any(|v| v.len() != state.config.embedding_dim)
    {
        return Err(ApiError::IndexingUnavailable(
            "embedding response shape mismatch".into(),
        ));
    }

    let user_id = actor.user_id.to_string();
    let now = OffsetDateTime::now_utc();
    let old_rows: Vec<MemoryRow>;

    {
        let mut tx = state.pool.begin().await?;
        let old_map: HashMap<Uuid, MemoryRow> = if supersede_ids.is_empty() {
            HashMap::new()
        } else {
            let mut ids: Vec<Uuid> = supersede_ids.iter().copied().collect();
            ids.sort();
            let rows: Vec<MemoryRow> = sqlx::query_as(safe_sql(format!(
                "SELECT {MEMORY_COLS} FROM memories WHERE id = ANY($1) AND tenant_id=$2 AND user_id=$3 AND predicate IS NOT NULL ORDER BY id FOR UPDATE"
            )))
            .bind(&ids)
            .bind(&actor.tenant_id)
            .bind(&user_id)
            .fetch_all(&mut *tx)
            .await?;
            if rows.len() != ids.len() {
                let found: HashSet<Uuid> = rows.iter().map(|r| r.id).collect();
                let missing: Vec<String> = ids
                    .iter()
                    .filter(|id| !found.contains(id))
                    .map(|id| id.to_string())
                    .collect();
                return Err(ApiError::not_found(format!(
                    "relation to supersede not found: {}",
                    missing.join(", ")
                )));
            }
            rows.into_iter().map(|r| (r.id, r)).collect()
        };

        for p in &prepared {
            if let Some(old_id) = p.supersedes {
                let Some(old) = old_map.get(&old_id) else {
                    return Err(ApiError::not_found("relation to supersede not found"));
                };
                if old.superseded_by.is_some() {
                    return Err(ApiError::Superseded(
                        "relation is already superseded".into(),
                    ));
                }
                if old.space_id != p.space_id {
                    return Err(ApiError::Conflict(
                        "cannot supersede a relation in another space".into(),
                    ));
                }
                if p.valid_from <= old.valid_from {
                    return Err(ApiError::validation(
                        "valid_from must be after the superseded relation's valid_from",
                    ));
                }
                if let Some(old_to) = old.valid_to {
                    if p.valid_from >= old_to {
                        return Err(ApiError::Superseded(
                            "relation is already expired at the new valid_from".into(),
                        ));
                    }
                }
                let updated = sqlx::query(
                    "UPDATE memories SET valid_to=$1, superseded_by=$2, expired_at=now() WHERE id=$3 AND tenant_id=$4 AND user_id=$5 AND space_id=$6 AND predicate IS NOT NULL AND superseded_by IS NULL",
                )
                .bind(p.valid_from)
                .bind(p.id)
                .bind(old.id)
                .bind(&actor.tenant_id)
                .bind(&user_id)
                .bind(p.space_id)
                .execute(&mut *tx)
                .await?;
                if updated.rows_affected() == 0 {
                    return Err(ApiError::Superseded(
                        "relation is already superseded".into(),
                    ));
                }
            }
            sqlx::query(
                r#"
                INSERT INTO memories
                  (id, tenant_id, user_id, space_id, agent_id, kind, text, subject_id, predicate, object_id,
                   subject_label, object_label, valid_from, valid_to, supersedes_id, source,
                   content_hash, embedding_model, created_at)
                VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19)
                "#,
            )
            .bind(p.id)
            .bind(&actor.tenant_id)
            .bind(&user_id)
            .bind(p.space_id)
            .bind(&actor.agent)
            .bind(RELATION_KIND)
            .bind(&p.text)
            .bind(p.subject.id)
            .bind(&p.predicate)
            .bind(p.object.id)
            .bind(&p.subject.display_name)
            .bind(&p.object.display_name)
            .bind(p.valid_from)
            .bind(p.valid_to)
            .bind(p.supersedes)
            .bind(&p.source)
            .bind(&p.content_hash)
            .bind(state.embedder.model())
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        let mut olds: Vec<MemoryRow> = old_map.into_values().collect();
        olds.sort_by_key(|r| r.id);
        old_rows = olds;
    }

    let rows: Vec<MemoryRow> = prepared
        .iter()
        .map(|p| MemoryRow {
            id: p.id,
            tenant_id: actor.tenant_id.clone(),
            user_id: user_id.clone(),
            space_id: p.space_id,
            kind: RELATION_KIND.to_string(),
            text: p.text.clone(),
            subject_id: Some(p.subject.id),
            predicate: Some(p.predicate.clone()),
            object_id: Some(p.object.id),
            subject_label: Some(p.subject.display_name.clone()),
            object_label: Some(p.object.display_name.clone()),
            valid_from: p.valid_from,
            valid_to: p.valid_to,
            created_at: now,
            supersedes_id: p.supersedes,
            superseded_by: None,
            source: p.source.clone(),
        })
        .collect();
    let new_ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    let points: Vec<PointInput> = rows
        .iter()
        .zip(prepared.iter())
        .zip(dense_vecs)
        .map(|((row, p), dense)| relation_point(row, dense, p.sparse.clone()))
        .collect();

    if let Err(e) = vectors::upsert_points(state, &points).await {
        revert_relations(state, &actor.tenant_id, &new_ids, &old_rows).await;
        for id in &new_ids {
            cleanup::enqueue_qdrant_point(&state.pool, &actor.tenant_id, *id).await;
        }
        return Err(e);
    }

    // Truncate superseded relations' Qdrant validity so they stop matching as_of now.
    for old in &old_rows {
        let Some(p) = prepared.iter().find(|p| p.supersedes == Some(old.id)) else {
            continue;
        };
        if let Err(e) = vectors::set_payload(
            state,
            &[old.id],
            json!({"valid_to_ts": p.valid_from.unix_timestamp()}),
        )
        .await
        {
            let _ = vectors::delete_points(state, &new_ids).await;
            revert_relations(state, &actor.tenant_id, &new_ids, &old_rows).await;
            restore_old_payloads(state, &old_rows).await;
            for id in &new_ids {
                cleanup::enqueue_qdrant_point(&state.pool, &actor.tenant_id, *id).await;
            }
            return Err(e);
        }
    }

    let mut graph_written: Vec<Uuid> = Vec::new();
    for (row, p) in rows.iter().zip(prepared.iter()) {
        let gi = graph_input(row, p, &actor.tenant_id, &user_id);
        if let Err(e) = graph::upsert_memory(state, &gi).await {
            let _ = vectors::delete_points(state, &new_ids).await;
            for mid in &graph_written {
                let _ = graph::delete_memory(state, &actor.tenant_id, *mid).await;
            }
            revert_relations(state, &actor.tenant_id, &new_ids, &old_rows).await;
            restore_old_payloads(state, &old_rows).await;
            for id in &new_ids {
                cleanup::enqueue_qdrant_point(&state.pool, &actor.tenant_id, *id).await;
            }
            for mid in &graph_written {
                cleanup::enqueue_dgraph_memory(&state.pool, &actor.tenant_id, *mid).await;
            }
            return Err(e);
        }
        graph_written.push(row.id);
    }

    for _ in &rows {
        state.metrics.inc("memories_created_total", &[]);
    }
    auth::audit(
        &state.pool,
        &actor.tenant_id,
        &actor.actor_email,
        "relation.create",
        None,
        json!({"count": rows.len(), "user_id": actor.user_id, "impersonating": actor.impersonating}),
    )
    .await;
    Ok(rows)
}

pub struct ListRelationsParams {
    pub subject_id: Option<Uuid>,
    pub object_id: Option<Uuid>,
    pub predicate: Option<String>,
    pub source: Option<String>,
    pub space_id: Option<Uuid>,
    pub as_of: OffsetDateTime,
    pub limit: usize,
    pub offset: usize,
}

pub async fn list_relations(
    state: &AppState,
    actor: &AuthUser,
    p: &ListRelationsParams,
) -> Result<(Vec<MemoryRow>, bool), ApiError> {
    let rows: Vec<MemoryRow> = sqlx::query_as(safe_sql(format!(
        r#"SELECT {MEMORY_COLS} FROM memories
           WHERE tenant_id=$1 AND user_id=$2
             AND predicate IS NOT NULL AND subject_id IS NOT NULL AND object_id IS NOT NULL
             AND ($3::uuid IS NULL OR subject_id=$3)
             AND ($4::uuid IS NULL OR object_id=$4)
             AND ($5::text IS NULL OR predicate=$5)
             AND ($6::text IS NULL OR source=$6)
             AND ($10::uuid IS NULL OR space_id=$10)
             AND valid_from <= $7 AND (valid_to IS NULL OR valid_to > $7)
           ORDER BY created_at DESC, id DESC
           LIMIT $8 OFFSET $9"#
    )))
    .bind(&actor.tenant_id)
    .bind(actor.user_id.to_string())
    .bind(p.subject_id)
    .bind(p.object_id)
    .bind(&p.predicate)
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

/// Delete one or more relations atomically. External deletes run first with
/// in-memory restore snapshots; any failure restores indexes and rolls back.
pub async fn delete_relations(
    state: &AppState,
    actor: &AuthUser,
    ids: &[Uuid],
    space_filter: Option<Uuid>,
) -> Result<Vec<Uuid>, ApiError> {
    if ids.is_empty() {
        return Err(ApiError::validation("ids must not be empty"));
    }
    if ids.len() > MAX_RELATION_BATCH {
        return Err(ApiError::validation(format!(
            "ids must not exceed {MAX_RELATION_BATCH} items"
        )));
    }
    let mut seen: HashSet<Uuid> = HashSet::new();
    for id in ids {
        if !seen.insert(*id) {
            return Err(ApiError::validation("ids must be unique"));
        }
    }
    let rows: Vec<MemoryRow> = sqlx::query_as(safe_sql(format!(
        "SELECT {MEMORY_COLS} FROM memories WHERE id = ANY($1) AND tenant_id=$2 AND user_id=$3 AND ($4::uuid IS NULL OR space_id=$4) AND predicate IS NOT NULL"
    )))
    .bind(ids)
    .bind(&actor.tenant_id)
    .bind(actor.user_id.to_string())
    .bind(space_filter)
    .fetch_all(&state.pool)
    .await?;
    if rows.len() != ids.len() {
        let found: HashSet<Uuid> = rows.iter().map(|r| r.id).collect();
        let missing: Vec<String> = ids
            .iter()
            .filter(|id| !found.contains(id))
            .map(|id| id.to_string())
            .collect();
        return Err(ApiError::not_found(format!(
            "relations not found: {}",
            missing.join(", ")
        )));
    }

    let mut dense_map = vectors::retrieve_vectors(state, ids).await?;
    let missing_texts: Vec<(Uuid, String)> = rows
        .iter()
        .filter(|r| !dense_map.contains_key(&r.id))
        .map(|r| (r.id, r.text.clone()))
        .collect();
    if !missing_texts.is_empty() {
        let texts: Vec<String> = missing_texts.iter().map(|(_, t)| t.clone()).collect();
        if let Ok(vecs) = state.embedder.embed_batched(&texts).await {
            if vecs.len() == missing_texts.len() {
                for ((id, _), v) in missing_texts.iter().zip(vecs) {
                    dense_map.insert(*id, v);
                }
            }
        }
    }
    let restore_points: Vec<PointInput> = rows
        .iter()
        .filter_map(|r| {
            dense_map.get(&r.id).map(|d| PointInput {
                id: r.id,
                dense: d.clone(),
                sparse: sparse_bm25(&r.text),
                payload: memories::valid_memory_payload(r),
            })
        })
        .collect();

    vectors::delete_points(state, ids).await?;

    let mut graph_deleted: Vec<&MemoryRow> = Vec::new();
    for row in &rows {
        if let Err(e) = graph::delete_memory(state, &actor.tenant_id, row.id).await {
            let _ = vectors::upsert_points(state, &restore_points).await;
            for prev in &graph_deleted {
                let _ = reindex_relation_graph(state, prev).await;
            }
            return Err(e);
        }
        graph_deleted.push(row);
    }

    let del = sqlx::query(
        "DELETE FROM memories WHERE id = ANY($1) AND tenant_id=$2 AND user_id=$3 AND ($4::uuid IS NULL OR space_id=$4) AND predicate IS NOT NULL",
    )
    .bind(ids)
    .bind(&actor.tenant_id)
    .bind(actor.user_id.to_string())
    .bind(space_filter)
    .execute(&state.pool)
    .await;
    match del {
        Ok(res) if res.rows_affected() == ids.len() as u64 => {}
        Ok(_) => {
            let _ = vectors::upsert_points(state, &restore_points).await;
            for row in &rows {
                let _ = reindex_relation_graph(state, row).await;
            }
            return Err(ApiError::Internal(
                "concurrent relation delete affected unexpected rows".into(),
            ));
        }
        Err(e) => {
            let _ = vectors::upsert_points(state, &restore_points).await;
            for row in &rows {
                let _ = reindex_relation_graph(state, row).await;
            }
            return Err(ApiError::Internal(format!("delete relations: {e}")));
        }
    }

    auth::audit(
        &state.pool,
        &actor.tenant_id,
        &actor.actor_email,
        "relation.delete",
        None,
        json!({"count": ids.len(), "user_id": actor.user_id, "impersonating": actor.impersonating}),
    )
    .await;
    Ok(ids.to_vec())
}

pub async fn traverse_relations(
    state: &AppState,
    actor: &AuthUser,
    req: &TraverseRequest,
) -> Result<Value, ApiError> {
    let depth = req.depth.unwrap_or(1);
    if depth == 0 || depth > 2 {
        return Err(ApiError::validation("depth must be 1 or 2"));
    }
    let direction = req
        .direction
        .as_deref()
        .unwrap_or("both")
        .trim()
        .to_lowercase();
    if !matches!(direction.as_str(), "out" | "in" | "both") {
        return Err(ApiError::validation(
            "direction must be one of: out, in, both",
        ));
    }
    let limit = match req.limit {
        None => 50usize,
        Some(n) if n == 0 || n > 100 => {
            return Err(ApiError::validation("limit must be between 1 and 100"));
        }
        Some(n) => n,
    };
    let as_of =
        parse_time_field(req.as_of.as_deref(), "as_of")?.unwrap_or_else(OffsetDateTime::now_utc);
    let predicate = match req
        .predicate
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(p) => Some(entity::canonical_predicate_read(&state.pool, p).await?),
        None => None,
    };
    let semantic = req.semantic.unwrap_or(false);
    let resolved_lexical = if semantic {
        None
    } else {
        Some(resolve_entity_ref(state, &actor.tenant_id, &req.entity, false).await?)
    };
    let space_id = spaces::resolve_read_space(state, actor, req.space_id).await?;
    let (entity_out, seeds_out, degraded, starts): (Value, Vec<Value>, bool, Vec<Uuid>) =
        if semantic {
            let name = match &req.entity {
                EntityRef::ByName(name) => {
                    if Uuid::parse_str(name.trim()).is_ok() {
                        return Err(ApiError::validation(
                            "semantic entity search requires an entity name",
                        ));
                    }
                    name
                }
                EntityRef::ById(_) => {
                    return Err(ApiError::validation(
                        "semantic entity search requires an entity name",
                    ))
                }
            };
            let (hits, degraded) = semantic_entities(
                state,
                &actor.tenant_id,
                &actor.user_id.to_string(),
                name,
                None,
                space_id,
                state.config.entity_search_limit,
            )
            .await?;
            let Some(first) = hits.first() else {
                return Err(ApiError::not_found("entity not found"));
            };
            let entity = json!({"id": first.entity.id, "name": first.entity.display_name});
            let seeds: Vec<Value> = hits
                .iter()
                .map(|h| {
                    json!({
                        "id": h.entity.id,
                        "name": h.entity.display_name,
                        "score": h.score
                    })
                })
                .collect();
            let starts: Vec<Uuid> = hits.iter().map(|h| h.entity.id).collect();
            (entity, seeds, degraded, starts)
        } else {
            let resolved = resolved_lexical
                .ok_or_else(|| ApiError::Internal("missing lexical entity resolution".into()))?;
            (
                json!({"id": resolved.id, "name": resolved.display_name}),
                Vec::new(),
                false,
                vec![resolved.id],
            )
        };
    let paths = graph::traverse(
        state,
        &actor.tenant_id,
        &actor.user_id.to_string(),
        &starts,
        as_of,
        depth,
        limit,
        predicate.as_deref(),
        &direction,
        space_id,
    )
    .await?;
    let paths_json: Vec<Value> = paths
        .into_iter()
        .filter_map(|p| serde_json::to_value(p).ok())
        .collect();
    let mut out = json!({
        "entity": entity_out,
        "depth": depth,
        "direction": direction,
        "as_of": rfc3339(as_of),
        "paths": paths_json,
    });
    if semantic {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("seeds".into(), json!(seeds_out));
            obj.insert("degraded".into(), json!(degraded));
        }
    }
    Ok(out)
}

pub struct SemanticEntityHit {
    pub entity: EntityRow,
    pub score: f32,
}

/// Resolve entity names via hybrid dense + sparse search over entity cards,
/// then validate hits against Postgres (tenant, type, optional space scope)
/// so stale or deleted Qdrant points never leak into results.
pub async fn semantic_entities(
    state: &AppState,
    tenant_id: &str,
    user_id: &str,
    query: &str,
    entity_type: Option<&str>,
    space_id: Option<Uuid>,
    limit: usize,
) -> Result<(Vec<SemanticEntityHit>, bool), ApiError> {
    let q = query.trim();
    if q.is_empty() {
        return Err(ApiError::validation("q is required for semantic search"));
    }
    if q.chars().count() > 256 {
        return Err(ApiError::validation("q is too long"));
    }
    if limit == 0 {
        return Err(ApiError::validation("limit must be greater than 0"));
    }
    let cfg = &state.config;
    let mut degraded = false;
    let dense = match state.embedder.embed_query(q).await {
        Ok(v) if v.len() == cfg.embedding_dim => {
            state.metrics.inc(
                "embedder_requests_total",
                &[("store", "entity_query"), ("status", "ok")],
            );
            Some(v)
        }
        Ok(_) => {
            degraded = true;
            state.metrics.inc(
                "embedder_requests_total",
                &[("store", "entity_query"), ("status", "error")],
            );
            state
                .metrics
                .inc("indexing_failures_total", &[("store", "embedder")]);
            None
        }
        Err(e) => {
            degraded = true;
            tracing::warn!(error = %e, "entity query embedding failed; continuing degraded");
            state.metrics.inc(
                "embedder_requests_total",
                &[("store", "entity_query"), ("status", "error")],
            );
            state
                .metrics
                .inc("indexing_failures_total", &[("store", "embedder")]);
            None
        }
    };
    let sparse = sparse_bm25(q);
    let type_filter = entity_type.map(str::trim).filter(|s| !s.is_empty());
    let filter = vectors::entity_filter(tenant_id, type_filter);
    let fetch_limit = limit.saturating_mul(4).clamp(limit.max(1), 100);
    let mut hits = match vectors::hybrid_search_entities(
        state,
        &filter,
        dense.as_deref(),
        &sparse,
        fetch_limit,
        cfg.entity_search_min_score,
    )
    .await
    {
        Ok(hits) => hits,
        Err(e) => {
            state
                .metrics
                .inc("indexing_failures_total", &[("store", "qdrant")]);
            tracing::warn!(error = %e, "entity vector search failed");
            return Err(e);
        }
    };
    if hits.is_empty() {
        return Ok((Vec::new(), degraded));
    }
    hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
    let ids: Vec<Uuid> = hits.iter().map(|h| h.id).collect();
    let rows: Vec<EntityRow> = sqlx::query_as(
        r#"SELECT id, type, canonical_name, display_name, aliases, created_at
           FROM entities
           WHERE tenant_id = $1 AND id = ANY($2)
             AND ($3 = '' OR type = $3)
             AND ($4::uuid IS NULL OR EXISTS (
               SELECT 1 FROM memories m
               WHERE m.tenant_id = entities.tenant_id AND m.user_id = $5
                 AND m.space_id = $4 AND m.predicate IS NOT NULL
                 AND (m.subject_id = entities.id OR m.object_id = entities.id)
             ))"#,
    )
    .bind(tenant_id)
    .bind(&ids)
    .bind(type_filter.unwrap_or(""))
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&state.pool)
    .await?;
    let mut by_id: HashMap<Uuid, EntityRow> = rows.into_iter().map(|r| (r.id, r)).collect();
    let mut out = Vec::with_capacity(limit.min(hits.len()));
    for hit in hits {
        if out.len() >= limit {
            break;
        }
        if let Some(entity) = by_id.remove(&hit.id) {
            out.push(SemanticEntityHit {
                entity,
                score: hit.score,
            });
        }
    }
    Ok((out, degraded))
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct EntityRow {
    pub id: Uuid,
    #[sqlx(rename = "type")]
    pub entity_type: String,
    pub canonical_name: String,
    pub display_name: String,
    pub aliases: Vec<String>,
    pub created_at: OffsetDateTime,
}

pub fn entity_json(e: &EntityRow) -> Value {
    json!({
        "id": e.id,
        "type": e.entity_type,
        "canonical_name": e.canonical_name,
        "display_name": e.display_name,
        "aliases": e.aliases,
        "created_at": rfc3339(e.created_at),
    })
}

fn escape_like(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

#[allow(clippy::too_many_arguments)]
pub async fn list_entities(
    state: &AppState,
    tenant_id: &str,
    user_id: &str,
    q: Option<&str>,
    entity_type: Option<&str>,
    space_id: Option<Uuid>,
    limit: usize,
    offset: usize,
) -> Result<(Vec<EntityRow>, bool), ApiError> {
    let q = q.map(str::trim).unwrap_or("");
    let entity_type = entity_type.map(str::trim).unwrap_or("");
    let pat = escape_like(q);
    let rows: Vec<EntityRow> = sqlx::query_as(
        r#"SELECT id, type, canonical_name, display_name, aliases, created_at
           FROM entities
           WHERE tenant_id=$1
             AND ($2 = '' OR canonical_name ILIKE $3 ESCAPE '\' OR display_name ILIKE $3 ESCAPE '\'
                  OR EXISTS (SELECT 1 FROM unnest(aliases) a WHERE a ILIKE $3 ESCAPE '\'))
             AND ($4 = '' OR type = $4)
             AND ($5::uuid IS NULL OR EXISTS (
               SELECT 1 FROM memories m
               WHERE m.tenant_id = entities.tenant_id AND m.user_id = $6
                 AND m.space_id = $5 AND m.predicate IS NOT NULL
                 AND (m.subject_id = entities.id OR m.object_id = entities.id)
             ))
           ORDER BY created_at DESC, id DESC
           LIMIT $7 OFFSET $8"#,
    )
    .bind(tenant_id)
    .bind(q)
    .bind(&pat)
    .bind(entity_type)
    .bind(space_id)
    .bind(user_id)
    .bind((limit + 1) as i64)
    .bind(offset as i64)
    .fetch_all(&state.pool)
    .await?;
    let has_more = rows.len() > limit;
    let mut rows = rows;
    rows.truncate(limit);
    Ok((rows, has_more))
}

pub async fn get_entity_detail(
    state: &AppState,
    actor: &AuthUser,
    id: Uuid,
    as_of: OffsetDateTime,
    limit: usize,
    space_id: Option<Uuid>,
) -> Result<Value, ApiError> {
    let entity: Option<EntityRow> = sqlx::query_as(
        "SELECT id, type, canonical_name, display_name, aliases, created_at FROM entities WHERE id=$1 AND tenant_id=$2",
    )
    .bind(id)
    .bind(&actor.tenant_id)
    .fetch_optional(&state.pool)
    .await?;
    let entity = entity.ok_or_else(|| ApiError::not_found("entity not found"))?;
    let rows: Vec<MemoryRow> = sqlx::query_as(safe_sql(format!(
        r#"SELECT {MEMORY_COLS} FROM memories
           WHERE tenant_id=$1 AND user_id=$2
             AND predicate IS NOT NULL
             AND (subject_id=$3 OR object_id=$3)
             AND ($6::uuid IS NULL OR space_id=$6)
             AND valid_from <= $4 AND (valid_to IS NULL OR valid_to > $4)
           ORDER BY created_at DESC, id DESC
           LIMIT $5"#
    )))
    .bind(&actor.tenant_id)
    .bind(actor.user_id.to_string())
    .bind(id)
    .bind(as_of)
    .bind(limit as i64)
    .bind(space_id)
    .fetch_all(&state.pool)
    .await?;
    let relations: Vec<Value> = rows.iter().map(|r| relation_json(r, as_of)).collect();
    let mut out = entity_json(&entity);
    if let Some(obj) = out.as_object_mut() {
        obj.insert("as_of".into(), json!(rfc3339(as_of)));
        obj.insert("relations".into(), json!(relations));
    }
    Ok(out)
}
