use serde_json::Value;
use sqlx::{Postgres, Transaction};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use uuid::Uuid;

use crate::auth::AppState;
use crate::db::safe_sql;
use crate::documents;
use crate::embed::sparse_bm25;
use crate::memories::{self, MemoryRow, MEMORY_COLS};
use crate::vectors::{self, PointInput};

pub const OUTBOX_BATCH: i64 = 20;
pub const OUTBOX_MAX_ATTEMPTS: i32 = 10;
pub const OUTBOX_LEASE_SECS: i64 = 30;

#[derive(Debug, sqlx::FromRow)]
struct OutboxRow {
    id: i64,
    tenant_id: String,
    store: String,
    op: String,
    payload: Value,
    attempts: i32,
}

pub async fn enqueue_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
    store: &str,
    op: &str,
    payload: Value,
) -> Result<(), crate::error::ApiError> {
    sqlx::query("INSERT INTO index_outbox (tenant_id, store, op, payload) VALUES ($1,$2,$3,$4)")
        .bind(tenant_id)
        .bind(store)
        .bind(op)
        .bind(payload)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

fn parse_ids(payload: &Value, field: &str) -> Result<Vec<Uuid>, String> {
    let arr = payload
        .get(field)
        .and_then(|v| v.as_array())
        .ok_or_else(|| format!("outbox payload missing {field}"))?;
    let mut ids = Vec::with_capacity(arr.len());
    for v in arr {
        let id = v
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
            .ok_or_else(|| format!("outbox payload has invalid id in {field}"))?;
        ids.push(id);
    }
    Ok(ids)
}

async fn execute_job(state: &AppState, job: &OutboxRow) -> Result<(), String> {
    match (job.store.as_str(), job.op.as_str()) {
        ("qdrant", "memories.upsert") => {
            let ids = parse_ids(&job.payload, "memory_ids")?;
            if ids.is_empty() {
                return Ok(());
            }
            let rows: Vec<MemoryRow> = sqlx::query_as(safe_sql(format!(
                "SELECT {MEMORY_COLS} FROM memories WHERE id = ANY($1) AND tenant_id=$2 AND predicate IS NULL"
            )))
            .bind(&ids)
            .bind(&job.tenant_id)
            .fetch_all(&state.pool)
            .await
            .map_err(|e| format!("outbox load memories: {e}"))?;
            if rows.is_empty() {
                return Ok(());
            }
            let texts: Vec<String> = rows.iter().map(|r| r.text.clone()).collect();
            let dense_vecs = state
                .embedder
                .embed_batched(&texts)
                .await
                .map_err(|e| format!("outbox embed memories: {e}"))?;
            if dense_vecs.len() != rows.len()
                || dense_vecs
                    .iter()
                    .any(|v| v.len() != state.config.embedding_dim)
            {
                return Err("outbox embed memories: shape mismatch".into());
            }
            let points: Vec<PointInput> = rows
                .iter()
                .zip(dense_vecs)
                .map(|(row, dense)| PointInput {
                    id: row.id,
                    dense,
                    sparse: sparse_bm25(&row.text),
                    payload: memories::valid_memory_payload(row),
                })
                .collect();
            vectors::upsert_points(state, &points)
                .await
                .map_err(|e| e.description())?;
            Ok(())
        }
        ("qdrant", "documents.upsert") => {
            let version_ids = parse_ids(&job.payload, "version_ids")?;
            for version_id in version_ids {
                documents::reindex_version_chunks(state, &job.tenant_id, version_id)
                    .await
                    .map_err(|e| e.description())?;
            }
            Ok(())
        }
        ("qdrant", "entities.upsert") => {
            let ids = parse_ids(&job.payload, "entity_ids")?;
            if ids.is_empty() {
                return Ok(());
            }
            #[derive(sqlx::FromRow)]
            struct EntityRow {
                id: Uuid,
                entity_type: String,
                canonical_name: String,
                display_name: String,
                aliases: Vec<String>,
            }
            let rows: Vec<EntityRow> = sqlx::query_as(
                r#"SELECT id, type AS entity_type, canonical_name, display_name, aliases
                   FROM entities
                   WHERE id = ANY($1) AND tenant_id = $2
                   ORDER BY id"#,
            )
            .bind(&ids)
            .bind(&job.tenant_id)
            .fetch_all(&state.pool)
            .await
            .map_err(|e| format!("outbox load entities: {e}"))?;
            if rows.is_empty() {
                return Ok(());
            }
            let texts: Vec<String> = rows
                .iter()
                .map(|r| {
                    crate::entity::derive_entity_text(&r.display_name, &r.aliases, &r.entity_type)
                })
                .collect();
            let dense_vecs = state
                .embedder
                .embed_batched(&texts)
                .await
                .map_err(|e| format!("outbox embed entities: {e}"))?;
            if dense_vecs.len() != rows.len()
                || dense_vecs
                    .iter()
                    .any(|v| v.len() != state.config.embedding_dim)
            {
                return Err("outbox embed entities: shape mismatch".into());
            }
            let points: Vec<PointInput> = rows
                .iter()
                .zip(texts.iter())
                .zip(dense_vecs)
                .map(|((row, text), dense)| PointInput {
                    id: row.id,
                    dense,
                    sparse: sparse_bm25(text),
                    payload: crate::entity::entity_payload(
                        &job.tenant_id,
                        row.id,
                        &row.entity_type,
                        &row.canonical_name,
                        &row.display_name,
                    ),
                })
                .collect();
            vectors::upsert_entity_points(state, &points)
                .await
                .map_err(|e| e.description())?;
            // Guard against re-creating a point for an entity deleted while the
            // job was running: drop any upserted point whose row no longer exists.
            let existing: Vec<(Uuid,)> =
                sqlx::query_as("SELECT id FROM entities WHERE id = ANY($1) AND tenant_id=$2")
                    .bind(&ids)
                    .bind(&job.tenant_id)
                    .fetch_all(&state.pool)
                    .await
                    .map_err(|e| format!("outbox verify entities: {e}"))?;
            let existing: HashSet<Uuid> = existing.into_iter().map(|(id,)| id).collect();
            let missing: Vec<Uuid> = rows
                .iter()
                .map(|r| r.id)
                .filter(|id| !existing.contains(id))
                .collect();
            if !missing.is_empty() {
                if let Err(e) = vectors::delete_entity_points(state, &missing).await {
                    tracing::warn!(error = %e, "failed to clean up deleted entity vectors");
                    crate::cleanup::enqueue_qdrant_entity_points(
                        &state.pool,
                        &job.tenant_id,
                        &missing,
                    )
                    .await;
                }
            }
            sqlx::query(
                "UPDATE entities SET vector_indexed_at=now() WHERE id = ANY($1) AND tenant_id=$2",
            )
            .bind(&ids)
            .bind(&job.tenant_id)
            .execute(&state.pool)
            .await
            .map_err(|e| format!("outbox mark entities indexed: {e}"))?;
            Ok(())
        }
        (store, op) => Err(format!("unknown outbox job: {store}/{op}")),
    }
}

/// Claim due outbox rows with a lease, apply them outside the claim
/// transaction, and delete on success or back off on failure.
pub async fn process_outbox_once(state: &AppState) -> Result<usize, String> {
    let mut tx = state
        .pool
        .begin()
        .await
        .map_err(|e| format!("outbox claim begin: {e}"))?;
    let rows: Vec<OutboxRow> = sqlx::query_as(
        r#"UPDATE index_outbox
           SET locked_until = now() + ($1 * interval '1 second'), attempts = attempts + 1
           WHERE id IN (
             SELECT id FROM index_outbox
             WHERE dead_letter = false
               AND available_at <= now()
               AND (locked_until IS NULL OR locked_until <= now())
             ORDER BY available_at ASC, id ASC
             LIMIT $2
             FOR UPDATE SKIP LOCKED
           )
           RETURNING id, tenant_id, store, op, payload, attempts"#,
    )
    .bind(OUTBOX_LEASE_SECS as f64)
    .bind(OUTBOX_BATCH)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| format!("outbox claim: {e}"))?;
    let count = rows.len();
    tx.commit()
        .await
        .map_err(|e| format!("outbox claim commit: {e}"))?;

    for job in rows {
        match execute_job(state, &job).await {
            Ok(()) => {
                if let Err(e) = sqlx::query("DELETE FROM index_outbox WHERE id=$1")
                    .bind(job.id)
                    .execute(&state.pool)
                    .await
                {
                    tracing::error!(error = %e, job_id = job.id, "outbox delete failed");
                }
            }
            Err(err) => {
                if job.attempts >= OUTBOX_MAX_ATTEMPTS {
                    tracing::error!(
                        job_id = job.id,
                        store = %job.store,
                        op = %job.op,
                        attempts = job.attempts,
                        error = %err,
                        "outbox job exceeded max attempts; dead-lettering"
                    );
                    let _ = sqlx::query(
                        "UPDATE index_outbox SET dead_letter=true, last_error=$1, locked_until=NULL, available_at=now() WHERE id=$2",
                    )
                    .bind(err.chars().take(500).collect::<String>())
                    .bind(job.id)
                    .execute(&state.pool)
                    .await;
                } else {
                    let delay = crate::jobs::backoff_secs(job.attempts);
                    tracing::warn!(
                        job_id = job.id,
                        store = %job.store,
                        op = %job.op,
                        attempts = job.attempts,
                        retry_in_secs = delay,
                        error = %err,
                        "outbox job failed; backing off"
                    );
                    let _ = sqlx::query(
                        "UPDATE index_outbox SET last_error=$1, locked_until=NULL, available_at = now() + ($2 * interval '1 second') WHERE id=$3",
                    )
                    .bind(err.chars().take(500).collect::<String>())
                    .bind(delay as f64)
                    .bind(job.id)
                    .execute(&state.pool)
                    .await;
                }
            }
        }
    }
    Ok(count)
}

pub async fn outbox_loop(state: Arc<AppState>, mut shutdown: watch::Receiver<bool>) {
    loop {
        if !*shutdown.borrow() {
            if let Err(e) = process_outbox_once(&state).await {
                tracing::error!(error = %e, "outbox worker pass failed");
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_ids_rejects_bad_payloads() {
        assert!(parse_ids(&json!({}), "memory_ids").is_err());
        assert!(parse_ids(&json!({"memory_ids": ["not-a-uuid"]}), "memory_ids").is_err());
        let id = Uuid::nil().to_string();
        let ids = parse_ids(&json!({"memory_ids": [id]}), "memory_ids").unwrap();
        assert_eq!(ids, vec![Uuid::nil()]);
    }
}
