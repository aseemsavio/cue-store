use serde_json::{json, Value};
use sqlx::QueryBuilder;
use std::collections::{HashMap, HashSet};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::auth::{AppState, AuthUser};
use crate::cursor;
use crate::db::safe_sql;
use crate::embed::{sparse_bm25, tokenize};
use crate::entity;
use crate::error::ApiError;
use crate::graph;
use crate::ids::rfc3339;
use crate::memories::{self, MemoryRow};
use crate::models::{
    includes_from_vec, parse_time_field, FiltersInput, QueryRequest, MEMORY_KINDS, QUERY_INCLUDES,
};
use crate::vectors::{self, scope_filter};

pub const QUERY_MEMORY_FIELDS: &[&str] = &[
    "kind",
    "text",
    "triple",
    "valid",
    "superseded_by",
    "source",
    "created_at",
];

const CHUNK_HIT_COLS: &str = "c.id AS id, c.doc_version_id AS doc_version_id, c.tenant_id AS tenant_id, c.chunk_no AS chunk_no, c.section AS section, c.text AS text, c.sha256 AS sha256, v.doc_id AS doc_id, v.version AS version, v.title AS title, v.valid_from AS valid_from, v.valid_to AS valid_to";

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ChunkHit {
    pub id: Uuid,
    pub doc_version_id: Uuid,
    #[allow(dead_code)]
    pub tenant_id: String,
    pub chunk_no: i32,
    pub section: Option<String>,
    pub text: String,
    #[allow(dead_code)]
    pub sha256: Vec<u8>,
    pub doc_id: Uuid,
    pub version: i32,
    pub title: String,
    pub valid_from: OffsetDateTime,
    pub valid_to: Option<OffsetDateTime>,
}

#[derive(Debug, Clone)]
struct PreparedFilters {
    kinds: Option<Vec<String>>,
    predicate: Option<String>,
    entity_id: Option<Uuid>,
    entity_not_found: bool,
    source: Option<String>,
    ids: Option<Vec<Uuid>>,
    memory_only: bool,
}

