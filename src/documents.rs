use serde_json::{json, Value};
use sqlx::{Postgres, Transaction};
use std::collections::{HashMap, HashSet};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::auth::{audit, sha256_bytes, AppState, AuthUser};
use crate::cleanup;
use crate::db::safe_sql;
use crate::embed::sparse_bm25;
use crate::error::ApiError;
use crate::idempotency::{self, IdempotencyMeta};
use crate::ids::{new_id, rfc3339};
use crate::models::{AddVersionRequest, CreateDocumentRequest, DOCUMENT_GET_INCLUDES};
use crate::normalize::{chunk_markdown, ParsedChunk};
use crate::outbox;
use crate::spaces;
use crate::vectors::{self, PointInput, FAR_FUTURE_TS};

pub const MAX_DOCUMENT_BATCH: usize = 25;
pub const MAX_VERSION_BATCH: usize = 25;
pub const MAX_BATCH_CHUNKS: usize = 500;

pub const DOC_COLS: &str = "id, tenant_id, user_id, space_id, current_version, created_at";
pub const VERSION_COLS: &str = "id, doc_id, tenant_id, user_id, version, title, mime, content, sha256, valid_from, valid_to, created_at";
pub const CHUNK_COLS: &str = "id, doc_version_id, tenant_id, chunk_no, section, text, sha256";

#[allow(dead_code)]
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DocumentRow {
    pub id: Uuid,
    pub tenant_id: String,
    pub user_id: String,
    pub space_id: Uuid,
    pub current_version: i32,
    pub created_at: OffsetDateTime,
}

#[allow(dead_code)]
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct VersionRow {
    pub id: Uuid,
    pub doc_id: Uuid,
    pub tenant_id: String,
    pub user_id: String,
    pub version: i32,
    pub title: String,
    pub mime: String,
    pub content: String,
    pub sha256: Vec<u8>,
    pub valid_from: OffsetDateTime,
    pub valid_to: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
}

#[allow(dead_code)]
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ChunkRow {
    pub id: Uuid,
    pub doc_version_id: Uuid,
    pub tenant_id: String,
    pub chunk_no: i32,
    pub section: Option<String>,
    pub text: String,
    pub sha256: Vec<u8>,
}

struct ChunkSpec {
    chunk_no: i32,
    section: Option<String>,
    text: String,
    sha256: Vec<u8>,
}

struct DocInput {
    content: String,
    chunks: Vec<ChunkSpec>,
}

fn validate_title(raw: &str) -> Result<String, ApiError> {
    let t = raw.trim();
    if t.is_empty() {
        return Err(ApiError::validation("title is required"));
    }
    if t.chars().count() > 512 {
        return Err(ApiError::validation("title is too long"));
    }
    Ok(t.to_string())
}

fn validate_mime(raw: Option<&str>) -> Result<String, ApiError> {
    let m = raw
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("text/markdown");
    if m.len() > 128
        || !m
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/+.-".contains(c))
    {
        return Err(ApiError::validation("invalid mime type"));
    }
    Ok(m.to_string())
}

