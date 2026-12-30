use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use uuid::Uuid;

use crate::auth::AppState;
use crate::cleanup;
use crate::embed::sparse_bm25;
use crate::entity::{derive_entity_text, entity_payload};
use crate::graph;
use crate::vectors::{self, PointInput};

pub const CLEANUP_INTERVAL_SECS: u64 = 30;
pub const CLEANUP_BATCH: i64 = 20;
pub const CLEANUP_MAX_ATTEMPTS: i32 = 10;

/// Exponential backoff in seconds for a failed cleanup job: 2^attempts, capped.
pub fn backoff_secs(attempts: i32) -> i64 {
    let exp = attempts.clamp(1, 12) as u32;
    (1i64 << exp).min(3600)
}

#[derive(Debug, sqlx::FromRow)]
struct JobRow {
    id: i64,
    tenant_id: String,
    store: String,
    payload: Value,
    attempts: i32,
}

async fn execute_job(state: &AppState, job: &JobRow) -> Result<(), String> {
    match job.store.as_str() {
        "qdrant" => {
            if let Some(ids) = job.payload.get("point_ids").and_then(|v| v.as_array()) {
                let mut out = Vec::new();
                for v in ids {
                    let id = v
                        .as_str()
                        .and_then(|s| Uuid::parse_str(s).ok())
                        .ok_or_else(|| "invalid point id".to_string())?;
                    out.push(id);
                }
                vectors::delete_points(state, &out)
                    .await
                    .map_err(|e| e.description())?;
            } else if let Some(filter) = job.payload.get("filter") {
                vectors::delete_by_filter(state, filter.clone())
                    .await
                    .map_err(|e| e.description())?;
            } else {
                return Err("qdrant cleanup payload missing point_ids/filter".into());
            }
            Ok(())
        }
        "qdrant_entities" => {
            if let Some(ids) = job.payload.get("point_ids").and_then(|v| v.as_array()) {
                let mut out = Vec::new();
                for v in ids {
                    let id = v
                        .as_str()
                        .and_then(|s| Uuid::parse_str(s).ok())
                        .ok_or_else(|| "invalid entity point id".to_string())?;
                    out.push(id);
                }
                vectors::delete_entity_points(state, &out)
                    .await
                    .map_err(|e| e.description())?;
            } else if let Some(filter) = job.payload.get("filter") {
                vectors::delete_entity_by_filter(state, filter.clone())
                    .await
                    .map_err(|e| e.description())?;
            } else {
                return Err("qdrant_entities cleanup payload missing point_ids/filter".into());
            }
            Ok(())
        }
        "dgraph" => {
            let kind = job
                .payload
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("memory");
            match kind {
                "memory" => {
                    let id = job
                        .payload
                        .get("memory_id")
                        .and_then(|v| v.as_str())
                        .and_then(|s| Uuid::parse_str(s).ok())
                        .ok_or_else(|| "invalid memory_id".to_string())?;
                    graph::delete_memory(state, &job.tenant_id, id)
                        .await
                        .map_err(|e| e.description())?;
                    Ok(())
                }
                "entity" => {
                    let id = job
                        .payload
                        .get("entity_id")
                        .and_then(|v| v.as_str())
                        .and_then(|s| Uuid::parse_str(s).ok())
                        .ok_or_else(|| "invalid entity_id".to_string())?;
                    graph::delete_entity(state, &job.tenant_id, id)
                        .await
                        .map_err(|e| e.description())?;
                    Ok(())
                }
                "space" => {
                    let id = job
                        .payload
                        .get("space_id")
                        .and_then(|v| v.as_str())
                        .and_then(|s| Uuid::parse_str(s).ok())
                        .ok_or_else(|| "invalid space_id".to_string())?;
                    graph::delete_space_memories(state, &job.tenant_id, id)
                        .await
                        .map_err(|e| e.description())?;
                    Ok(())
                }
                other => Err(format!("unknown dgraph cleanup kind: {other}")),
            }
        }
        other => Err(format!("unknown cleanup store: {other}")),
    }
}

