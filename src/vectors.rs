use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;
use uuid::Uuid;

use crate::auth::AppState;
use crate::embed::SparseVec;
use crate::error::ApiError;

pub const FAR_FUTURE_TS: i64 = 4_102_444_800; // 2100-01-01T00:00:00Z

pub fn unix_ts(t: time::OffsetDateTime) -> i64 {
    t.unix_timestamp()
}

fn collection_url_for(state: &AppState, collection: &str, suffix: &str) -> String {
    format!(
        "{}/collections/{}{}",
        state.config.qdrant_url, collection, suffix
    )
}

fn collection_url(state: &AppState, suffix: &str) -> String {
    collection_url_for(state, &state.config.qdrant_collection, suffix)
}

fn with_qdrant_auth(state: &AppState, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    match &state.config.qdrant_api_key {
        Some(k) => req.header("api-key", k),
        None => req,
    }
}

async fn qdrant_json(
    state: &AppState,
    method: reqwest::Method,
    url: &str,
    body: Option<Value>,
) -> Result<Value, ApiError> {
    let mut req =
        with_qdrant_auth(state, state.http.request(method, url)).timeout(Duration::from_secs(5));
    if let Some(b) = body {
        req = req.json(&b);
    }
    let resp = req.send().await.map_err(|e| {
        state.metrics.inc(
            "embedder_requests_total",
            &[("store", "qdrant"), ("status", "error")],
        );
        ApiError::IndexingUnavailable(format!("qdrant unavailable: {e}"))
    })?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(ApiError::IndexingUnavailable(format!(
            "qdrant error {}: {}",
            status.as_u16(),
            text.chars().take(200).collect::<String>()
        )));
    }
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&text)
        .map_err(|e| ApiError::IndexingUnavailable(format!("qdrant bad response: {e}")))
}

/// Create one Qdrant collection and its payload indexes if missing. Idempotent.
async fn ensure_collection_named(
    state: &AppState,
    collection: &str,
    indexes: &[(&str, &str)],
) -> Result<(), ApiError> {
    let url = collection_url_for(state, collection, "");
    let exists = with_qdrant_auth(state, state.http.get(&url).timeout(Duration::from_secs(3)))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false);
    if !exists {
        let body = json!({
            "vectors": {
                "dense": {"size": state.config.embedding_dim, "distance": "Cosine"}
            },
            "sparse_vectors": {"bm25": {}},
            "on_disk_payload": true
        });
        match with_qdrant_auth(
            state,
            state
                .http
                .put(&url)
                .timeout(Duration::from_secs(10))
                .json(&body),
        )
        .send()
        .await
        {
            Ok(r) if r.status().is_success() => {}
            Ok(r) => {
                let status = r.status();
                let t = r.text().await.unwrap_or_default();
                if !t.contains("already exists") {
                    return Err(ApiError::IndexingUnavailable(format!(
                        "qdrant create collection failed {}: {}",
                        status.as_u16(),
                        t.chars().take(200).collect::<String>()
                    )));
                }
            }
            Err(e) => {
                return Err(ApiError::IndexingUnavailable(format!(
                    "qdrant unavailable: {e}"
                )))
            }
        }
    }
    // Payload indexes are required for fast tenant/scope/validity filtering.
    for (field, schema) in indexes {
        let body = json!({"field_name": field, "field_schema": schema});
        let idx_url = collection_url_for(state, collection, "/index");
        let _ = with_qdrant_auth(
            state,
            state
                .http
                .put(&idx_url)
                .timeout(Duration::from_secs(5))
                .json(&body),
        )
        .send()
        .await;
    }
    Ok(())
}

