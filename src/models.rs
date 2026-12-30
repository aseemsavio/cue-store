use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::ApiError;

pub const MEMORY_KINDS: &[&str] = &["fact", "preference", "event", "skill", "note"];
pub const QUERY_INCLUDES: &[&str] = &["memories", "chunks"];
pub const MEMORY_GET_INCLUDES: &[&str] = &[
    "kind",
    "text",
    "valid",
    "superseded_by",
    "source",
    "created_at",
    "history",
];
pub const DOCUMENT_GET_INCLUDES: &[&str] = &[
    "space_id",
    "title",
    "mime",
    "current_version",
    "version",
    "status",
    "valid",
    "content",
    "chunks",
    "versions",
];

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateApiKeyRequest {
    pub name: String,
    pub permissions: Vec<String>,
    pub expires_in_days: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateMemoryRequest {
    pub kind: Option<String>,
    pub text: Option<String>,
    pub valid_from: Option<String>,
    pub valid_to: Option<String>,
    pub supersedes: Option<Uuid>,
    pub source: Option<String>,
    pub space_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRelationRequest {
    pub subject: EntityRef,
    pub predicate: String,
    pub object: EntityRef,
    pub valid_from: Option<String>,
    pub valid_to: Option<String>,
    pub supersedes: Option<Uuid>,
    pub source: Option<String>,
    pub space_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum EntityRef {
    ById(EntityIdRef),
    ByName(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntityIdRef {
    pub id: Uuid,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRelationsBatchRequest {
    pub relations: Vec<CreateRelationRequest>,
    pub space_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchDeleteRelationsRequest {
    pub ids: Vec<Uuid>,
    pub space_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateMemoriesBatchRequest {
    pub memories: Vec<CreateMemoryRequest>,
    pub space_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteMemoriesBatchRequest {
    pub ids: Vec<Uuid>,
    pub space_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateDocumentsBatchRequest {
    pub documents: Vec<CreateDocumentRequest>,
    pub space_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddVersionsBatchRequest {
    pub versions: Vec<AddVersionRequest>,
    pub space_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteDocumentsBatchRequest {
    pub ids: Vec<Uuid>,
    pub space_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateImportRequest {
    pub kind: String,
    pub memories: Option<Vec<CreateMemoryRequest>>,
    pub documents: Option<Vec<CreateDocumentRequest>>,
    pub space_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraverseRequest {
    pub entity: EntityRef,
    pub depth: Option<usize>,
    pub direction: Option<String>,
    pub predicate: Option<String>,
    pub as_of: Option<String>,
    pub limit: Option<usize>,
    pub space_id: Option<Uuid>,
    pub semantic: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct FiltersInput {
    pub kinds: Option<Vec<String>>,
    pub ids: Option<Vec<Uuid>>,
    pub source: Option<String>,
    pub space_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct TemporalInput {
    pub as_of: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryRequest {
    pub q: Option<String>,
    pub filters: Option<FiltersInput>,
    pub temporal: Option<TemporalInput>,
    pub include: Option<Vec<String>>,
    pub limit: Option<usize>,
    pub token_budget: Option<usize>,
    pub cursor: Option<String>,
    pub space_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChunkInput {
    pub chunk_no: i32,
    pub text: String,
    pub section: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateDocumentRequest {
    pub title: String,
    pub mime: Option<String>,
    pub content: Option<String>,
    pub chunks: Option<Vec<ChunkInput>>,
    pub valid_from: Option<String>,
    pub space_id: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddVersionRequest {
    pub content: Option<String>,
    pub chunks: Option<Vec<ChunkInput>>,
    pub valid_from: Option<String>,
    pub space_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSpaceRequest {
    pub name: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateSpaceRequest {
    pub name: Option<String>,
    pub description: Option<String>,
}

pub fn parse_json<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, ApiError> {
    if bytes.is_empty() {
        return Err(ApiError::validation("request body is required"));
    }
    serde_json::from_slice::<T>(bytes)
        .map_err(|e| ApiError::validation(format!("invalid request body: {e}")))
}

pub fn get_includes(raw: Option<&str>, allowed: &[&str]) -> Result<Vec<String>, ApiError> {
    match raw {
        None => Ok(allowed.iter().map(|s| s.to_string()).collect()),
        Some(s) if s.trim().is_empty() => Ok(allowed.iter().map(|s| s.to_string()).collect()),
        Some(s) => {
            let mut out = Vec::new();
            for part in s.split(',') {
                let p = part.trim();
                if p.is_empty() {
                    continue;
                }
                if !allowed.contains(&p) {
                    return Err(ApiError::validation(format!("unknown include field: {p}")));
                }
                if !out.iter().any(|x: &String| x == p) {
                    out.push(p.to_string());
                }
            }
            Ok(out)
        }
    }
}

pub fn includes_from_vec(
    raw: Option<&Vec<String>>,
    allowed: &[&str],
) -> Result<Vec<String>, ApiError> {
    match raw {
        None => Ok(allowed.iter().map(|s| s.to_string()).collect()),
        Some(list) => {
            let mut out = Vec::new();
            for p in list {
                let p = p.trim();
                if p.is_empty() {
                    continue;
                }
                if !allowed.contains(&p) {
                    return Err(ApiError::validation(format!("unknown include field: {p}")));
                }
                if !out.iter().any(|x: &String| x == p) {
                    out.push(p.to_string());
                }
            }
            Ok(out)
        }
    }
}

pub fn parse_time_field(
    raw: Option<&str>,
    field: &str,
) -> Result<Option<time::OffsetDateTime>, ApiError> {
    match raw {
        None => Ok(None),
        Some(s) if s.trim().is_empty() => Ok(None),
        Some(s) => crate::ids::parse_rfc3339(s)
            .map(Some)
            .ok_or_else(|| ApiError::validation(format!("{field} must be an RFC 3339 timestamp"))),
    }
}