fn build_doc_input(
    content: Option<&str>,
    chunks: Option<&[crate::models::ChunkInput]>,
    state: &AppState,
) -> Result<DocInput, ApiError> {
    let cfg = &state.config;
    match (content, chunks) {
        (Some(_), Some(_)) => Err(ApiError::validation(
            "provide either content or chunks, not both",
        )),
        (None, None) => Err(ApiError::validation("content or chunks is required")),
        (Some(raw), None) => {
            if raw.trim().is_empty() {
                return Err(ApiError::validation("content must not be empty"));
            }
            if raw.len() > cfg.max_doc_bytes {
                return Err(ApiError::PayloadTooLarge(format!(
                    "content exceeds MAX_DOC_BYTES ({})",
                    cfg.max_doc_bytes
                )));
            }
            let parsed: Vec<ParsedChunk> = chunk_markdown(raw);
            if parsed.len() > cfg.max_chunks {
                return Err(ApiError::PayloadTooLarge(format!(
                    "document produces {} chunks, exceeding MAX_CHUNKS ({})",
                    parsed.len(),
                    cfg.max_chunks
                )));
            }
            let mut specs = Vec::with_capacity(parsed.len());
            for p in parsed {
                if p.text.len() > cfg.max_chunk_bytes {
                    return Err(ApiError::PayloadTooLarge(format!(
                        "chunk exceeds MAX_CHUNK_BYTES ({})",
                        cfg.max_chunk_bytes
                    )));
                }
                let sha = sha256_bytes(p.text.as_bytes());
                specs.push(ChunkSpec {
                    chunk_no: p.chunk_no,
                    section: p.section,
                    text: p.text,
                    sha256: sha,
                });
            }
            if specs.len() > cfg.max_chunks {
                return Err(ApiError::PayloadTooLarge("too many chunks".into()));
            }
            Ok(DocInput {
                content: raw.to_string(),
                chunks: specs,
            })
        }
        (None, Some(raw_chunks)) => {
            if raw_chunks.is_empty() {
                return Err(ApiError::validation("chunks must not be empty"));
            }
            if raw_chunks.len() > cfg.max_chunks {
                return Err(ApiError::PayloadTooLarge(format!(
                    "chunks exceed MAX_CHUNKS ({})",
                    cfg.max_chunks
                )));
            }
            let mut specs = Vec::with_capacity(raw_chunks.len());
            let mut seen = std::collections::HashSet::new();
            for c in raw_chunks {
                if c.chunk_no < 0 {
                    return Err(ApiError::validation("chunk_no must be >= 0"));
                }
                if !seen.insert(c.chunk_no) {
                    return Err(ApiError::validation("chunk_no values must be unique"));
                }
                let text = c.text.trim().to_string();
                if text.is_empty() {
                    return Err(ApiError::validation("chunk text must not be empty"));
                }
                if text.len() > cfg.max_chunk_bytes {
                    return Err(ApiError::PayloadTooLarge(format!(
                        "chunk exceeds MAX_CHUNK_BYTES ({})",
                        cfg.max_chunk_bytes
                    )));
                }
                let section = c
                    .section
                    .as_deref()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let sha = sha256_bytes(text.as_bytes());
                specs.push(ChunkSpec {
                    chunk_no: c.chunk_no,
                    section,
                    text,
                    sha256: sha,
                });
            }
            specs.sort_by_key(|c| c.chunk_no);
            let content = specs
                .iter()
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            if content.len() > cfg.max_doc_bytes {
                return Err(ApiError::PayloadTooLarge(format!(
                    "content exceeds MAX_DOC_BYTES ({})",
                    cfg.max_doc_bytes
                )));
            }
            Ok(DocInput {
                content,
                chunks: specs,
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn chunk_payload(
    tenant_id: &str,
    user_id: &str,
    space_id: Uuid,
    doc_id: Uuid,
    version_id: Uuid,
    chunk: &ChunkRow,
    valid_from: OffsetDateTime,
    valid_to: Option<OffsetDateTime>,
) -> Value {
    json!({
        "tenant_id": tenant_id,
        "user_id": user_id,
        "space_id": space_id.to_string(),
        "kind": "chunk",
        "doc_id": doc_id.to_string(),
        "doc_version_id": version_id.to_string(),
        "chunk_id": chunk.id.to_string(),
        "chunk_no": chunk.chunk_no,
        "section": chunk.section,
        "valid_from_ts": valid_from.unix_timestamp(),
        "valid_to_ts": valid_to.map(|t| t.unix_timestamp()).unwrap_or(FAR_FUTURE_TS),
    })
}

fn qdrant_doc_filter(doc_id: Uuid) -> Value {
    json!({"must": [{"key": "doc_id", "match": {"value": doc_id.to_string()}}]})
}

pub async fn create_document(
    state: &AppState,
    actor: &AuthUser,
    req: &CreateDocumentRequest,
) -> Result<(DocumentRow, VersionRow), ApiError> {
    let title = validate_title(&req.title)?;
    let mime = validate_mime(req.mime.as_deref())?;
    let input = build_doc_input(req.content.as_deref(), req.chunks.as_deref(), state)?;
    let space_id = spaces::resolve_write_space(state, actor, req.space_id).await?;
    let valid_from = match req
        .valid_from
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(s) => crate::ids::parse_rfc3339(s)
            .ok_or_else(|| ApiError::validation("valid_from must be an RFC 3339 timestamp"))?,
        None => OffsetDateTime::now_utc(),
    };

    let texts: Vec<String> = input.chunks.iter().map(|c| c.text.clone()).collect();
    let dense_vecs = state.embedder.embed_batched(&texts).await.map_err(|e| {
        state
            .metrics
            .inc("indexing_failures_total", &[("store", "embedder")]);
        tracing::warn!(error = %e, "embedding failed during document create");
        ApiError::IndexingUnavailable("embedding service unavailable".into())
    })?;
    if dense_vecs.len() != input.chunks.len()
        || dense_vecs
            .iter()
            .any(|v| v.len() != state.config.embedding_dim)
    {
        return Err(ApiError::IndexingUnavailable(
            "embedding response shape mismatch".into(),
        ));
    }

    let doc_id = new_id();
    let version_id = new_id();
    let now = OffsetDateTime::now_utc();
    let doc = DocumentRow {
        id: doc_id,
        tenant_id: actor.tenant_id.clone(),
        user_id: actor.user_id.to_string(),
        space_id,
        current_version: 1,
        created_at: now,
    };
    let version = VersionRow {
        id: version_id,
        doc_id,
        tenant_id: actor.tenant_id.clone(),
        user_id: actor.user_id.to_string(),
        version: 1,
        title: title.clone(),
        mime: mime.clone(),
        content: input.content.clone(),
        sha256: sha256_bytes(input.content.as_bytes()),
        valid_from,
        valid_to: None,
        created_at: now,
    };
    let mut chunk_rows = Vec::with_capacity(input.chunks.len());
    for spec in &input.chunks {
        chunk_rows.push(ChunkRow {
            id: new_id(),
            doc_version_id: version_id,
            tenant_id: actor.tenant_id.clone(),
            chunk_no: spec.chunk_no,
            section: spec.section.clone(),
            text: spec.text.clone(),
            sha256: spec.sha256.clone(),
        });
    }

    {
        let mut tx = state.pool.begin().await?;
        sqlx::query(
            "INSERT INTO documents (id, tenant_id, user_id, space_id, current_version) VALUES ($1,$2,$3,$4,$5)",
        )
        .bind(doc_id)
        .bind(&actor.tenant_id)
        .bind(actor.user_id.to_string())
        .bind(space_id)
        .bind(1)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO document_versions (id, doc_id, tenant_id, user_id, version, title, mime, content, sha256, valid_from, valid_to) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,NULL)",
        )
        .bind(version_id)
        .bind(doc_id)
        .bind(&actor.tenant_id)
        .bind(actor.user_id.to_string())
        .bind(1)
        .bind(&title)
        .bind(&mime)
        .bind(&input.content)
        .bind(&version.sha256)
        .bind(valid_from)
        .execute(&mut *tx)
        .await?;
        for c in &chunk_rows {
            sqlx::query(
                "INSERT INTO chunks (id, doc_version_id, tenant_id, chunk_no, section, text, sha256) VALUES ($1,$2,$3,$4,$5,$6,$7)",
            )
            .bind(c.id)
            .bind(c.doc_version_id)
            .bind(&c.tenant_id)
            .bind(c.chunk_no)
            .bind(&c.section)
            .bind(&c.text)
            .bind(&c.sha256)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
    }

    let points: Vec<PointInput> = chunk_rows
        .iter()
        .zip(dense_vecs)
        .map(|(c, dense)| PointInput {
            id: c.id,
            dense,
            sparse: sparse_bm25(&c.text),
            payload: chunk_payload(
                &actor.tenant_id,
                &actor.user_id.to_string(),
                space_id,
                doc_id,
                version_id,
                c,
                valid_from,
                None,
            ),
        })
        .collect();

    if let Err(e) = vectors::upsert_points(state, &points).await {
        let _ = sqlx::query("DELETE FROM documents WHERE id=$1 AND tenant_id=$2 AND user_id=$3")
            .bind(doc_id)
            .bind(&actor.tenant_id)
            .bind(actor.user_id.to_string())
            .execute(&state.pool)
            .await;
        cleanup::enqueue_qdrant_filter(&state.pool, &actor.tenant_id, qdrant_doc_filter(doc_id))
            .await;
        return Err(e);
    }

    state.metrics.inc("documents_created_total", &[]);
    audit(
        &state.pool,
        &actor.tenant_id,
        &actor.actor_email,
        "document.create",
        Some(&doc_id.to_string()),
        json!({"user_id": actor.user_id, "space_id": space_id, "version": 1, "chunks": chunk_rows.len()}),
    )
    .await;
    Ok((doc, version))
}

async fn rollback_new_version(
    state: &AppState,
    doc: &DocumentRow,
    old_version: &VersionRow,
    new_version_id: Uuid,
) {
    let mut tx = match state.pool.begin().await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(error=%e, "version rollback begin failed");
            return;
        }
    };
    let _ = sqlx::query("DELETE FROM document_versions WHERE id=$1 AND doc_id=$2")
        .bind(new_version_id)
        .bind(doc.id)
        .execute(&mut *tx)
        .await;
    let _ = sqlx::query("UPDATE document_versions SET valid_to=NULL WHERE id=$1")
        .bind(old_version.id)
        .execute(&mut *tx)
        .await;
    let _ = sqlx::query("UPDATE documents SET current_version=$1 WHERE id=$2")
        .bind(old_version.version)
        .bind(doc.id)
        .execute(&mut *tx)
        .await;
    if let Err(e) = tx.commit().await {
        tracing::error!(error=%e, "version rollback commit failed");
    }
}

pub async fn add_document_version(
    state: &AppState,
    actor: &AuthUser,
    doc_id: Uuid,
    req: &AddVersionRequest,
) -> Result<(DocumentRow, VersionRow), ApiError> {
    let doc: Option<DocumentRow> = sqlx::query_as(safe_sql(format!(
        "SELECT {DOC_COLS} FROM documents WHERE id=$1 AND tenant_id=$2 AND user_id=$3"
    )))
    .bind(doc_id)
    .bind(&actor.tenant_id)
    .bind(actor.user_id.to_string())
    .fetch_optional(&state.pool)
    .await?;
    let doc = doc.ok_or_else(|| ApiError::not_found("document not found"))?;
    if let Some(req_space) = req.space_id {
        spaces::validate_space(state, actor, req_space).await?;
        if req_space != doc.space_id {
            return Err(ApiError::Conflict(
                "document belongs to another space".into(),
            ));
        }
    }
    let old_version: Option<VersionRow> = sqlx::query_as(safe_sql(format!(
        "SELECT {VERSION_COLS} FROM document_versions WHERE doc_id=$1 AND version=$2 AND tenant_id=$3"
    )))
    .bind(doc_id)
    .bind(doc.current_version)
    .bind(&actor.tenant_id)
    .fetch_optional(&state.pool)
    .await?;
    let old_version =
        old_version.ok_or_else(|| ApiError::Internal("current version missing".into()))?;

    let input = build_doc_input(req.content.as_deref(), req.chunks.as_deref(), state)?;
    let new_from = match req
        .valid_from
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(s) => crate::ids::parse_rfc3339(s)
            .ok_or_else(|| ApiError::validation("valid_from must be an RFC 3339 timestamp"))?,
        None => OffsetDateTime::now_utc(),
    };
    if new_from <= old_version.valid_from {
        return Err(ApiError::Superseded(
            "new version valid_from must be after the current version's valid_from".into(),
        ));
    }
    if let Some(to) = old_version.valid_to {
        if new_from >= to {
            return Err(ApiError::Superseded(
                "current version is no longer open for replacement".into(),
            ));
        }
    }

    let old_chunks: Vec<ChunkRow> = sqlx::query_as(safe_sql(format!(
        "SELECT {CHUNK_COLS} FROM chunks WHERE doc_version_id=$1 AND tenant_id=$2 ORDER BY chunk_no ASC"
    )))
    .bind(old_version.id)
    .bind(&actor.tenant_id)
    .fetch_all(&state.pool)
    .await?;

    // Reuse dense vectors for chunks whose content hash is unchanged.
    let mut old_by_hash: HashMap<Vec<u8>, Uuid> = HashMap::new();
    for c in &old_chunks {
        old_by_hash.entry(c.sha256.clone()).or_insert(c.id);
    }
    let candidate_ids: Vec<Uuid> = input
        .chunks
        .iter()
        .filter_map(|s| old_by_hash.get(&s.sha256).copied())
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let mut reused: HashMap<Uuid, Vec<f32>> = if candidate_ids.is_empty() {
        HashMap::new()
    } else {
        vectors::retrieve_vectors(state, &candidate_ids)
            .await
            .unwrap_or_default()
    };
    reused.retain(|_, v| v.len() == state.config.embedding_dim);

    let mut dense_slots: Vec<Option<Vec<f32>>> = input
        .chunks
        .iter()
        .map(|s| {
            old_by_hash
                .get(&s.sha256)
                .and_then(|id| reused.get(id).cloned())
        })
        .collect();
    let missing: Vec<usize> = dense_slots
        .iter()
        .enumerate()
        .filter_map(|(i, d)| if d.is_none() { Some(i) } else { None })
        .collect();
    if !missing.is_empty() {
        let texts: Vec<String> = missing
            .iter()
            .map(|i| input.chunks[*i].text.clone())
            .collect();
        let vecs = state.embedder.embed_batched(&texts).await.map_err(|e| {
            state
                .metrics
                .inc("indexing_failures_total", &[("store", "embedder")]);
            tracing::warn!(error = %e, "embedding failed during document version");
            ApiError::IndexingUnavailable("embedding service unavailable".into())
        })?;
        if vecs.len() != missing.len() || vecs.iter().any(|v| v.len() != state.config.embedding_dim)
        {
            return Err(ApiError::IndexingUnavailable(
                "embedding response shape mismatch".into(),
            ));
        }
        for (slot, v) in missing.into_iter().zip(vecs) {
            dense_slots[slot] = Some(v);
        }
    }
    let dense_vecs: Vec<Vec<f32>> = dense_slots
        .into_iter()
        .map(|d| d.ok_or_else(|| ApiError::Internal("missing embedding".into())))
        .collect::<Result<Vec<_>, _>>()?;

    let new_version_id = new_id();
    let new_version_no = old_version.version + 1;
    let now = OffsetDateTime::now_utc();
    let new_version = VersionRow {
        id: new_version_id,
        doc_id,
        tenant_id: actor.tenant_id.clone(),
        user_id: actor.user_id.to_string(),
        version: new_version_no,
        title: old_version.title.clone(),
        mime: old_version.mime.clone(),
        content: input.content.clone(),
        sha256: sha256_bytes(input.content.as_bytes()),
        valid_from: new_from,
        valid_to: None,
        created_at: now,
    };
    let chunk_rows: Vec<ChunkRow> = input
        .chunks
        .iter()
        .map(|spec| ChunkRow {
            id: new_id(),
            doc_version_id: new_version_id,
            tenant_id: actor.tenant_id.clone(),
            chunk_no: spec.chunk_no,
            section: spec.section.clone(),
            text: spec.text.clone(),
            sha256: spec.sha256.clone(),
        })
        .collect();

    {
        let mut tx = state.pool.begin().await?;
        let updated = sqlx::query(
            "UPDATE document_versions SET valid_to=$1 WHERE id=$2 AND valid_to IS NULL",
        )
        .bind(new_from)
        .bind(old_version.id)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            return Err(ApiError::Superseded("version changed concurrently".into()));
        }
        sqlx::query(
            "INSERT INTO document_versions (id, doc_id, tenant_id, user_id, version, title, mime, content, sha256, valid_from, valid_to) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,NULL)",
        )
        .bind(new_version_id)
        .bind(doc_id)
        .bind(&actor.tenant_id)
        .bind(actor.user_id.to_string())
        .bind(new_version_no)
        .bind(&new_version.title)
        .bind(&new_version.mime)
        .bind(&new_version.content)
        .bind(&new_version.sha256)
        .bind(new_from)
        .execute(&mut *tx)
        .await?;
        for c in &chunk_rows {
            sqlx::query(
                "INSERT INTO chunks (id, doc_version_id, tenant_id, chunk_no, section, text, sha256) VALUES ($1,$2,$3,$4,$5,$6,$7)",
            )
            .bind(c.id)
            .bind(c.doc_version_id)
            .bind(&c.tenant_id)
            .bind(c.chunk_no)
            .bind(&c.section)
            .bind(&c.text)
            .bind(&c.sha256)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query("UPDATE documents SET current_version=$1 WHERE id=$2")
            .bind(new_version_no)
            .bind(doc_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }

    let points: Vec<PointInput> = chunk_rows
        .iter()
        .zip(dense_vecs)
        .map(|(c, dense)| PointInput {
            id: c.id,
            dense,
            sparse: sparse_bm25(&c.text),
            payload: chunk_payload(
                &actor.tenant_id,
                &actor.user_id.to_string(),
                doc.space_id,
                doc_id,
                new_version_id,
                c,
                new_from,
                None,
            ),
        })
        .collect();

    if let Err(e) = vectors::upsert_points(state, &points).await {
        rollback_new_version(state, &doc, &old_version, new_version_id).await;
        cleanup::enqueue_qdrant_filter(
            &state.pool,
            &actor.tenant_id,
            json!({"must": [{"key": "doc_version_id", "match": {"value": new_version_id.to_string()}}]}),
        )
        .await;
        return Err(e);
    }

    let old_chunk_ids: Vec<Uuid> = old_chunks.iter().map(|c| c.id).collect();
    if let Err(e) = vectors::set_payload(
        state,
        &old_chunk_ids,
        json!({"valid_to_ts": new_from.unix_timestamp()}),
    )
    .await
    {
        let new_chunk_ids: Vec<Uuid> = chunk_rows.iter().map(|c| c.id).collect();
        let _ = vectors::delete_points(state, &new_chunk_ids).await;
        rollback_new_version(state, &doc, &old_version, new_version_id).await;
        let restore_to = old_version
            .valid_to
            .map(|t| t.unix_timestamp())
            .unwrap_or(FAR_FUTURE_TS);
        let _ =
            vectors::set_payload(state, &old_chunk_ids, json!({"valid_to_ts": restore_to})).await;
        cleanup::enqueue_qdrant_filter(
            &state.pool,
            &actor.tenant_id,
            json!({"must": [{"key": "doc_version_id", "match": {"value": new_version_id.to_string()}}]}),
        )
        .await;
        return Err(e);
    }

    let mut new_doc = doc;
    new_doc.current_version = new_version_no;
    audit(
        &state.pool,
        &actor.tenant_id,
        &actor.actor_email,
        "document.version.create",
        Some(&doc_id.to_string()),
        json!({"user_id": actor.user_id, "version": new_version_no, "chunks": chunk_rows.len()}),
    )
    .await;
    Ok((new_doc, new_version))
}

fn parse_valid_from(raw: Option<&str>) -> Result<Option<OffsetDateTime>, ApiError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => crate::ids::parse_rfc3339(s)
            .map(Some)
            .ok_or_else(|| ApiError::validation("valid_from must be an RFC 3339 timestamp")),
        None => Ok(None),
    }
}