/// Process up to CLEANUP_BATCH due jobs with FOR UPDATE SKIP LOCKED so replicas
/// never duplicate work. Failures back off 2^attempts and stop after 10.
pub async fn process_cleanup_once(state: &AppState) -> Result<usize, String> {
    let mut tx = state
        .pool
        .begin()
        .await
        .map_err(|e| format!("cleanup tx begin: {e}"))?;
    let rows: Vec<JobRow> = sqlx::query_as(
        r#"SELECT id, tenant_id, store, payload, attempts
           FROM cleanup_queue
           WHERE available_at <= now()
           ORDER BY available_at ASC, id ASC
           LIMIT $1
           FOR UPDATE SKIP LOCKED"#,
    )
    .bind(CLEANUP_BATCH)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| format!("cleanup select: {e}"))?;
    let count = rows.len();
    for job in rows {
        match execute_job(state, &job).await {
            Ok(()) => {
                sqlx::query("DELETE FROM cleanup_queue WHERE id=$1")
                    .bind(job.id)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| format!("cleanup delete: {e}"))?;
            }
            Err(err) => {
                let next_attempt = job.attempts + 1;
                if next_attempt >= CLEANUP_MAX_ATTEMPTS {
                    tracing::error!(
                        job_id = job.id,
                        store = %job.store,
                        attempts = next_attempt,
                        error = %err,
                        "cleanup job exceeded max attempts; dropping"
                    );
                    state.metrics.inc(
                        "cleanup_failures_total",
                        &[("store", &job.store), ("outcome", "dropped")],
                    );
                    sqlx::query("DELETE FROM cleanup_queue WHERE id=$1")
                        .bind(job.id)
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| format!("cleanup delete failed job: {e}"))?;
                } else {
                    let delay = backoff_secs(next_attempt);
                    tracing::warn!(
                        job_id = job.id,
                        store = %job.store,
                        attempts = next_attempt,
                        retry_in_secs = delay,
                        error = %err,
                        "cleanup job failed; backing off"
                    );
                    state.metrics.inc(
                        "cleanup_failures_total",
                        &[("store", &job.store), ("outcome", "retry")],
                    );
                    sqlx::query(
                        "UPDATE cleanup_queue SET attempts=$1, last_error=$2, available_at = now() + ($3 * interval '1 second') WHERE id=$4",
                    )
                    .bind(next_attempt)
                    .bind(err.chars().take(500).collect::<String>())
                    .bind(delay as f64)
                    .bind(job.id)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| format!("cleanup reschedule: {e}"))?;
                }
            }
        }
    }
    tx.commit()
        .await
        .map_err(|e| format!("cleanup commit: {e}"))?;
    Ok(count)
}

/// Hourly maintenance: expired idempotency keys, refresh tokens >90 days past
/// expiry, and orphan entities (no referencing memory) in Postgres + Dgraph.
pub async fn purge_once(state: &AppState) -> Result<(), String> {
    sqlx::query("DELETE FROM idempotency_keys WHERE expires_at < now()")
        .execute(&state.pool)
        .await
        .map_err(|e| format!("purge idempotency: {e}"))?;
    sqlx::query("DELETE FROM refresh_tokens WHERE expires_at < now() - interval '90 days'")
        .execute(&state.pool)
        .await
        .map_err(|e| format!("purge refresh_tokens: {e}"))?;

    let orphans: Vec<(Uuid, String)> = sqlx::query_as(
        r#"SELECT e.id, e.tenant_id
           FROM entities e
           WHERE e.created_at < now() - interval '1 hour'
             AND NOT EXISTS (
               SELECT 1 FROM memories m
               WHERE m.tenant_id = e.tenant_id
                 AND (m.subject_id = e.id OR m.object_id = e.id)
             )
           ORDER BY e.created_at ASC
           LIMIT 100"#,
    )
    .fetch_all(&state.pool)
    .await
    .map_err(|e| format!("purge orphan query: {e}"))?;
    for (id, tenant) in orphans {
        let _ = graph::delete_entity(state, &tenant, id).await;
        if let Err(e) = vectors::delete_entity_points(state, &[id]).await {
            tracing::warn!(error = %e, "entity vector delete failed; enqueueing cleanup");
            cleanup::enqueue_qdrant_entity_points(&state.pool, &tenant, &[id]).await;
        }
        let _ = sqlx::query("DELETE FROM entities WHERE id=$1 AND tenant_id=$2")
            .bind(id)
            .bind(&tenant)
            .execute(&state.pool)
            .await;
    }
    Ok(())
}

pub const ENTITY_BACKFILL_BATCH: i64 = 50;

