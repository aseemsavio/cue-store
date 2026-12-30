use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};

use crate::error::ApiError;

/// Enqueue a best-effort external cleanup job. Failures here are logged and do
/// not mask the primary request error.
pub async fn enqueue(pool: &PgPool, tenant_id: &str, store: &str, payload: Value) {
    if let Err(e) =
        sqlx::query("INSERT INTO cleanup_queue (tenant_id, store, payload) VALUES ($1,$2,$3)")
            .bind(tenant_id)
            .bind(store)
            .bind(payload)
            .execute(pool)
            .await
    {
        tracing::error!(error = %e, store, "failed to enqueue cleanup");
    }
}

pub async fn enqueue_qdrant_point(pool: &PgPool, tenant_id: &str, point_id: uuid::Uuid) {
    enqueue(
        pool,
        tenant_id,
        "qdrant",
        serde_json::json!({"point_ids": [point_id.to_string()]}),
    )
    .await;
}

pub async fn enqueue_qdrant_filter(pool: &PgPool, tenant_id: &str, filter: Value) {
    enqueue(
        pool,
        tenant_id,
        "qdrant",
        serde_json::json!({"filter": filter}),
    )
    .await;
}

pub async fn enqueue_qdrant_entity_points(
    pool: &PgPool,
    tenant_id: &str,
    entity_ids: &[uuid::Uuid],
) {
    if entity_ids.is_empty() {
        return;
    }
    enqueue(
        pool,
        tenant_id,
        "qdrant_entities",
        serde_json::json!({"point_ids": entity_ids.iter().map(|u| u.to_string()).collect::<Vec<_>>()}),
    )
    .await;
}

pub async fn enqueue_dgraph_memory(pool: &PgPool, tenant_id: &str, memory_id: uuid::Uuid) {
    enqueue(
        pool,
        tenant_id,
        "dgraph",
        serde_json::json!({"kind": "memory", "memory_id": memory_id.to_string()}),
    )
    .await;
}

/// Enqueue a cleanup job inside the caller's Postgres transaction so the
/// durable delete and the external cleanup are committed atomically.
pub async fn enqueue_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
    store: &str,
    payload: Value,
) -> Result<(), ApiError> {
    sqlx::query("INSERT INTO cleanup_queue (tenant_id, store, payload) VALUES ($1,$2,$3)")
        .bind(tenant_id)
        .bind(store)
        .bind(payload)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn enqueue_qdrant_points_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
    point_ids: &[uuid::Uuid],
) -> Result<(), ApiError> {
    enqueue_tx(
        tx,
        tenant_id,
        "qdrant",
        serde_json::json!({"point_ids": point_ids.iter().map(|u| u.to_string()).collect::<Vec<_>>()}),
    )
    .await
}