pub async fn ensure_embedding_available(
    state: &AppState,
    texts: &[String],
) -> Result<(), ApiError> {
    if texts.is_empty() {
        return Ok(());
    }
    let vecs = state.embedder.embed_batched(texts).await.map_err(|e| {
        state
            .metrics
            .inc("indexing_failures_total", &[("store", "embedder")]);
        tracing::warn!(error = %e, "embedding failed during document batch");
        ApiError::IndexingUnavailable("embedding service unavailable".into())
    })?;
    if vecs.len() != texts.len() || vecs.iter().any(|v| v.len() != state.config.embedding_dim) {
        return Err(ApiError::IndexingUnavailable(
            "embedding response shape mismatch".into(),
        ));
    }
    Ok(())
}

pub struct PreparedDocCreate {
    pub doc: DocumentRow,
    pub version: VersionRow,
    pub chunks: Vec<ChunkRow>,
}

pub async fn prepare_document_create(
    state: &AppState,
    actor: &AuthUser,
    req: &CreateDocumentRequest,
    fallback_space: Option<Uuid>,
    now: OffsetDateTime,
) -> Result<PreparedDocCreate, ApiError> {
    let title = validate_title(&req.title)?;
    let mime = validate_mime(req.mime.as_deref())?;
    let input = build_doc_input(req.content.as_deref(), req.chunks.as_deref(), state)?;
    let space_id = spaces::resolve_item_space(state, actor, req.space_id, fallback_space).await?;
    let valid_from = parse_valid_from(req.valid_from.as_deref())?.unwrap_or(now);
    let doc_id = new_id();
    let version_id = new_id();
    let doc = DocumentRow {
        id: doc_id,
        tenant_id: actor.tenant_id.clone(),
        user_id: actor.user_id.to_string(),
        space_id,
        current_version: 1,
        created_at: now,
    };
    let version = VersionRow {
        id: version_id,
        doc_id,
        tenant_id: actor.tenant_id.clone(),
        user_id: actor.user_id.to_string(),
        version: 1,
        title,
        mime,
        sha256: sha256_bytes(input.content.as_bytes()),
        content: input.content,
        valid_from,
        valid_to: None,
        created_at: now,
    };
    let chunks: Vec<ChunkRow> = input
        .chunks
        .into_iter()
        .map(|spec| ChunkRow {
            id: new_id(),
            doc_version_id: version_id,
            tenant_id: actor.tenant_id.clone(),
            chunk_no: spec.chunk_no,
            section: spec.section,
            text: spec.text,
            sha256: spec.sha256,
        })
        .collect();
    Ok(PreparedDocCreate {
        doc,
        version,
        chunks,
    })
}

