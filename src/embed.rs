use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

pub const QUERY_PREFIX: &str = "Represent this sentence for searching relevant passages: ";
pub const BM25_VOCAB: u64 = 1 << 18;
const K1: f32 = 1.2;
const B: f32 = 0.75;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SparseVec {
    pub indices: Vec<u32>,
    pub values: Vec<f32>,
}

impl SparseVec {
    pub fn is_empty(&self) -> bool {
        self.indices.is_empty()
    }
}

#[derive(Debug, Clone)]
pub enum EmbedError {
    Unavailable(String),
    BadResponse(String),
}

impl std::fmt::Display for EmbedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EmbedError::Unavailable(m) => write!(f, "embedder unavailable: {m}"),
            EmbedError::BadResponse(m) => write!(f, "embedder bad response: {m}"),
        }
    }
}

pub trait Embedder: Send + Sync {
    fn embed<'a>(
        &'a self,
        inputs: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbedError>>;
    fn model(&self) -> &str;
    fn dim(&self) -> usize;
}

#[derive(Clone)]
pub struct EmbedderHandle {
    inner: Arc<dyn Embedder>,
    batch: usize,
    timeout: Duration,
}

impl EmbedderHandle {
    pub fn new(inner: Arc<dyn Embedder>, batch: usize, timeout_ms: u64) -> Self {
        Self {
            inner,
            batch: batch.clamp(1, 64),
            timeout: Duration::from_millis(timeout_ms.max(100)),
        }
    }
    pub fn model(&self) -> &str {
        self.inner.model()
    }
    pub fn dim(&self) -> usize {
        self.inner.dim()
    }
    /// Embed texts in batches <= EMBED_BATCH with a per-batch timeout.
    pub async fn embed_batched(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedError> {
        let mut out = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(self.batch) {
            let fut = self.inner.embed(chunk);
            match tokio::time::timeout(self.timeout, fut).await {
                Ok(Ok(vecs)) => {
                    if vecs.len() != chunk.len() {
                        return Err(EmbedError::BadResponse(format!(
                            "embedding count mismatch: got {}, expected {}",
                            vecs.len(),
                            chunk.len()
                        )));
                    }
                    for v in vecs {
                        if v.len() != self.dim() {
                            return Err(EmbedError::BadResponse(format!(
                                "embedding dim mismatch: got {}, expected {}",
                                v.len(),
                                self.dim()
                            )));
                        }
                        out.push(v);
                    }
                }
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    return Err(EmbedError::Unavailable("embedding timed out".into()));
                }
            }
        }
        Ok(out)
    }
    /// Embed a query with the bge retrieval prefix.
    pub async fn embed_query(&self, q: &str) -> Result<Vec<f32>, EmbedError> {
        let input = format!("{QUERY_PREFIX}{q}");
        let mut out = self.embed_batched(&[input]).await?;
        out.pop()
            .ok_or_else(|| EmbedError::BadResponse("empty embedding".into()))
    }
}

pub struct TeiEmbedder {
    base_url: String,
    model: String,
    dim: usize,
    http: reqwest::Client,
}

impl TeiEmbedder {
    pub fn new(base_url: &str, model: &str, dim: usize, http: reqwest::Client) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            model: model.to_string(),
            dim,
            http,
        }
    }
}

impl Embedder for TeiEmbedder {
    fn embed<'a>(
        &'a self,
        inputs: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbedError>> {
        Box::pin(async move {
            if inputs.len() > 64 {
                return Err(EmbedError::BadResponse("batch must be <= 64 inputs".into()));
            }
            let url = format!("{}/embed", self.base_url);
            let resp = self
                .http
                .post(&url)
                .json(&serde_json::json!({ "inputs": inputs }))
                .send()
                .await
                .map_err(|e| EmbedError::Unavailable(e.to_string()))?;
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                let short: String = body.chars().take(200).collect();
                return Err(EmbedError::Unavailable(format!("status {status}: {short}")));
            }
            let rows: Vec<Vec<f32>> = resp
                .json()
                .await
                .map_err(|e| EmbedError::BadResponse(e.to_string()))?;
            Ok(rows)
        })
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn dim(&self) -> usize {
        self.dim
    }
}