/// Create the memories collection and payload indexes if missing. Idempotent.
pub async fn ensure_collection(state: &AppState) -> Result<(), ApiError> {
    let indexes: [(&str, &str); 14] = [
        ("tenant_id", "keyword"),
        ("user_id", "keyword"),
        ("space_id", "keyword"),
        ("kind", "keyword"),
        ("memory_kind", "keyword"),
        ("predicate", "keyword"),
        ("subject_id", "keyword"),
        ("object_id", "keyword"),
        ("source", "keyword"),
        ("doc_id", "keyword"),
        ("doc_version_id", "keyword"),
        ("valid_from_ts", "integer"),
        ("valid_to_ts", "integer"),
        ("chunk_no", "integer"),
    ];
    ensure_collection_named(state, &state.config.qdrant_collection, &indexes).await
}

/// Create the entities collection and payload indexes if missing. Idempotent.
pub async fn ensure_entities_collection(state: &AppState) -> Result<(), ApiError> {
    let indexes: [(&str, &str); 3] = [
        ("tenant_id", "keyword"),
        ("entity_type", "keyword"),
        ("kind", "keyword"),
    ];
    ensure_collection_named(state, &state.config.qdrant_entities_collection, &indexes).await
}

pub struct PointInput {
    pub id: Uuid,
    pub dense: Vec<f32>,
    pub sparse: SparseVec,
    pub payload: Value,
}

async fn upsert_points_to(
    state: &AppState,
    collection: &str,
    points: &[PointInput],
) -> Result<(), ApiError> {
    if points.is_empty() {
        return Ok(());
    }
    for batch in points.chunks(128) {
        let body = json!({
            "points": batch.iter().map(|p| json!({
                "id": p.id.to_string(),
                "vector": {
                    "dense": p.dense,
                    "bm25": {"indices": p.sparse.indices, "values": p.sparse.values}
                },
                "payload": p.payload
            })).collect::<Vec<_>>()
        });
        let url = collection_url_for(state, collection, "/points?wait=true");
        qdrant_json(state, reqwest::Method::PUT, &url, Some(body)).await?;
    }
    Ok(())
}

pub async fn upsert_points(state: &AppState, points: &[PointInput]) -> Result<(), ApiError> {
    upsert_points_to(state, &state.config.qdrant_collection, points).await
}

pub async fn upsert_entity_points(state: &AppState, points: &[PointInput]) -> Result<(), ApiError> {
    upsert_points_to(state, &state.config.qdrant_entities_collection, points).await
}

async fn delete_points_from(
    state: &AppState,
    collection: &str,
    ids: &[Uuid],
) -> Result<(), ApiError> {
    if ids.is_empty() {
        return Ok(());
    }
    for batch in ids.chunks(256) {
        let body = json!({"points": batch.iter().map(|u| u.to_string()).collect::<Vec<_>>()});
        let url = collection_url_for(state, collection, "/points/delete?wait=true");
        qdrant_json(state, reqwest::Method::POST, &url, Some(body)).await?;
    }
    Ok(())
}

pub async fn delete_points(state: &AppState, ids: &[Uuid]) -> Result<(), ApiError> {
    delete_points_from(state, &state.config.qdrant_collection, ids).await
}

pub async fn delete_entity_points(state: &AppState, ids: &[Uuid]) -> Result<(), ApiError> {
    delete_points_from(state, &state.config.qdrant_entities_collection, ids).await
}

async fn delete_by_filter_in(
    state: &AppState,
    collection: &str,
    filter: Value,
) -> Result<(), ApiError> {
    let body = json!({"filter": filter});
    let url = collection_url_for(state, collection, "/points/delete?wait=true");
    qdrant_json(state, reqwest::Method::POST, &url, Some(body)).await?;
    Ok(())
}

pub async fn delete_by_filter(state: &AppState, filter: Value) -> Result<(), ApiError> {
    delete_by_filter_in(state, &state.config.qdrant_collection, filter).await
}

pub async fn delete_entity_by_filter(state: &AppState, filter: Value) -> Result<(), ApiError> {
    delete_by_filter_in(state, &state.config.qdrant_entities_collection, filter).await
}