fn version_summary(v: &VersionRow, current_version: i32) -> Value {
    json!({
        "id": v.id,
        "version": v.version,
        "title": v.title,
        "mime": v.mime,
        "valid_from": rfc3339(v.valid_from),
        "valid_to": v.valid_to.map(rfc3339),
        "created_at": rfc3339(v.created_at),
        "current": v.version == current_version,
    })
}

fn chunks_summary(chunks: &[ChunkRow]) -> Vec<Value> {
    chunks
        .iter()
        .map(|c| {
            json!({
                "id": c.id,
                "chunk_no": c.chunk_no,
                "section": c.section,
                "text": c.text,
                "sha256": hex::encode(&c.sha256),
            })
        })
        .collect()
}

fn document_detail_json(
    doc: &DocumentRow,
    version: &VersionRow,
    chunks: &[ChunkRow],
    versions: &[VersionRow],
    as_of: OffsetDateTime,
) -> Value {
    let is_valid =
        version.valid_from <= as_of && version.valid_to.map(|t| as_of < t).unwrap_or(true);
    json!({
        "id": doc.id,
        "space_id": doc.space_id,
        "title": version.title,
        "mime": version.mime,
        "current_version": doc.current_version,
        "version": version.version,
        "status": if version.version == doc.current_version { "current" } else { "historical" },
        "valid": {
            "from": rfc3339(version.valid_from),
            "to": version.valid_to.map(rfc3339),
            "as_of": rfc3339(as_of),
            "is_valid": is_valid,
        },
        "content": version.content,
        "chunks": chunks_summary(chunks),
        "versions": versions.iter().map(|v| version_summary(v, doc.current_version)).collect::<Vec<_>>(),
    })
}

pub fn prepared_document_detail(p: &PreparedDocCreate, as_of: OffsetDateTime) -> Value {
    document_detail_json(
        &p.doc,
        &p.version,
        &p.chunks,
        std::slice::from_ref(&p.version),
        as_of,
    )
}