/// Index entities that were created before vector indexing existed, or whose
/// outbox job failed. Idempotent; safe to run on every replica.
pub async fn backfill_entity_vectors(state: &AppState) -> Result<usize, String> {
    #[derive(sqlx::FromRow)]
    struct BackfillRow {
        id: Uuid,
        tenant_id: String,
        entity_type: String,
        canonical_name: String,
        display_name: String,
        aliases: Vec<String>,
    }
    let rows: Vec<BackfillRow> = sqlx::query_as(
        r#"SELECT id, tenant_id, type AS entity_type, canonical_name, display_name, aliases
           FROM entities
           WHERE vector_indexed_at IS NULL
             AND created_at < now() - interval '10 seconds'
           ORDER BY created_at ASC, id ASC
           LIMIT $1"#,
    )
    .bind(ENTITY_BACKFILL_BATCH)
    .fetch_all(&state.pool)
    .await
    .map_err(|e| format!("entity backfill select: {e}"))?;
    if rows.is_empty() {
        return Ok(0);
    }
    let texts: Vec<String> = rows
        .iter()
        .map(|r| derive_entity_text(&r.display_name, &r.aliases, &r.entity_type))
        .collect();
    let dense_vecs = state
        .embedder
        .embed_batched(&texts)
        .await
        .map_err(|e| format!("entity backfill embed: {e}"))?;
    if dense_vecs.len() != rows.len()
        || dense_vecs
            .iter()
            .any(|v| v.len() != state.config.embedding_dim)
    {
        return Err("entity backfill embed: shape mismatch".into());
    }
    let points: Vec<PointInput> = rows
        .iter()
        .zip(texts.iter())
        .zip(dense_vecs)
        .map(|((row, text), dense)| PointInput {
            id: row.id,
            dense,
            sparse: sparse_bm25(text),
            payload: entity_payload(
                &row.tenant_id,
                row.id,
                &row.entity_type,
                &row.canonical_name,
                &row.display_name,
            ),
        })
        .collect();
    vectors::upsert_entity_points(state, &points)
        .await
        .map_err(|e| format!("entity backfill upsert: {}", e.description()))?;
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    let existing: Vec<(Uuid,)> = sqlx::query_as("SELECT id FROM entities WHERE id = ANY($1)")
        .bind(&ids)
        .fetch_all(&state.pool)
        .await
        .map_err(|e| format!("entity backfill verify: {e}"))?;
    for row in &rows {
        if !existing.iter().any(|(id,)| *id == row.id) {
            if let Err(e) = vectors::delete_entity_points(state, &[row.id]).await {
                tracing::warn!(error = %e, "failed to clean up deleted entity vector during backfill");
                cleanup::enqueue_qdrant_entity_points(&state.pool, &row.tenant_id, &[row.id]).await;
            }
        }
    }
    sqlx::query(
        "UPDATE entities SET vector_indexed_at=now() WHERE id = ANY($1) AND vector_indexed_at IS NULL",
    )
    .bind(&ids)
    .execute(&state.pool)
    .await
    .map_err(|e| format!("entity backfill mark: {e}"))?;
    Ok(rows.len())
}

pub async fn cleanup_loop(state: Arc<AppState>, mut shutdown: watch::Receiver<bool>) {
    let mut ticker = tokio::time::interval(Duration::from_secs(CLEANUP_INTERVAL_SECS));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(CLEANUP_INTERVAL_SECS)) => {
                if let Err(e) = process_cleanup_once(&state).await {
                    tracing::error!(error = %e, "cleanup worker pass failed");
                }
                if let Err(e) = backfill_entity_vectors(&state).await {
                    tracing::error!(error = %e, "entity vector backfill pass failed");
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() { break; }
            }
        }
    }
}

pub async fn purge_loop(state: Arc<AppState>, mut shutdown: watch::Receiver<bool>) {
    loop {
        if let Err(e) = purge_once(&state).await {
            tracing::error!(error = %e, "hourly purge failed");
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(3600)) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() { break; }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(backoff_secs(1), 2);
        assert_eq!(backoff_secs(2), 4);
        assert_eq!(backoff_secs(3), 8);
        assert_eq!(backoff_secs(10), 1024);
        assert_eq!(backoff_secs(20), 3600);
    }

    #[test]
    fn max_attempts_is_ten() {
        assert_eq!(CLEANUP_MAX_ATTEMPTS, 10);
    }
}