/// Deterministic mock embedder for unit tests. Returns a fixed-dimension
/// hashed bag-of-words vector so identical text yields identical vectors.
pub struct MockEmbedder {
    model: String,
    dim: usize,
}

impl MockEmbedder {
    pub fn new(model: &str, dim: usize) -> Self {
        Self {
            model: model.to_string(),
            dim,
        }
    }
}

impl Embedder for MockEmbedder {
    fn embed<'a>(
        &'a self,
        inputs: &'a [String],
    ) -> BoxFuture<'a, Result<Vec<Vec<f32>>, EmbedError>> {
        Box::pin(async move {
            let out = inputs
                .iter()
                .map(|s| {
                    let mut v = vec![0.0f32; self.dim];
                    for tok in tokenize(s) {
                        let h = fnv1a(tok.as_bytes()) % (self.dim as u64);
                        v[h as usize] += 1.0;
                    }
                    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                    if norm > 0.0 {
                        for x in &mut v {
                            *x /= norm;
                        }
                    }
                    v
                })
                .collect();
            Ok(out)
        })
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn dim(&self) -> usize {
        self.dim
    }
}

/// Lowercase alphanumeric tokenizer used by app-side BM25.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Deterministic BM25 sparse vector: hashed term index into 2^18, k1=1.2, b=0.75.
/// The same function is used for queries and documents.
pub fn sparse_bm25(text: &str) -> SparseVec {
    let tokens = tokenize(text);
    if tokens.is_empty() {
        return SparseVec {
            indices: vec![],
            values: vec![],
        };
    }
    let dl = tokens.len() as f32;
    // Fixed corpus assumptions keep this function pure and identical for query/document.
    let avgdl: f32 = 32.0;
    let n_docs: f32 = 1000.0;
    let df: f32 = 1.0;
    let idf = (1.0 + (n_docs - df + 0.5) / (df + 0.5)).ln();
    let mut counts: std::collections::HashMap<u32, f32> = std::collections::HashMap::new();
    for tok in &tokens {
        let idx = (fnv1a(tok.as_bytes()) % BM25_VOCAB) as u32;
        *counts.entry(idx).or_insert(0.0) += 1.0;
    }
    let mut pairs: Vec<(u32, f32)> = counts
        .into_iter()
        .map(|(idx, tf)| {
            let denom = tf + K1 * (1.0 - B + B * dl / avgdl);
            let w = idf * (tf * (K1 + 1.0)) / denom;
            (idx, w)
        })
        .collect();
    pairs.sort_by_key(|(i, _)| *i);
    SparseVec {
        indices: pairs.iter().map(|(i, _)| *i).collect(),
        values: pairs.iter().map(|(_, v)| *v).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bm25_is_deterministic_and_non_empty() {
        let a = sparse_bm25("Tokens expire after 24 hours.");
        let b = sparse_bm25("Tokens expire after 24 hours.");
        assert_eq!(a, b);
        assert!(!a.is_empty());
        assert!(a.indices.windows(2).all(|w| w[0] < w[1]));
        assert!(a.values.iter().all(|v| *v > 0.0));
        assert!(sparse_bm25("").is_empty());
        assert!(sparse_bm25("!!! ...").is_empty());
    }

    #[test]
    fn bm25_differs_for_different_text() {
        let a = sparse_bm25("apples and pears");
        let b = sparse_bm25("quantum chromodynamics");
        assert_ne!(a.indices, b.indices);
    }

    #[test]
    fn tokenizer_lowercases_alnum() {
        assert_eq!(tokenize("Hello, WORLD! 24h"), vec!["hello", "world", "24h"]);
    }

    #[test]
    fn mock_embedder_is_deterministic() {
        let m = MockEmbedder::new("mock", 8);
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let v1 = rt.block_on(m.embed(&["hello world".into()])).unwrap();
        let v2 = rt.block_on(m.embed(&["hello world".into()])).unwrap();
        assert_eq!(v1, v2);
        assert_eq!(v1[0].len(), 8);
    }
}