pub async fn insert_prepared_documents_tx(
    tx: &mut Transaction<'_, Postgres>,
    prepared: &[PreparedDocCreate],
) -> Result<(), ApiError> {
    for p in prepared {
        sqlx::query(
            "INSERT INTO documents (id, tenant_id, user_id, space_id, current_version, created_at) VALUES ($1,$2,$3,$4,$5,$6)",
        )
        .bind(p.doc.id)
        .bind(&p.doc.tenant_id)
        .bind(&p.doc.user_id)
        .bind(p.doc.space_id)
        .bind(p.doc.current_version)
        .bind(p.doc.created_at)
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "INSERT INTO document_versions (id, doc_id, tenant_id, user_id, version, title, mime, content, sha256, valid_from, valid_to, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
        )
        .bind(p.version.id)
        .bind(p.version.doc_id)
        .bind(&p.version.tenant_id)
        .bind(&p.version.user_id)
        .bind(p.version.version)
        .bind(&p.version.title)
        .bind(&p.version.mime)
        .bind(&p.version.content)
        .bind(&p.version.sha256)
        .bind(p.version.valid_from)
        .bind(p.version.valid_to)
        .bind(p.version.created_at)
        .execute(&mut **tx)
        .await?;
        for c in &p.chunks {
            sqlx::query(
                "INSERT INTO chunks (id, doc_version_id, tenant_id, chunk_no, section, text, sha256) VALUES ($1,$2,$3,$4,$5,$6,$7)",
            )
            .bind(c.id)
            .bind(c.doc_version_id)
            .bind(&c.tenant_id)
            .bind(c.chunk_no)
            .bind(&c.section)
            .bind(&c.text)
            .bind(&c.sha256)
            .execute(&mut **tx)
            .await?;
        }
    }
    Ok(())
}

pub async fn enqueue_document_upsert_tx(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
    version_ids: &[Uuid],
) -> Result<(), ApiError> {
    outbox::enqueue_tx(
        tx,
        tenant_id,
        "qdrant",
        "documents.upsert",
        json!({"version_ids": version_ids.iter().map(|u| u.to_string()).collect::<Vec<_>>()}),
    )
    .await
}

/// Create a bounded batch of documents atomically. Postgres rows, the
/// idempotency record, and Qdrant outbox entries commit in one transaction.
pub async fn create_documents_batch(
    state: &AppState,
    actor: &AuthUser,
    reqs: &[CreateDocumentRequest],
    batch_space: Option<Uuid>,
    idem: Option<IdempotencyMeta<'_>>,
) -> Result<Value, ApiError> {
    if reqs.is_empty() {
        return Err(ApiError::validation("documents must not be empty"));
    }
    if reqs.len() > MAX_DOCUMENT_BATCH {
        return Err(ApiError::validation(format!(
            "documents must not exceed {MAX_DOCUMENT_BATCH} items"
        )));
    }
    let now = OffsetDateTime::now_utc();
    let mut prepared = Vec::with_capacity(reqs.len());
    let mut texts = Vec::new();
    for req in reqs {
        let p = prepare_document_create(state, actor, req, batch_space, now).await?;
        texts.extend(p.chunks.iter().map(|c| c.text.clone()));
        prepared.push(p);
    }
    if texts.len() > MAX_BATCH_CHUNKS {
        return Err(ApiError::PayloadTooLarge(format!(
            "batch exceeds MAX_BATCH_CHUNKS ({MAX_BATCH_CHUNKS})"
        )));
    }
    ensure_embedding_available(state, &texts).await?;

    let items: Vec<Value> = prepared
        .iter()
        .map(|p| prepared_document_detail(p, now))
        .collect();
    let response = json!({"documents": items, "count": items.len()});
    let all_versions: Vec<Uuid> = prepared.iter().map(|p| p.version.id).collect();

    let mut tx = state.pool.begin().await?;
    insert_prepared_documents_tx(&mut tx, &prepared).await?;
    enqueue_document_upsert_tx(&mut tx, &actor.tenant_id, &all_versions).await?;
    if let Some(meta) = &idem {
        idempotency::store_tx(&mut tx, meta, &response).await?;
    }
    tx.commit().await?;

    for _ in &prepared {
        state.metrics.inc("documents_created_total", &[]);
    }
    audit(
        &state.pool,
        &actor.tenant_id,
        &actor.actor_email,
        "document.batch_create",
        None,
        json!({"count": prepared.len(), "user_id": actor.user_id}),
    )
    .await;
    Ok(response)
}