pub async fn set_payload(
    state: &AppState,
    point_ids: &[Uuid],
    payload: Value,
) -> Result<(), ApiError> {
    if point_ids.is_empty() {
        return Ok(());
    }
    for batch in point_ids.chunks(256) {
        let body = json!({
            "payload": payload,
            "points": batch.iter().map(|u| u.to_string()).collect::<Vec<_>>()
        });
        let url = collection_url(state, "/points/payload?wait=true");
        qdrant_json(state, reqwest::Method::POST, &url, Some(body)).await?;
    }
    Ok(())
}

/// Count currently valid vector points for a tenant+user scope.
pub async fn count_for_scope(
    state: &AppState,
    tenant_id: &str,
    user_id: &str,
    space_id: Option<Uuid>,
) -> Result<i64, ApiError> {
    let mut extra = Vec::new();
    if let Some(space_id) = space_id {
        extra.push(json!({"key": "space_id", "match": {"value": space_id.to_string()}}));
    }
    let filter = scope_filter(tenant_id, user_id, time::OffsetDateTime::now_utc(), extra);
    let body = json!({
        "filter": filter,
        "exact": true
    });
    let url = collection_url(state, "/points/count");
    let val = qdrant_json(state, reqwest::Method::POST, &url, Some(body)).await?;
    Ok(val
        .get("result")
        .and_then(|r| r.get("count"))
        .and_then(|c| c.as_i64())
        .unwrap_or(0))
}

