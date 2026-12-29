use axum::http::StatusCode;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};

use crate::error::ApiError;

/// Metadata for an idempotency record written inside the same Postgres
/// transaction as the durable write it describes.
pub struct IdempotencyMeta<'a> {
    pub tenant_id: &'a str,
    pub key: &'a str,
    pub request_hash: &'a [u8],
    pub status_code: i32,
}

pub async fn lookup(
    pool: &PgPool,
    tenant_id: &str,
    key: &str,
    request_hash: &[u8],
) -> Result<Option<(StatusCode, Value)>, ApiError> {
    let row: Option<(Vec<u8>, Option<i32>, Option<Value>)> = sqlx::query_as(
        "SELECT request_hash, status_code, response FROM idempotency_keys WHERE tenant_id=$1 AND key=$2 AND expires_at > now()",
    )
    .bind(tenant_id)
    .bind(key)
    .fetch_optional(pool)
    .await?;
    if let Some((hash, status_code, response)) = row {
        if hash.as_slice() != request_hash {
            return Err(ApiError::IdempotencyMismatch(
                "idempotency key was already used with a different request".into(),
            ));
        }
        if let (Some(code), Some(body)) = (status_code, response) {
            let status = StatusCode::from_u16(code as u16).unwrap_or(StatusCode::CREATED);
            return Ok(Some((status, body)));
        }
    }
    Ok(None)
}

pub async fn store_pool(
    pool: &PgPool,
    tenant_id: &str,
    key: &str,
    request_hash: &[u8],
    status: StatusCode,
    body: &Value,
) -> Result<(), ApiError> {
    sqlx::query(
        r#"INSERT INTO idempotency_keys (tenant_id, key, request_hash, status_code, response, expires_at)
           VALUES ($1,$2,$3,$4,$5, now() + interval '24 hours')
           ON CONFLICT (tenant_id, key) DO UPDATE SET
             request_hash=excluded.request_hash,
             status_code=excluded.status_code,
             response=excluded.response,
             expires_at=excluded.expires_at,
             created_at=now()"#,
    )
    .bind(tenant_id)
    .bind(key)
    .bind(request_hash)
    .bind(status.as_u16() as i32)
    .bind(body)
    .execute(pool)
    .await?;
    Ok(())
}

/// Insert the idempotency record in the caller's transaction. A concurrent
/// request with the same key fails with a unique violation and rolls back its
/// own transaction; the caller may retry and receive the stored response.
pub async fn store_tx(
    tx: &mut Transaction<'_, Postgres>,
    meta: &IdempotencyMeta<'_>,
    body: &Value,
) -> Result<(), ApiError> {
    let res = sqlx::query(
        r#"INSERT INTO idempotency_keys (tenant_id, key, request_hash, status_code, response, expires_at)
           VALUES ($1,$2,$3,$4,$5, now() + interval '24 hours')"#,
    )
    .bind(meta.tenant_id)
    .bind(meta.key)
    .bind(meta.request_hash)
    .bind(meta.status_code)
    .bind(body)
    .execute(&mut **tx)
    .await;
    match res {
        Ok(_) => Ok(()),
        Err(e) => {
            if e.as_database_error()
                .and_then(|d| d.code().map(|c| c.to_string()))
                .as_deref()
                == Some("23505")
            {
                return Err(ApiError::IdempotencyMismatch(
                    "idempotency key was used concurrently; retry the request".into(),
                ));
            }
            Err(e.into())
        }
    }
}