/// Add one or more versions to a document atomically. Versions are applied in
/// request order and must have strictly increasing `valid_from`.
pub async fn add_document_versions_batch(
    state: &AppState,
    actor: &AuthUser,
    doc_id: Uuid,
    reqs: &[AddVersionRequest],
    space_filter: Option<Uuid>,
    idem: Option<IdempotencyMeta<'_>>,
) -> Result<Value, ApiError> {
    if reqs.is_empty() {
        return Err(ApiError::validation("versions must not be empty"));
    }
    if reqs.len() > MAX_VERSION_BATCH {
        return Err(ApiError::validation(format!(
            "versions must not exceed {MAX_VERSION_BATCH} items"
        )));
    }
    let space_filter = match space_filter {
        Some(id) => Some(
            spaces::resolve_read_space(state, actor, Some(id))
                .await?
                .unwrap_or(id),
        ),
        None => None,
    };
    let doc: Option<DocumentRow> = sqlx::query_as(safe_sql(format!(
        "SELECT {DOC_COLS} FROM documents WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND ($4::uuid IS NULL OR space_id=$4)"
    )))
    .bind(doc_id)
    .bind(&actor.tenant_id)
    .bind(actor.user_id.to_string())
    .bind(space_filter)
    .fetch_optional(&state.pool)
    .await?;
    let doc = doc.ok_or_else(|| ApiError::not_found("document not found"))?;
    let existing: Vec<VersionRow> = sqlx::query_as(safe_sql(format!(
        "SELECT {VERSION_COLS} FROM document_versions WHERE doc_id=$1 AND tenant_id=$2 ORDER BY version ASC"
    )))
    .bind(doc_id)
    .bind(&actor.tenant_id)
    .fetch_all(&state.pool)
    .await?;
    let current: VersionRow = existing
        .iter()
        .find(|v| v.version == doc.current_version)
        .cloned()
        .ok_or_else(|| ApiError::Internal("current version missing".into()))?;

    let now = OffsetDateTime::now_utc();
    let mut prepared_versions: Vec<(VersionRow, Vec<ChunkRow>)> = Vec::new();
    let mut all_texts: Vec<String> = Vec::new();
    let mut prev = current.clone();
    for req in reqs {
        if let Some(req_space) = req.space_id {
            spaces::validate_space(state, actor, req_space).await?;
            if req_space != doc.space_id {
                return Err(ApiError::Conflict(
                    "document belongs to another space".into(),
                ));
            }
        }
        let input = build_doc_input(req.content.as_deref(), req.chunks.as_deref(), state)?;
        let new_from =
            parse_valid_from(req.valid_from.as_deref())?.unwrap_or_else(OffsetDateTime::now_utc);
        if new_from <= prev.valid_from {
            return Err(ApiError::Superseded(
                "new version valid_from must be after the current version's valid_from".into(),
            ));
        }
        if let Some(to) = prev.valid_to {
            if new_from >= to {
                return Err(ApiError::Superseded(
                    "current version is no longer open for replacement".into(),
                ));
            }
        }
        let new_version_id = new_id();
        let new_version_no = prev.version + 1;
        let version = VersionRow {
            id: new_version_id,
            doc_id,
            tenant_id: actor.tenant_id.clone(),
            user_id: actor.user_id.to_string(),
            version: new_version_no,
            title: current.title.clone(),
            mime: current.mime.clone(),
            content: input.content.clone(),
            sha256: sha256_bytes(input.content.as_bytes()),
            valid_from: new_from,
            valid_to: None,
            created_at: now,
        };
        let chunks: Vec<ChunkRow> = input
            .chunks
            .into_iter()
            .map(|spec| ChunkRow {
                id: new_id(),
                doc_version_id: new_version_id,
                tenant_id: actor.tenant_id.clone(),
                chunk_no: spec.chunk_no,
                section: spec.section,
                text: spec.text,
                sha256: spec.sha256,
            })
            .collect();
        all_texts.extend(chunks.iter().map(|c| c.text.clone()));
        prev = version.clone();
        prepared_versions.push((version, chunks));
    }
    if all_texts.len() > MAX_BATCH_CHUNKS {
        return Err(ApiError::PayloadTooLarge(format!(
            "batch exceeds MAX_BATCH_CHUNKS ({MAX_BATCH_CHUNKS})"
        )));
    }
    ensure_embedding_available(state, &all_texts).await?;

    // Build the final versions list for the response (prior versions plus new chain).
    let first_new_from = prepared_versions
        .first()
        .map(|(v, _)| v.valid_from)
        .unwrap_or(now);
    let mut versions_after: Vec<VersionRow> = existing.clone();
    if let Some(v) = versions_after
        .iter_mut()
        .find(|v| v.version == doc.current_version)
    {
        v.valid_to = Some(first_new_from);
    }
    for i in 0..prepared_versions.len() {
        let mut v = prepared_versions[i].0.clone();
        if i + 1 < prepared_versions.len() {
            v.valid_to = Some(prepared_versions[i + 1].0.valid_from);
        }
        versions_after.push(v);
    }
    let final_doc = DocumentRow {
        current_version: prev.version,
        ..doc.clone()
    };
    let (final_version, final_chunks) = prepared_versions
        .last()
        .cloned()
        .ok_or_else(|| ApiError::Internal("no versions prepared".into()))?;
    let response = document_detail_json(
        &final_doc,
        &final_version,
        &final_chunks,
        &versions_after,
        now,
    );
    let outbox_version_ids: Vec<Uuid> = std::iter::once(current.id)
        .chain(prepared_versions.iter().map(|(v, _)| v.id))
        .collect();

    let mut tx = state.pool.begin().await?;
    let mut closed_version_id = current.id;
    let mut closed_expected_version = current.version;
    for (version, chunks) in &prepared_versions {
        let closed = sqlx::query(
            "UPDATE document_versions SET valid_to=$1 WHERE id=$2 AND tenant_id=$3 AND valid_to IS NULL",
        )
        .bind(version.valid_from)
        .bind(closed_version_id)
        .bind(&actor.tenant_id)
        .execute(&mut *tx)
        .await?;
        if closed.rows_affected() == 0 {
            return Err(ApiError::Superseded("version changed concurrently".into()));
        }
        sqlx::query(
            "INSERT INTO document_versions (id, doc_id, tenant_id, user_id, version, title, mime, content, sha256, valid_from, valid_to, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,NULL,$11)",
        )
        .bind(version.id)
        .bind(doc_id)
        .bind(&actor.tenant_id)
        .bind(actor.user_id.to_string())
        .bind(version.version)
        .bind(&version.title)
        .bind(&version.mime)
        .bind(&version.content)
        .bind(&version.sha256)
        .bind(version.valid_from)
        .bind(version.created_at)
        .execute(&mut *tx)
        .await?;
        for c in chunks {
            sqlx::query(
                "INSERT INTO chunks (id, doc_version_id, tenant_id, chunk_no, section, text, sha256) VALUES ($1,$2,$3,$4,$5,$6,$7)",
            )
            .bind(c.id)
            .bind(c.doc_version_id)
            .bind(&c.tenant_id)
            .bind(c.chunk_no)
            .bind(&c.section)
            .bind(&c.text)
            .bind(&c.sha256)
            .execute(&mut *tx)
            .await?;
        }
        let updated_doc = sqlx::query(
            "UPDATE documents SET current_version=$1 WHERE id=$2 AND tenant_id=$3 AND user_id=$4 AND current_version=$5",
        )
        .bind(version.version)
        .bind(doc_id)
        .bind(&actor.tenant_id)
        .bind(actor.user_id.to_string())
        .bind(closed_expected_version)
        .execute(&mut *tx)
        .await?;
        if updated_doc.rows_affected() == 0 {
            return Err(ApiError::Superseded("version changed concurrently".into()));
        }
        closed_version_id = version.id;
        closed_expected_version = version.version;
    }
    enqueue_document_upsert_tx(&mut tx, &actor.tenant_id, &outbox_version_ids).await?;
    if let Some(meta) = &idem {
        idempotency::store_tx(&mut tx, meta, &response).await?;
    }
    tx.commit().await?;

    audit(
        &state.pool,
        &actor.tenant_id,
        &actor.actor_email,
        "document.version.batch_create",
        Some(&doc_id.to_string()),
        json!({"user_id": actor.user_id, "versions": prepared_versions.len(), "chunks": all_texts.len()}),
    )
    .await;
    Ok(response)
}

pub async fn delete_documents_batch(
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
    if ids.len() > MAX_DOCUMENT_BATCH {
        return Err(ApiError::validation(format!(
            "ids must not exceed {MAX_DOCUMENT_BATCH} items"
        )));
    }
    let mut seen: HashSet<Uuid> = HashSet::new();
    for id in ids {
        if !seen.insert(*id) {
            return Err(ApiError::validation("ids must be unique"));
        }
    }
    let found: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT id FROM documents WHERE id = ANY($1) AND tenant_id=$2 AND user_id=$3 AND ($4::uuid IS NULL OR space_id=$4)",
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
            "documents not found: {}",
            missing.join(", ")
        )));
    }
    let results: Vec<Value> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| json!({"index": i, "id": id, "status": "deleted"}))
        .collect();
    let response = json!({"results": results, "batch_id": batch_id, "deleted": ids.len()});
    let filter = json!({"must": [{"key": "doc_id", "match": {"any": ids.iter().map(|u| u.to_string()).collect::<Vec<_>>()}}]});
    let mut tx = state.pool.begin().await?;
    let res =
        sqlx::query("DELETE FROM documents WHERE id = ANY($1) AND tenant_id=$2 AND user_id=$3 AND ($4::uuid IS NULL OR space_id=$4)")
            .bind(ids)
            .bind(&actor.tenant_id)
            .bind(actor.user_id.to_string())
            .bind(space_filter)
            .execute(&mut *tx)
            .await?;
    if res.rows_affected() != ids.len() as u64 {
        return Err(ApiError::Internal(
            "concurrent document delete affected unexpected rows".into(),
        ));
    }
    cleanup::enqueue_tx(
        &mut tx,
        &actor.tenant_id,
        "qdrant",
        json!({"filter": filter}),
    )
    .await?;
    if let Some(meta) = &idem {
        idempotency::store_tx(&mut tx, meta, &response).await?;
    }
    tx.commit().await?;
    for _ in ids {
        state.metrics.inc("documents_deleted_total", &[]);
    }
    audit(
        &state.pool,
        &actor.tenant_id,
        &actor.actor_email,
        "document.batch_delete",
        None,
        json!({"count": ids.len(), "user_id": actor.user_id}),
    )
    .await;
    Ok(response)
}