/// Retrieve only dense vectors for unchanged-chunk reuse. Missing ids are skipped.
pub async fn retrieve_vectors(
    state: &AppState,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, Vec<f32>>, ApiError> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let url = collection_url(state, "/points");
    for batch in ids.chunks(256) {
        let body = json!({
            "ids": batch.iter().map(|u| u.to_string()).collect::<Vec<_>>(),
            "with_vector": ["dense"],
            "with_payload": false
        });
        let val = qdrant_json(state, reqwest::Method::POST, &url, Some(body)).await?;
        if let Some(arr) = val.get("result").and_then(|v| v.as_array()) {
            for item in arr {
                let id = item
                    .get("id")
                    .and_then(|v| v.as_str())
                    .and_then(|s| Uuid::parse_str(s).ok());
                let vec = item.get("vector").and_then(|v| {
                    if let Some(obj) = v.as_object() {
                        obj.get("dense").and_then(|d| d.as_array()).map(|a| {
                            a.iter()
                                .filter_map(|x| x.as_f64().map(|f| f as f32))
                                .collect::<Vec<f32>>()
                        })
                    } else {
                        None
                    }
                });
                if let (Some(id), Some(vec)) = (id, vec) {
                    if !vec.is_empty() {
                        out.insert(id, vec);
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Build the Qdrant filter shared by retrieval and query: tenant + user scope,
/// temporal validity [valid_from, valid_to) at as_of, and optional extra conditions.
pub fn scope_filter(
    tenant_id: &str,
    user_id: &str,
    as_of: time::OffsetDateTime,
    extra_must: Vec<Value>,
) -> Value {
    let ts = unix_ts(as_of);
    let mut must = vec![
        json!({"key": "tenant_id", "match": {"value": tenant_id}}),
        json!({"key": "user_id", "match": {"value": user_id}}),
        json!({
            "key": "valid_from_ts",
            "range": {"lte": ts}
        }),
        json!({
            "key": "valid_to_ts",
            "range": {"gt": ts}
        }),
    ];
    must.extend(extra_must);
    json!({"must": must})
}

/// Entity vectors are tenant-scoped only (entities are user-global).
pub fn entity_filter(tenant_id: &str, entity_type: Option<&str>) -> Value {
    let mut must = vec![
        json!({"key": "tenant_id", "match": {"value": tenant_id}}),
        json!({"key": "kind", "match": {"value": "entity"}}),
    ];
    if let Some(t) = entity_type {
        must.push(json!({"key": "entity_type", "match": {"value": t}}));
    }
    json!({"must": must})
}

pub struct VectorHit {
    pub id: Uuid,
    pub score: f32,
    #[allow(dead_code)]
    pub payload: Value,
}

fn hybrid_query_body(
    filter: &Value,
    dense: Option<&[f32]>,
    sparse: &SparseVec,
    limit: usize,
    prefetch_limit: u64,
    rrf_k: f64,
    dense_min_score: f32,
) -> Option<Value> {
    let mut prefetch = Vec::new();
    if let Some(d) = dense {
        let mut dense_prefetch = json!({
            "query": d,
            "using": "dense",
            "limit": prefetch_limit,
            "filter": filter
        });
        if dense_min_score > 0.0 {
            if let Some(obj) = dense_prefetch.as_object_mut() {
                obj.insert("score_threshold".into(), json!(dense_min_score));
            }
        }
        prefetch.push(dense_prefetch);
    }
    if !sparse.is_empty() {
        prefetch.push(json!({
            "query": {"indices": sparse.indices, "values": sparse.values},
            "using": "bm25",
            "limit": prefetch_limit,
            "filter": filter
        }));
    }
    if prefetch.is_empty() {
        return None;
    }
    let body = if prefetch.len() == 1 {
        let mut one = prefetch[0].clone();
        if let Some(o) = one.as_object_mut() {
            o.insert("limit".into(), json!(limit as u64));
            o.insert("with_payload".into(), json!(true));
        }
        one
    } else {
        json!({
            "prefetch": prefetch,
            "query": {"rrf": {"k": rrf_k.max(1.0) as u64}},
            "limit": limit as u64,
            "with_payload": true,
            "filter": filter
        })
    };
    Some(body)
}

/// Hybrid dense + sparse BM25 search through the Qdrant Query API. Uses a
/// prefetch of both retrievers and server-side RRF fusion with k=configured
/// (`RRF_K`, default 60). Dense prefetch ignores neighbors below
/// `QUERY_MIN_SCORE` so unrelated nearest neighbors do not enter fusion. When
/// `dense` is None (embedding degraded), runs the sparse prefetch only.
pub async fn hybrid_search(
    state: &AppState,
    filter: &Value,
    dense: Option<&[f32]>,
    sparse: &SparseVec,
    limit: usize,
) -> Result<Vec<VectorHit>, ApiError> {
    hybrid_search_in_collection(
        state,
        &state.config.qdrant_collection,
        filter,
        dense,
        sparse,
        limit,
        state.config.query_min_score,
    )
    .await
}

/// Hybrid dense + sparse entity search in the entities collection.
pub async fn hybrid_search_entities(
    state: &AppState,
    filter: &Value,
    dense: Option<&[f32]>,
    sparse: &SparseVec,
    limit: usize,
    min_score: f32,
) -> Result<Vec<VectorHit>, ApiError> {
    let collection = state.config.qdrant_entities_collection.clone();
    hybrid_search_in_collection(state, &collection, filter, dense, sparse, limit, min_score).await
}

#[allow(clippy::too_many_arguments)]
async fn hybrid_search_in_collection(
    state: &AppState,
    collection: &str,
    filter: &Value,
    dense: Option<&[f32]>,
    sparse: &SparseVec,
    limit: usize,
    min_score: f32,
) -> Result<Vec<VectorHit>, ApiError> {
    let prefetch_limit = (limit * 4).max(40) as u64;
    let Some(body) = hybrid_query_body(
        filter,
        dense,
        sparse,
        limit,
        prefetch_limit,
        state.config.rrf_k,
        min_score,
    ) else {
        return Ok(Vec::new());
    };
    let url = collection_url_for(state, collection, "/points/query");
    let val = qdrant_json(state, reqwest::Method::POST, &url, Some(body)).await?;
    let mut out = Vec::new();
    if let Some(points) = val
        .get("result")
        .and_then(|r| r.get("points"))
        .and_then(|p| p.as_array())
    {
        for p in points {
            let id = p
                .get("id")
                .and_then(|v| v.as_str())
                .and_then(|s| Uuid::parse_str(s).ok());
            if let Some(id) = id {
                out.push(VectorHit {
                    id,
                    score: p.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32,
                    payload: p.get("payload").cloned().unwrap_or(json!({})),
                });
            }
        }
    }
    Ok(out)
}

/// App-side RRF fusion (k default 60) used by unit tests and as an explicit,
/// deterministic combiner for ranked id lists.
pub fn rrf_fuse(rank_lists: &[Vec<Uuid>], k: f64) -> Vec<(Uuid, f64)> {
    let mut scores: HashMap<Uuid, f64> = HashMap::new();
    for list in rank_lists {
        for (i, id) in list.iter().enumerate() {
            *scores.entry(*id).or_insert(0.0) += 1.0 / (k + (i as f64) + 1.0);
        }
    }
    let mut out: Vec<(Uuid, f64)> = scores.into_iter().collect();
    out.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rrf_fuses_two_rankings_with_k60() {
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let c = Uuid::from_u128(3);
        let fused = rrf_fuse(&[vec![a, b], vec![b, c]], 60.0);
        // b appears rank 2 and rank 1 -> 1/62 + 1/61
        assert_eq!(fused[0].0, b);
        let expected = 1.0 / 62.0 + 1.0 / 61.0;
        assert!((fused[0].1 - expected).abs() < 1e-12);
        assert_eq!(fused.len(), 3);
    }

    #[test]
    fn hybrid_body_applies_dense_threshold_and_keeps_sparse_lexical() {
        let filter = json!({"must": []});
        let dense = vec![0.1f32, 0.2, 0.3];
        let sparse = SparseVec {
            indices: vec![1, 2],
            values: vec![0.5, 0.25],
        };
        let body =
            hybrid_query_body(&filter, Some(&dense), &sparse, 10, 40, 60.0, 0.55).expect("body");
        let prefetch = body["prefetch"].as_array().expect("prefetch");
        assert_eq!(prefetch.len(), 2);
        assert_eq!(prefetch[0]["using"], "dense");
        assert_eq!(prefetch[1]["using"], "bm25");
        let threshold = prefetch[0]["score_threshold"].as_f64().expect("threshold");
        assert!((threshold - 0.55).abs() < 1e-5);
        assert!(prefetch[1].get("score_threshold").is_none());

        let sparse_only =
            hybrid_query_body(&filter, None, &sparse, 10, 40, 60.0, 0.55).expect("sparse body");
        assert_eq!(sparse_only["using"], "bm25");
        assert_eq!(sparse_only["limit"], 10);
        assert!(hybrid_query_body(
            &filter,
            None,
            &SparseVec {
                indices: vec![],
                values: vec![]
            },
            10,
            40,
            60.0,
            0.55
        )
        .is_none());
    }

    #[test]
    fn scope_filter_contains_tenant_user_and_validity() {
        let t = time::OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        let f = scope_filter("tenant-a", "user-b", t, vec![]);
        let s = f.to_string();
        assert!(s.contains("tenant-a") && s.contains("user-b"));
        assert!(s.contains("valid_from_ts") && s.contains("valid_to_ts"));
        assert!(s.contains("\"lte\":1700000000") && s.contains("\"gt\":1700000000"));
    }

    #[test]
    fn entity_filter_scopes_tenant_kind_and_optional_type() {
        let f = entity_filter("tenant-a", None);
        let s = f.to_string();
        assert!(s.contains("tenant-a"));
        assert!(s.contains("\"kind\"") && s.contains("\"entity\""));
        assert!(!s.contains("entity_type"));
        let typed = entity_filter("tenant-a", Some("person")).to_string();
        assert!(typed.contains("entity_type") && typed.contains("person"));
    }

    #[test]
    fn invalid_interval_filter_is_exclusive_at_valid_to() {
        // At as_of == valid_to_ts the `gt` range excludes the point.
        let t = time::OffsetDateTime::from_unix_timestamp(2_000_000_000).unwrap();
        let f = scope_filter("t", "u", t, vec![]);
        let must = f["must"].as_array().unwrap();
        let to = must
            .iter()
            .find(|c| c.get("key").and_then(|k| k.as_str()) == Some("valid_to_ts"))
            .unwrap();
        assert_eq!(to["range"]["gt"], 2_000_000_000i64);
    }
}