impl PreparedFilters {
    fn matches_memory(&self, row: &MemoryRow) -> bool {
        if let Some(kinds) = &self.kinds {
            if !kinds.iter().any(|k| k == &row.kind) {
                return false;
            }
        }
        if let Some(pred) = &self.predicate {
            if row.predicate.as_deref() != Some(pred.as_str()) {
                return false;
            }
        }
        if let Some(eid) = self.entity_id {
            if row.subject_id != Some(eid) && row.object_id != Some(eid) {
                return false;
            }
        }
        if let Some(src) = &self.source {
            if row.source.as_deref() != Some(src.as_str()) {
                return false;
            }
        }
        if let Some(ids) = &self.ids {
            if !ids.contains(&row.id) {
                return false;
            }
        }
        true
    }
    fn matches_chunk(&self, row: &ChunkHit) -> bool {
        if self.memory_only {
            return false;
        }
        if let Some(ids) = &self.ids {
            if !ids.contains(&row.id) && !ids.contains(&row.doc_id) {
                return false;
            }
        }
        true
    }
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('%');
    for ch in s.chars() {
        if ch == '\\' || ch == '%' || ch == '_' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

async fn prepare_filters(
    state: &AppState,
    filters: Option<&FiltersInput>,
) -> Result<PreparedFilters, ApiError> {
    let f = match filters {
        None => {
            return Ok(PreparedFilters {
                kinds: None,
                predicate: None,
                entity_id: None,
                entity_not_found: false,
                source: None,
                ids: None,
                memory_only: false,
            })
        }
        Some(f) => f,
    };
    let kinds = match &f.kinds {
        None => None,
        Some(list) => {
            if list.is_empty() {
                return Err(ApiError::validation("kinds must not be empty"));
            }
            let mut out = Vec::new();
            for k in list {
                let k = k.trim().to_lowercase();
                if !MEMORY_KINDS.contains(&k.as_str()) {
                    return Err(ApiError::validation(format!("unknown memory kind: {k}")));
                }
                if !out.contains(&k) {
                    out.push(k);
                }
            }
            Some(out)
        }
    };
    let predicate = match &f.predicate {
        None => None,
        Some(p) if p.trim().is_empty() => None,
        Some(p) => Some(entity::canonical_predicate_read(&state.pool, p).await?),
    };
    let entity_not_found = false;
    // Entity filters are resolved with tenant scope in prepare_filters_scoped.
    let entity_id = None;
    let source = f
        .source
        .as_deref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let ids = f.ids.clone();
    let memory_only =
        kinds.is_some() || predicate.is_some() || f.entity.is_some() || source.is_some();
    Ok(PreparedFilters {
        kinds,
        predicate,
        entity_id,
        entity_not_found,
        source,
        ids,
        memory_only,
    })
}

async fn prepare_filters_scoped(
    state: &AppState,
    tenant_id: &str,
    filters: Option<&FiltersInput>,
) -> Result<PreparedFilters, ApiError> {
    let mut p = prepare_filters(state, filters).await?;
    if let Some(f) = filters {
        if let Some(raw) = &f.entity {
            let raw = raw.trim();
            if !raw.is_empty() {
                if let Ok(u) = Uuid::parse_str(raw) {
                    let row: Option<Uuid> =
                        sqlx::query_scalar("SELECT id FROM entities WHERE id=$1 AND tenant_id=$2")
                            .bind(u)
                            .bind(tenant_id)
                            .fetch_optional(&state.pool)
                            .await?;
                    if let Some(id) = row {
                        p.entity_id = Some(id);
                    } else {
                        p.entity_not_found = true;
                    }
                } else {
                    match entity::resolve_entity(&state.pool, tenant_id, raw, false).await? {
                        Some(e) => p.entity_id = Some(e.id),
                        None => {
                            p.entity_not_found = true;
                        }
                    }
                }
            }
        }
    }
    Ok(p)
}

async fn qdrant_filter(
    pf: &PreparedFilters,
    tenant_id: &str,
    user_id: &str,
    as_of: OffsetDateTime,
) -> Value {
    let mut extra: Vec<Value> = Vec::new();
    if pf.memory_only {
        extra.push(json!({"key": "kind", "match": {"value": "memory"}}));
    }
    if let Some(kinds) = &pf.kinds {
        extra.push(json!({"key": "memory_kind", "match": {"any": kinds}}));
    }
    if let Some(pred) = &pf.predicate {
        extra.push(json!({"key": "predicate", "match": {"value": pred}}));
    }
    if let Some(eid) = pf.entity_id {
        let e = eid.to_string();
        extra.push(json!({
            "should": [
                {"key": "subject_id", "match": {"value": e}},
                {"key": "object_id", "match": {"value": e}}
            ],
            "min_should": {"conditions": [], "min_count": 1}
        }));
    }
    if let Some(src) = &pf.source {
        extra.push(json!({"key": "source", "match": {"value": src}}));
    }
    if let Some(ids) = &pf.ids {
        extra.push(json!({"has_id": ids.iter().map(|u| u.to_string()).collect::<Vec<_>>()}));
    }
    scope_filter(tenant_id, user_id, as_of, extra)
}

async fn memories_by_ids(
    state: &AppState,
    actor: &AuthUser,
    ids: &[Uuid],
    as_of: OffsetDateTime,
    pf: &PreparedFilters,
) -> Result<HashMap<Uuid, MemoryRow>, ApiError> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let rows: Vec<MemoryRow> = sqlx::query_as(safe_sql(format!(
        "SELECT {} FROM memories WHERE tenant_id=$1 AND user_id=$2 AND id = ANY($3) AND valid_from <= $4 AND (valid_to IS NULL OR valid_to > $4)",
        memories::MEMORY_COLS
    )))
    .bind(&actor.tenant_id)
    .bind(actor.user_id.to_string())
    .bind(ids)
    .bind(as_of)
    .fetch_all(&state.pool)
    .await?;
    for r in rows {
        if pf.matches_memory(&r) {
            out.insert(r.id, r);
        }
    }
    Ok(out)
}

async fn chunks_by_ids(
    state: &AppState,
    actor: &AuthUser,
    ids: &[Uuid],
    as_of: OffsetDateTime,
    pf: &PreparedFilters,
) -> Result<HashMap<Uuid, ChunkHit>, ApiError> {
    let mut out = HashMap::new();
    if ids.is_empty() || pf.memory_only {
        return Ok(out);
    }
    let sql = format!(
        r#"SELECT {CHUNK_HIT_COLS}
           FROM chunks c
           JOIN document_versions v ON v.id = c.doc_version_id
           JOIN documents d ON d.id = v.doc_id
           WHERE c.tenant_id=$1 AND v.user_id=$2 AND d.user_id=$2
             AND c.id = ANY($3)
             AND v.valid_from <= $4 AND (v.valid_to IS NULL OR v.valid_to > $4)"#
    );
    let rows: Vec<ChunkHit> = sqlx::query_as(safe_sql(sql))
        .bind(&actor.tenant_id)
        .bind(actor.user_id.to_string())
        .bind(ids)
        .bind(as_of)
        .fetch_all(&state.pool)
        .await?;
    for r in rows {
        if pf.matches_chunk(&r) {
            out.insert(r.id, r);
        }
    }
    Ok(out)
}

fn push_memory_filters(qb: &mut QueryBuilder<sqlx::Postgres>, alias: &str, pf: &PreparedFilters) {
    if let Some(kinds) = &pf.kinds {
        qb.push(format!(" AND {alias}.kind = ANY("));
        qb.push_bind(kinds.clone());
        qb.push(")");
    }
    if let Some(pred) = &pf.predicate {
        qb.push(format!(" AND {alias}.predicate = "));
        qb.push_bind(pred.clone());
    }
    if let Some(eid) = pf.entity_id {
        qb.push(format!(" AND ({alias}.subject_id = "));
        qb.push_bind(eid);
        qb.push(format!(" OR {alias}.object_id = "));
        qb.push_bind(eid);
        qb.push(")");
    }
    if let Some(src) = &pf.source {
        qb.push(format!(" AND {alias}.source = "));
        qb.push_bind(src.clone());
    }
    if let Some(ids) = &pf.ids {
        qb.push(format!(" AND {alias}.id = ANY("));
        qb.push_bind(ids.clone());
        qb.push(")");
    }
}

const CANDIDATE_CAP: i64 = 400;

async fn lexical_memories(
    state: &AppState,
    actor: &AuthUser,
    as_of: OffsetDateTime,
    pf: &PreparedFilters,
    q: &str,
) -> Result<Vec<MemoryRow>, ApiError> {
    if pf.entity_not_found {
        return Ok(Vec::new());
    }
    let tokens: Vec<String> = tokenize(q).into_iter().filter(|t| !t.is_empty()).collect();
    let mut qb = QueryBuilder::<sqlx::Postgres>::new(format!(
        "SELECT {} FROM memories m WHERE m.tenant_id = ",
        memories::MEMORY_COLS
            .split(", ")
            .map(|c| format!("m.{c}"))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    qb.push_bind(actor.tenant_id.clone());
    qb.push(" AND m.user_id = ");
    qb.push_bind(actor.user_id.to_string());
    qb.push(" AND m.valid_from <= ");
    qb.push_bind(as_of);
    qb.push(" AND (m.valid_to IS NULL OR m.valid_to > ");
    qb.push_bind(as_of);
    qb.push(")");
    push_memory_filters(&mut qb, "m", pf);
    if !tokens.is_empty() {
        qb.push(" AND (");
        for (i, t) in tokens.iter().enumerate() {
            if i > 0 {
                qb.push(" OR ");
            }
            qb.push("m.text ILIKE ");
            qb.push_bind(escape_like(t));
            qb.push(" ESCAPE '\\'");
        }
        qb.push(")");
    }
    qb.push(" ORDER BY m.created_at DESC, m.id DESC LIMIT ");
    qb.push_bind(CANDIDATE_CAP);
    let rows: Vec<MemoryRow> = qb.build_query_as().fetch_all(&state.pool).await?;
    Ok(rows)
}

async fn lexical_chunks(
    state: &AppState,
    actor: &AuthUser,
    as_of: OffsetDateTime,
    pf: &PreparedFilters,
    q: &str,
) -> Result<Vec<ChunkHit>, ApiError> {
    if pf.memory_only || pf.entity_not_found {
        return Ok(Vec::new());
    }
    let tokens: Vec<String> = tokenize(q).into_iter().filter(|t| !t.is_empty()).collect();
    let mut qb = QueryBuilder::<sqlx::Postgres>::new(format!(
        "SELECT {CHUNK_HIT_COLS} FROM chunks c JOIN document_versions v ON v.id = c.doc_version_id JOIN documents d ON d.id = v.doc_id WHERE c.tenant_id = "
    ));
    qb.push_bind(actor.tenant_id.clone());
    qb.push(" AND v.user_id = ");
    qb.push_bind(actor.user_id.to_string());
    qb.push(" AND v.valid_from <= ");
    qb.push_bind(as_of);
    qb.push(" AND (v.valid_to IS NULL OR v.valid_to > ");
    qb.push_bind(as_of);
    qb.push(")");
    if let Some(ids) = &pf.ids {
        qb.push(" AND (c.id = ANY(");
        qb.push_bind(ids.clone());
        qb.push(") OR v.doc_id = ANY(");
        qb.push_bind(ids.clone());
        qb.push("))");
    }
    if !tokens.is_empty() {
        qb.push(" AND (");
        for (i, t) in tokens.iter().enumerate() {
            if i > 0 {
                qb.push(" OR ");
            }
            let pat = escape_like(t);
            qb.push("c.text ILIKE ");
            qb.push_bind(pat.clone());
            qb.push(" ESCAPE '\\' OR v.title ILIKE ");
            qb.push_bind(pat);
            qb.push(" ESCAPE '\\'");
        }
        qb.push(")");
    }
    qb.push(" ORDER BY v.created_at DESC, c.chunk_no ASC LIMIT ");
    qb.push_bind(CANDIDATE_CAP);
    let rows: Vec<ChunkHit> = qb.build_query_as().fetch_all(&state.pool).await?;
    Ok(rows)
}

/// Pure BM25 scoring for lexical candidates (k1=1.2, b=0.75).
pub fn bm25_rank(query: &str, docs: &[(Uuid, String)]) -> Vec<Uuid> {
    let q_terms: Vec<String> = tokenize(query);
    if q_terms.is_empty() || docs.is_empty() {
        return Vec::new();
    }
    let tokenized: Vec<(Uuid, Vec<String>)> = docs
        .iter()
        .map(|(id, text)| (*id, tokenize(text)))
        .collect();
    let n = tokenized.len() as f64;
    let avgdl = tokenized.iter().map(|(_, t)| t.len() as f64).sum::<f64>() / n;
    let mut df: HashMap<&str, usize> = HashMap::new();
    for term in &q_terms {
        let c = tokenized
            .iter()
            .filter(|(_, toks)| toks.iter().any(|t| t == term))
            .count();
        df.insert(term.as_str(), c);
    }
    let k1 = 1.2f64;
    let b = 0.75f64;
    let mut scored: Vec<(Uuid, f64)> = tokenized
        .iter()
        .map(|(id, toks)| {
            let dl = toks.len() as f64;
            let mut score = 0.0;
            for term in &q_terms {
                let tf = toks.iter().filter(|t| *t == term).count() as f64;
                if tf == 0.0 {
                    continue;
                }
                let dfi = *df.get(term.as_str()).unwrap_or(&0) as f64;
                let idf = ((n - dfi + 0.5) / (dfi + 0.5) + 1.0).ln();
                let denom = tf + k1 * (1.0 - b + b * dl / avgdl.max(1.0));
                score += idf * tf * (k1 + 1.0) / denom;
            }
            (*id, score)
        })
        .filter(|(_, s)| *s > 0.0)
        .collect();
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    scored.into_iter().map(|(id, _)| id).collect()
}

pub fn estimate_tokens(text: &str) -> usize {
    let chars = text.chars().count();
    chars.div_ceil(4).max(1)
}

/// Greedy token budget: always includes the first item, then stops before the
/// first item that would exceed the budget.
pub fn budget_take(candidates: &[(Uuid, usize)], budget: usize) -> (Vec<Uuid>, usize, bool) {
    let mut out = Vec::new();
    let mut spent = 0usize;
    let mut truncated = false;
    for (id, tokens) in candidates {
        if !out.is_empty() && spent + *tokens > budget {
            truncated = true;
            break;
        }
        out.push(*id);
        spent += *tokens;
    }
    (out, spent, truncated)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemKind {
    Memory,
    Chunk,
}

pub async fn run_query(
    state: &AppState,
    actor: &AuthUser,
    req: &QueryRequest,
) -> Result<Value, ApiError> {
    let cfg = &state.config;
    let limit = match req.limit {
        None => 20,
        Some(n) if n == 0 || n > cfg.max_query_limit => {
            return Err(ApiError::validation(format!(
                "limit must be between 1 and {}",
                cfg.max_query_limit
            )))
        }
        Some(n) => n,
    };
    let budget = match req.token_budget {
        None => cfg.default_token_budget,
        Some(0) => return Err(ApiError::validation("token_budget must be > 0")),
        Some(n) => n.min(100_000),
    };
    let as_of = parse_time_field(
        req.temporal.as_ref().and_then(|t| t.as_of.as_deref()),
        "as_of",
    )?
    .unwrap_or_else(OffsetDateTime::now_utc);
    let include = includes_from_vec(req.include.as_ref(), QUERY_INCLUDES)?;
    let include_memories = include.iter().any(|x| x == "memories");
    let include_triples = include.iter().any(|x| x == "triples");
    let include_paths = include.iter().any(|x| x == "paths");
    let include_chunks = include.iter().any(|x| x == "chunks");
    let offset = cursor::offset_from_cursor(&cfg.cursor_hmac_secret, req.cursor.as_deref())?;

    let pf = prepare_filters_scoped(state, &actor.tenant_id, req.filters.as_ref()).await?;
    let q = req.q.as_deref().map(str::trim).unwrap_or("").to_string();
    let request_limit = (limit * 4).clamp(40, 200);

    let mut degraded = false;
    let mut qdrant_ranked: Vec<Uuid> = Vec::new();
    let mut lexical_ranked: Vec<Uuid> = Vec::new();
    let mut mem_map: HashMap<Uuid, MemoryRow> = HashMap::new();
    let mut chunk_map: HashMap<Uuid, ChunkHit> = HashMap::new();

    if pf.entity_not_found {
        // Filter references a non-existent entity: empty result set.
    } else if q.is_empty() {
        // Browse mode: deterministic recency-first lists, no external calls.
        let mems = lexical_memories(state, actor, as_of, &pf, "").await?;
        let chunks = lexical_chunks(state, actor, as_of, &pf, "").await?;
        for m in mems.into_iter().take(request_limit) {
            qdrant_ranked.push(m.id);
            mem_map.insert(m.id, m);
        }
        for c in chunks.into_iter().take(request_limit) {
            qdrant_ranked.push(c.id);
            chunk_map.insert(c.id, c);
        }
    } else {
        let filter = qdrant_filter(&pf, &actor.tenant_id, &actor.user_id.to_string(), as_of).await;
        let dense = match state.embedder.embed_query(&q).await {
            Ok(v) if v.len() == cfg.embedding_dim => {
                state.metrics.inc(
                    "embedder_requests_total",
                    &[("store", "query"), ("status", "ok")],
                );
                Some(v)
            }
            Ok(_) => {
                degraded = true;
                state.metrics.inc(
                    "embedder_requests_total",
                    &[("store", "query"), ("status", "error")],
                );
                state
                    .metrics
                    .inc("indexing_failures_total", &[("store", "embedder")]);
                None
            }
            Err(e) => {
                degraded = true;
                tracing::warn!(error = %e, "query embedding failed; continuing degraded");
                state.metrics.inc(
                    "embedder_requests_total",
                    &[("store", "query"), ("status", "error")],
                );
                state
                    .metrics
                    .inc("indexing_failures_total", &[("store", "embedder")]);
                None
            }
        };
        let sparse = sparse_bm25(&q);
        let mut q_hits: Vec<(Uuid, f32)> = Vec::new();
        match vectors::hybrid_search(state, &filter, dense.as_deref(), &sparse, request_limit).await
        {
            Ok(hits) => {
                for h in hits {
                    q_hits.push((h.id, h.score));
                }
            }
            Err(e) => {
                degraded = true;
                tracing::warn!(error = %e, "qdrant query failed; falling back to lexical search");
                state
                    .metrics
                    .inc("indexing_failures_total", &[("store", "qdrant")]);
            }
        }
        q_hits.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        let q_ids: Vec<Uuid> = q_hits.into_iter().map(|(id, _)| id).collect();
        let unique_ids: Vec<Uuid> = q_ids
            .iter()
            .copied()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let q_mems = memories_by_ids(state, actor, &unique_ids, as_of, &pf).await?;
        let q_chunks = chunks_by_ids(state, actor, &unique_ids, as_of, &pf).await?;
        for id in &q_ids {
            if mem_map.contains_key(id) || chunk_map.contains_key(id) {
                continue;
            }
            if let Some(m) = q_mems.get(id) {
                mem_map.insert(*id, m.clone());
                qdrant_ranked.push(*id);
            } else if let Some(c) = q_chunks.get(id) {
                chunk_map.insert(*id, c.clone());
                qdrant_ranked.push(*id);
            }
        }

        // Independent lexical ranking combined through RRF (k=60 by default).
        let lex_mems = lexical_memories(state, actor, as_of, &pf, &q).await?;
        let lex_chunks = lexical_chunks(state, actor, as_of, &pf, &q).await?;
        let mut docs: Vec<(Uuid, String)> = Vec::new();
        for m in &lex_mems {
            docs.push((m.id, m.text.clone()));
            mem_map.entry(m.id).or_insert_with(|| m.clone());
        }
        for c in &lex_chunks {
            docs.push((c.id, format!("{} {}", c.title, c.text)));
            chunk_map.entry(c.id).or_insert_with(|| c.clone());
        }
        lexical_ranked = bm25_rank(&q, &docs);
        lexical_ranked.truncate(request_limit);
        // Ensure maps contain all candidates we may fuse.
        let q_all_ids: Vec<Uuid> = lexical_ranked
            .iter()
            .chain(qdrant_ranked.iter())
            .copied()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let extra_mems = memories_by_ids(state, actor, &q_all_ids, as_of, &pf).await?;
        let extra_chunks = chunks_by_ids(state, actor, &q_all_ids, as_of, &pf).await?;
        for (id, m) in extra_mems {
            mem_map.entry(id).or_insert(m);
        }
        for (id, c) in extra_chunks {
            chunk_map.entry(id).or_insert(c);
        }
    }

    let fused_rank: Vec<(Uuid, f64)> = if q.is_empty() {
        vectors::rrf_fuse(&[qdrant_ranked.clone()], cfg.rrf_k)
    } else {
        vectors::rrf_fuse(&[qdrant_ranked.clone(), lexical_ranked.clone()], cfg.rrf_k)
    };
    let score_map: HashMap<Uuid, f64> = fused_rank.iter().copied().collect();
    let ordered_ids: Vec<Uuid> = fused_rank.into_iter().map(|(id, _)| id).collect();

    // Classify candidates in rank order, applying include/eligibility, cursor
    // offset, and token budget.
    let mut candidates: Vec<(Uuid, ItemKind, usize)> = Vec::new();
    for id in &ordered_ids {
        let kind = if mem_map.contains_key(id) {
            ItemKind::Memory
        } else if chunk_map.contains_key(id) {
            ItemKind::Chunk
        } else {
            continue;
        };
        let eligible = match kind {
            ItemKind::Memory => include_memories || include_triples || include_paths,
            ItemKind::Chunk => include_chunks,
        };
        if !eligible {
            continue;
        }
        let text = match kind {
            ItemKind::Memory => &mem_map[id].text,
            ItemKind::Chunk => &chunk_map[id].text,
        };
        candidates.push((*id, kind, estimate_tokens(text)));
    }
    let skipped: Vec<(Uuid, ItemKind, usize)> = candidates.iter().skip(offset).cloned().collect();
    let budget_pairs: Vec<(Uuid, usize)> = skipped
        .iter()
        .take(limit)
        .map(|(id, _, t)| (*id, *t))
        .collect();
    let (chosen, spent, truncated_budget) = budget_take(&budget_pairs, budget);
    let chosen_set: HashSet<Uuid> = chosen.iter().copied().collect();
    let mut chosen_items: Vec<(Uuid, ItemKind)> = Vec::new();
    for (id, kind, _) in &skipped {
        if chosen_set.contains(id) {
            chosen_items.push((*id, *kind));
        }
        if chosen_items.len() >= limit {
            break;
        }
    }
    let more_available = skipped.len() > chosen_items.len();
    let truncated = truncated_budget || more_available;
    let next_cursor = if more_available {
        Some(cursor::cursor_for_offset(
            &cfg.cursor_hmac_secret,
            offset + chosen_items.len(),
        ))
    } else {
        None
    };

    let mut memory_items: Vec<Value> = Vec::new();
    let mut chunk_items: Vec<Value> = Vec::new();
    let mut triples: Vec<Value> = Vec::new();
    let mut seed_entities: Vec<Uuid> = Vec::new();
    let mut seen_entities: HashSet<Uuid> = HashSet::new();
    let include_fields: Vec<String> = QUERY_MEMORY_FIELDS.iter().map(|s| s.to_string()).collect();

    for (id, kind) in &chosen_items {
        match kind {
            ItemKind::Memory => {
                let Some(row) = mem_map.get(id) else { continue };
                let score = score_map.get(id).copied().unwrap_or(0.0);
                if let Some(t) = row.triple_json() {
                    triples.push(json!({
                        "memory_id": row.id,
                        "subject": t["subject"],
                        "predicate": t["predicate"],
                        "object": t["object"],
                        "kind": row.kind,
                    }));
                }
                for e in [row.subject_id, row.object_id].into_iter().flatten() {
                    if seen_entities.insert(e) {
                        seed_entities.push(e);
                    }
                }
                if include_memories {
                    let mut v = memories::memory_projection(row, &include_fields, as_of, false);
                    if let Some(o) = v.as_object_mut() {
                        o.insert("score".into(), json!(score));
                    }
                    memory_items.push(v);
                }
            }
            ItemKind::Chunk => {
                if !include_chunks {
                    continue;
                }
                let Some(c) = chunk_map.get(id) else { continue };
                let score = score_map.get(id).copied().unwrap_or(0.0);
                chunk_items.push(json!({
                    "id": c.id,
                    "chunk_id": c.id,
                    "document_id": c.doc_id,
                    "doc_id": c.doc_id,
                    "version_id": c.doc_version_id,
                    "version": c.version,
                    "chunk_no": c.chunk_no,
                    "section": c.section,
                    "title": c.title,
                    "text": c.text,
                    "valid_from": rfc3339(c.valid_from),
                    "valid_to": c.valid_to.map(rfc3339),
                    "score": score,
                }));
            }
        }
    }

    let mut paths_json: Vec<Value> = Vec::new();
    if include_paths && !seed_entities.is_empty() {
        seed_entities.truncate(8);
        match graph::traverse(
            state,
            &actor.tenant_id,
            &actor.user_id.to_string(),
            &seed_entities,
            as_of,
            2,
            25,
        )
        .await
        {
            Ok(paths) => {
                paths_json = paths
                    .into_iter()
                    .filter_map(|p| serde_json::to_value(p).ok())
                    .collect();
            }
            Err(e) => {
                degraded = true;
                tracing::warn!(error = %e, "traversal failed; returning results without paths");
            }
        }
    }

    let mut resp = serde_json::Map::new();
    resp.insert("query".into(), json!(req.q));
    resp.insert("as_of".into(), json!(rfc3339(as_of)));
    resp.insert("limit".into(), json!(limit));
    resp.insert("token_budget".into(), json!(budget));
    resp.insert("estimated_tokens".into(), json!(spent));
    resp.insert("degraded".into(), json!(degraded));
    resp.insert("truncated".into(), json!(truncated));
    resp.insert("next_cursor".into(), json!(next_cursor));
    if include_memories {
        resp.insert("memories".into(), json!(memory_items));
    }
    if include_triples {
        resp.insert("triples".into(), json!(triples));
    }
    if include_paths {
        resp.insert("paths".into(), json!(paths_json));
    }
    if include_chunks {
        resp.insert("chunks".into(), json!(chunk_items));
    }
    state.metrics.inc("queries_total", &[]);
    Ok(Value::Object(resp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_estimate_is_quarter_chars_min_one() {
        assert_eq!(estimate_tokens(""), 1);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        assert_eq!(estimate_tokens("12345678"), 2);
    }

    #[test]
    fn token_budget_truncates_after_first() {
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let c = Uuid::from_u128(3);
        let (ids, spent, trunc) = budget_take(&[(a, 5), (b, 5), (c, 5)], 10);
        assert_eq!(ids, vec![a, b]);
        assert_eq!(spent, 10);
        assert!(trunc);
        let (ids2, spent2, trunc2) = budget_take(&[(a, 20), (b, 5)], 10);
        assert_eq!(ids2, vec![a]);
        assert_eq!(spent2, 20);
        assert!(trunc2);
        let (ids3, _, trunc3) = budget_take(&[(a, 5)], 10);
        assert_eq!(ids3, vec![a]);
        assert!(!trunc3);
    }

    #[test]
    fn bm25_ranks_matching_docs() {
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let c = Uuid::from_u128(3);
        let docs = vec![
            (a, "the cat sat on the mat".to_string()),
            (b, "the cat likes tokens and tokens expire".to_string()),
            (c, "unrelated text".to_string()),
        ];
        let ranked = bm25_rank("cat tokens", &docs);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0], b); // both terms + higher tf
        assert!(ranked.contains(&a));
        assert!(!ranked.contains(&c));
    }

    #[test]
    fn like_escape_neutralizes_wildcards() {
        assert_eq!(escape_like("a%b_c\\"), "%a\\%b\\_c\\\\%");
    }
}