/// Rebuild Qdrant points for every chunk of a document version from Postgres.
/// Used by the outbox worker for bulk creates and superseded versions.
pub async fn reindex_version_chunks(
    state: &AppState,
    tenant_id: &str,
    version_id: Uuid,
) -> Result<(), ApiError> {
    let version: Option<VersionRow> = sqlx::query_as(safe_sql(format!(
        "SELECT {VERSION_COLS} FROM document_versions WHERE id=$1 AND tenant_id=$2"
    )))
    .bind(version_id)
    .bind(tenant_id)
    .fetch_optional(&state.pool)
    .await?;
    let Some(version) = version else {
        return Ok(());
    };
    let space_id: Option<Uuid> =
        sqlx::query_scalar("SELECT space_id FROM documents WHERE id=$1 AND tenant_id=$2")
            .bind(version.doc_id)
            .bind(tenant_id)
            .fetch_optional(&state.pool)
            .await?;
    let Some(space_id) = space_id else {
        return Ok(());
    };
    let chunks: Vec<ChunkRow> = sqlx::query_as(safe_sql(format!(
        "SELECT {CHUNK_COLS} FROM chunks WHERE doc_version_id=$1 AND tenant_id=$2 ORDER BY chunk_no ASC"
    )))
    .bind(version_id)
    .bind(tenant_id)
    .fetch_all(&state.pool)
    .await?;
    if chunks.is_empty() {
        return Ok(());
    }
    let texts: Vec<String> = chunks.iter().map(|c| c.text.clone()).collect();
    let dense_vecs = state.embedder.embed_batched(&texts).await.map_err(|e| {
        state
            .metrics
            .inc("indexing_failures_total", &[("store", "embedder")]);
        ApiError::IndexingUnavailable(format!("embedding service unavailable: {e}"))
    })?;
    if dense_vecs.len() != chunks.len()
        || dense_vecs
            .iter()
            .any(|v| v.len() != state.config.embedding_dim)
    {
        return Err(ApiError::IndexingUnavailable(
            "embedding response shape mismatch".into(),
        ));
    }
    let points: Vec<PointInput> = chunks
        .iter()
        .zip(dense_vecs)
        .map(|(c, dense)| PointInput {
            id: c.id,
            dense,
            sparse: sparse_bm25(&c.text),
            payload: chunk_payload(
                tenant_id,
                &version.user_id,
                space_id,
                version.doc_id,
                version.id,
                c,
                version.valid_from,
                version.valid_to,
            ),
        })
        .collect();
    vectors::upsert_points(state, &points).await
}

pub struct ListDocsParams {
    pub space_id: Option<Uuid>,
    pub limit: usize,
    pub offset: usize,
}

pub async fn list_documents(
    state: &AppState,
    actor: &AuthUser,
    p: &ListDocsParams,
) -> Result<(Vec<Value>, bool), ApiError> {
    #[derive(sqlx::FromRow)]
    struct Row {
        id: Uuid,
        space_id: Uuid,
        title: String,
        mime: String,
        current_version: i32,
        created_at: OffsetDateTime,
        valid_from: OffsetDateTime,
        valid_to: Option<OffsetDateTime>,
        updated_at: OffsetDateTime,
    }
    let rows: Vec<Row> = sqlx::query_as(
        r#"
        SELECT d.id, d.space_id, v.title, v.mime, d.current_version, d.created_at,
               v.valid_from, v.valid_to, v.created_at AS updated_at
        FROM documents d
        JOIN document_versions v ON v.doc_id = d.id AND v.version = d.current_version
        WHERE d.tenant_id=$1 AND d.user_id=$2
          AND ($5::uuid IS NULL OR d.space_id=$5)
        ORDER BY d.created_at DESC, d.id DESC
        LIMIT $3 OFFSET $4
        "#,
    )
    .bind(&actor.tenant_id)
    .bind(actor.user_id.to_string())
    .bind((p.limit + 1) as i64)
    .bind(p.offset as i64)
    .bind(p.space_id)
    .fetch_all(&state.pool)
    .await?;
    let has_more = rows.len() > p.limit;
    let mut out = Vec::new();
    for r in rows.into_iter().take(p.limit) {
        out.push(json!({
            "id": r.id,
            "space_id": r.space_id,
            "title": r.title,
            "mime": r.mime,
            "current_version": r.current_version,
            "created_at": rfc3339(r.created_at),
            "valid_from": rfc3339(r.valid_from),
            "valid_to": r.valid_to.map(rfc3339),
            "updated_at": rfc3339(r.updated_at),
        }));
    }
    Ok((out, has_more))
}

async fn load_version(
    state: &AppState,
    doc: &DocumentRow,
    version: Option<i32>,
    as_of: Option<OffsetDateTime>,
) -> Result<VersionRow, ApiError> {
    if let Some(v) = version {
        if v <= 0 {
            return Err(ApiError::validation("version must be >= 1"));
        }
        let row: Option<VersionRow> = sqlx::query_as(safe_sql(format!(
            "SELECT {VERSION_COLS} FROM document_versions WHERE doc_id=$1 AND version=$2 AND tenant_id=$3"
        )))
        .bind(doc.id)
        .bind(v)
        .bind(&doc.tenant_id)
        .fetch_optional(&state.pool)
        .await?;
        return row.ok_or_else(|| ApiError::not_found("document version not found"));
    }
    if let Some(at) = as_of {
        let row: Option<VersionRow> = sqlx::query_as(safe_sql(format!(
            "SELECT {VERSION_COLS} FROM document_versions WHERE doc_id=$1 AND tenant_id=$2 AND valid_from <= $3 AND (valid_to IS NULL OR valid_to > $3) ORDER BY version DESC LIMIT 1"
        )))
        .bind(doc.id)
        .bind(&doc.tenant_id)
        .bind(at)
        .fetch_optional(&state.pool)
        .await?;
        return row.ok_or_else(|| ApiError::not_found("no document version valid at as_of"));
    }
    let row: Option<VersionRow> = sqlx::query_as(safe_sql(format!(
        "SELECT {VERSION_COLS} FROM document_versions WHERE doc_id=$1 AND version=$2 AND tenant_id=$3"
    )))
    .bind(doc.id)
    .bind(doc.current_version)
    .bind(&doc.tenant_id)
    .fetch_optional(&state.pool)
    .await?;
    row.ok_or_else(|| ApiError::Internal("current document version missing".into()))
}

pub struct DetailOptions {
    pub space_id: Option<Uuid>,
    pub version: Option<i32>,
    pub as_of: Option<OffsetDateTime>,
    pub include: Vec<String>,
    pub explicit_include: bool,
}

pub async fn document_detail(
    state: &AppState,
    actor: &AuthUser,
    doc_id: Uuid,
    opts: &DetailOptions,
) -> Result<Value, ApiError> {
    let doc: Option<DocumentRow> = sqlx::query_as(safe_sql(format!(
        "SELECT {DOC_COLS} FROM documents WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND ($4::uuid IS NULL OR space_id=$4)"
    )))
    .bind(doc_id)
    .bind(&actor.tenant_id)
    .bind(actor.user_id.to_string())
    .bind(opts.space_id)
    .fetch_optional(&state.pool)
    .await?;
    let doc = doc.ok_or_else(|| ApiError::not_found("document not found"))?;
    let version = load_version(state, &doc, opts.version, opts.as_of).await?;
    let inc = |f: &str| -> bool { !opts.explicit_include || opts.include.iter().any(|x| x == f) };
    let as_of = opts.as_of.unwrap_or_else(OffsetDateTime::now_utc);
    let mut obj = serde_json::Map::new();
    obj.insert("id".into(), json!(doc.id));
    if inc("space_id") {
        obj.insert("space_id".into(), json!(doc.space_id));
    }
    if inc("title") {
        obj.insert("title".into(), json!(version.title));
    }
    if inc("mime") {
        obj.insert("mime".into(), json!(version.mime));
    }
    if inc("current_version") {
        obj.insert("current_version".into(), json!(doc.current_version));
    }
    if inc("version") {
        obj.insert("version".into(), json!(version.version));
    }
    if inc("status") {
        let status = if version.version == doc.current_version {
            "current"
        } else {
            "historical"
        };
        obj.insert("status".into(), json!(status));
    }
    if inc("valid") {
        let is_valid =
            version.valid_from <= as_of && version.valid_to.map(|t| as_of < t).unwrap_or(true);
        obj.insert(
            "valid".into(),
            json!({
                "from": rfc3339(version.valid_from),
                "to": version.valid_to.map(rfc3339),
                "as_of": rfc3339(as_of),
                "is_valid": is_valid,
            }),
        );
    }
    if inc("content") {
        obj.insert("content".into(), json!(version.content));
    }
    if inc("chunks") {
        let chunks: Vec<ChunkRow> = sqlx::query_as(safe_sql(format!(
            "SELECT {CHUNK_COLS} FROM chunks WHERE doc_version_id=$1 AND tenant_id=$2 ORDER BY chunk_no ASC"
        )))
        .bind(version.id)
        .bind(&doc.tenant_id)
        .fetch_all(&state.pool)
        .await?;
        let items: Vec<Value> = chunks
            .iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "chunk_no": c.chunk_no,
                    "section": c.section,
                    "text": c.text,
                    "sha256": hex::encode(&c.sha256),
                })
            })
            .collect();
        obj.insert("chunks".into(), json!(items));
    }
    if inc("versions") {
        let versions: Vec<VersionRow> = sqlx::query_as(safe_sql(format!(
            "SELECT {VERSION_COLS} FROM document_versions WHERE doc_id=$1 AND tenant_id=$2 ORDER BY version ASC"
        )))
        .bind(doc.id)
        .bind(&doc.tenant_id)
        .fetch_all(&state.pool)
        .await?;
        let items: Vec<Value> = versions
            .iter()
            .map(|v| {
                json!({
                    "id": v.id,
                    "version": v.version,
                    "title": v.title,
                    "mime": v.mime,
                    "valid_from": rfc3339(v.valid_from),
                    "valid_to": v.valid_to.map(rfc3339),
                    "created_at": rfc3339(v.created_at),
                    "current": v.version == doc.current_version,
                })
            })
            .collect();
        obj.insert("versions".into(), json!(items));
    }
    let _ = DOCUMENT_GET_INCLUDES;
    Ok(Value::Object(obj))
}

pub async fn delete_document(
    state: &AppState,
    actor: &AuthUser,
    doc_id: Uuid,
    space_filter: Option<Uuid>,
) -> Result<(), ApiError> {
    let doc: Option<(Uuid,)> =
        sqlx::query_as("SELECT id FROM documents WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND ($4::uuid IS NULL OR space_id=$4)")
            .bind(doc_id)
            .bind(&actor.tenant_id)
            .bind(actor.user_id.to_string())
            .bind(space_filter)
            .fetch_optional(&state.pool)
            .await?;
    if doc.is_none() {
        return Err(ApiError::not_found("document not found"));
    }
    vectors::delete_by_filter(state, qdrant_doc_filter(doc_id)).await?;
    let res = sqlx::query("DELETE FROM documents WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND ($4::uuid IS NULL OR space_id=$4)")
        .bind(doc_id)
        .bind(&actor.tenant_id)
        .bind(actor.user_id.to_string())
        .bind(space_filter)
        .execute(&state.pool)
        .await;
    if res.is_err() {
        cleanup::enqueue_qdrant_filter(&state.pool, &actor.tenant_id, qdrant_doc_filter(doc_id))
            .await;
    }
    res?;
    state.metrics.inc("documents_deleted_total", &[]);
    audit(
        &state.pool,
        &actor.tenant_id,
        &actor.actor_email,
        "document.delete",
        Some(&doc_id.to_string()),
        json!({"user_id": actor.user_id}),
    )
    .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::embed::{EmbedderHandle, MockEmbedder};
    use std::sync::Arc;

    fn state() -> AppState {
        let cfg = Config::from_env().expect("cfg");
        let mock = Arc::new(MockEmbedder::new("mock", cfg.embedding_dim));
        let embedder = EmbedderHandle::new(mock, 64, 1000);
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://invalid:invalid@127.0.0.1:1/nope")
            .expect("lazy pool");
        let jwt = crate::jwt::JwtKeys::from_json(None, true).expect("jwt");
        AppState::new(pool, cfg, jwt, embedder, reqwest::Client::new())
    }

    #[tokio::test]
    async fn doc_input_rejects_missing_or_conflicting_fields() {
        let s = state();
        assert!(build_doc_input(None, None, &s).is_err());
        let chunks = vec![crate::models::ChunkInput {
            chunk_no: 0,
            text: "hi".into(),
            section: None,
        }];
        assert!(build_doc_input(Some("hi"), Some(&chunks), &s).is_err());
    }

    #[tokio::test]
    async fn doc_input_accepts_chunks_and_orders_them() {
        let s = state();
        let chunks = vec![
            crate::models::ChunkInput {
                chunk_no: 2,
                text: "second".into(),
                section: None,
            },
            crate::models::ChunkInput {
                chunk_no: 0,
                text: "first".into(),
                section: Some(" A ".into()),
            },
        ];
        let input = build_doc_input(None, Some(&chunks), &s).unwrap();
        assert_eq!(input.chunks.len(), 2);
        assert_eq!(input.chunks[0].chunk_no, 0);
        assert_eq!(input.chunks[0].section.as_deref(), Some("A"));
        assert_eq!(input.content, "first\n\nsecond");
        assert_eq!(input.chunks[0].sha256, sha256_bytes(b"first"));
    }

    #[tokio::test]
    async fn doc_input_rejects_duplicate_chunk_numbers() {
        let s = state();
        let chunks = vec![
            crate::models::ChunkInput {
                chunk_no: 1,
                text: "a".into(),
                section: None,
            },
            crate::models::ChunkInput {
                chunk_no: 1,
                text: "b".into(),
                section: None,
            },
        ];
        assert!(build_doc_input(None, Some(&chunks), &s).is_err());
    }

    #[test]
    fn title_and_mime_validation() {
        assert!(validate_title("  ").is_err());
        assert_eq!(validate_title(" Doc ").unwrap(), "Doc");
        assert_eq!(validate_mime(None).unwrap(), "text/markdown");
        assert!(validate_mime(Some("bad mime")).is_err());
    }
}
