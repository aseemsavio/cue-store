use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::api;
use crate::auth::{self, AppState, AuthUser};
use crate::documents::{self, DetailOptions};
use crate::error::ApiError;
use crate::memories;
use crate::models::{
    includes_from_vec, parse_time_field, AddVersionRequest, CreateDocumentRequest,
    CreateMemoryRequest, CreateRelationRequest, CreateSpaceRequest, QueryRequest, TraverseRequest,
    UpdateSpaceRequest, DOCUMENT_GET_INCLUDES, MEMORY_GET_INCLUDES,
};
use crate::query;
use crate::relations;
use crate::spaces;

fn schema_entity_ref() -> Value {
    json!({
        "oneOf": [
            {"type": "string"},
            {
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"],
                "additionalProperties": false
            }
        ]
    })
}

fn schema_relation() -> Value {
    json!({
        "type": "object",
        "properties": {
            "subject": schema_entity_ref(),
            "predicate": {"type": "string"},
            "object": schema_entity_ref(),
            "valid_from": {"type": "string"},
            "valid_to": {"type": "string"},
            "supersedes": {"type": "string"},
            "source": {"type": "string"},
            "space_id": {"type": "string"}
        },
        "required": ["subject", "predicate", "object"],
        "additionalProperties": false
    })
}

fn schema_memory_item() -> Value {
    json!({
        "type": "object",
        "properties": {
            "kind": {"type": "string", "enum": ["fact", "preference", "event", "skill", "note"]},
            "text": {"type": "string"},
            "valid_from": {"type": "string"},
            "valid_to": {"type": "string"},
            "supersedes": {"type": "string"},
            "source": {"type": "string"},
            "space_id": {"type": "string"}
        },
        "required": ["text"],
        "additionalProperties": false
    })
}

fn schema_document_item() -> Value {
    json!({
        "type": "object",
        "properties": {
            "title": {"type": "string"},
            "mime": {"type": "string"},
            "content": {"type": "string"},
            "chunks": {"type": "array", "items": schema_chunk()},
            "valid_from": {"type": "string"},
            "space_id": {"type": "string"}
        },
        "required": ["title"],
        "additionalProperties": false
    })
}

fn schema_version_item() -> Value {
    json!({
        "type": "object",
        "properties": {
            "content": {"type": "string"},
            "chunks": {"type": "array", "items": schema_chunk()},
            "valid_from": {"type": "string"},
            "space_id": {"type": "string"}
        },
        "additionalProperties": false
    })
}

fn schema_chunk() -> Value {
    json!({
        "type": "object",
        "properties": {
            "chunk_no": {"type": "integer", "minimum": 0},
            "text": {"type": "string"},
            "section": {"type": "string"}
        },
        "required": ["chunk_no", "text"],
        "additionalProperties": false
    })
}

pub fn tool_list() -> Value {
    let tools = vec![
        (
            "remember",
            "Store a text memory with temporal validity",
            json!({
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": ["fact", "preference", "event", "skill", "note"]},
                    "text": {"type": "string"},
                    "valid_from": {"type": "string"},
                    "valid_to": {"type": "string"},
                    "supersedes": {"type": "string"},
                    "source": {"type": "string"},
                    "space_id": {"type": "string"}
                },
                "additionalProperties": false
            }),
        ),
        (
            "query",
            "Hybrid semantic + lexical search over memories and document chunks with temporal as-of support",
            json!({
                "type": "object",
                "properties": {
                    "q": {"type": "string"},
                    "filters": {
                        "type": "object",
                        "properties": {
                            "kinds": {"type": "array", "items": {"type": "string"}},
                            "ids": {"type": "array", "items": {"type": "string"}},
                            "source": {"type": "string"},
                            "space_id": {"type": "string"}
                        },
                        "additionalProperties": false
                    },
                    "temporal": {
                        "type": "object",
                        "properties": {"as_of": {"type": "string"}},
                        "additionalProperties": false
                    },
                    "include": {"type": "array", "items": {"type": "string", "enum": ["memories", "chunks"]}},
                    "limit": {"type": "integer", "minimum": 1},
                    "token_budget": {"type": "integer", "minimum": 1},
                    "cursor": {"type": "string"},
                    "space_id": {"type": "string"}
                },
                "additionalProperties": false
            }),
        ),
        (
            "get_memory",
            "Get a single memory by id, optionally as of a timestamp, with selected fields",
            json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                    "include": {"type": "array", "items": {"type": "string", "enum": MEMORY_GET_INCLUDES}},
                    "as_of": {"type": "string"},
                    "space_id": {"type": "string"}
                },
                "required": ["id"],
                "additionalProperties": false
            }),
        ),
        (
            "list_memories",
            "List text memories filtered by kind or source with HMAC cursors",
            json!({
                "type": "object",
                "properties": {
                    "kind": {"type": "string"},
                    "kinds": {"type": "array", "items": {"type": "string"}},
                    "source": {"type": "string"},
                    "as_of": {"type": "string"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 100},
                    "cursor": {"type": "string"},
                    "include": {"type": "array", "items": {"type": "string", "enum": MEMORY_GET_INCLUDES}},
                    "space_id": {"type": "string"}
                },
                "additionalProperties": false
            }),
        ),
        (
            "forget_memory",
            "Permanently delete a memory by id",
            json!({
                "type": "object",
                "properties": {"id": {"type": "string"}, "space_id": {"type": "string"}},
                "required": ["id"],
                "additionalProperties": false
            }),
        ),
        (
            "create_document",
            "Create a versioned document from markdown content or explicit chunks",
            json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string"},
                    "mime": {"type": "string"},
                    "content": {"type": "string"},
                    "chunks": {"type": "array", "items": schema_chunk()},
                    "valid_from": {"type": "string"},
                    "space_id": {"type": "string"}
                },
                "required": ["title"],
                "additionalProperties": false
            }),
        ),
        (
            "add_document_version",
            "Add a new version to an existing document, closing the previous version's validity",
            json!({
                "type": "object",
                "properties": {
                    "doc_id": {"type": "string"},
                    "content": {"type": "string"},
                    "chunks": {"type": "array", "items": schema_chunk()},
                    "valid_from": {"type": "string"},
                    "space_id": {"type": "string"}
                },
                "required": ["doc_id"],
                "additionalProperties": false
            }),
        ),
        (
            "get_document",
            "Get a document version, optionally by version number or as-of timestamp",
            json!({
                "type": "object",
                "properties": {
                    "doc_id": {"type": "string"},
                    "version": {"type": "integer", "minimum": 1},
                    "as_of": {"type": "string"},
                    "include": {"type": "array", "items": {"type": "string", "enum": DOCUMENT_GET_INCLUDES}},
                    "space_id": {"type": "string"}
                },
                "required": ["doc_id"],
                "additionalProperties": false
            }),
        ),
        (
            "delete_document",
            "Permanently delete a document and all of its versions and chunks",
            json!({
                "type": "object",
                "properties": {"doc_id": {"type": "string"}, "space_id": {"type": "string"}},
                "required": ["doc_id"],
                "additionalProperties": false
            }),
        ),
        (
            "remember_relations",
            "Store one or more subject-predicate-object relations with temporal validity; resolves or creates entities by name",
            json!({
                "type": "object",
                "properties": {
                    "relations": {
                        "type": "array",
                        "items": schema_relation(),
                        "minItems": 1,
                        "maxItems": 100
                    },
                    "space_id": {"type": "string"}
                },
                "required": ["relations"],
                "additionalProperties": false
            }),
        ),
        (
            "query_graph",
            "Query relations around an entity via 1-2 hop traversal with direction, predicate and as-of filters; semantic=true resolves the entity name via hybrid semantic entity search",
            json!({
                "type": "object",
                "properties": {
                    "entity": schema_entity_ref(),
                    "depth": {"type": "integer", "minimum": 1, "maximum": 2},
                    "direction": {"type": "string", "enum": ["out", "in", "both"]},
                    "predicate": {"type": "string"},
                    "as_of": {"type": "string"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 100},
                    "space_id": {"type": "string"},
                    "semantic": {"type": "boolean"}
                },
                "required": ["entity"],
                "additionalProperties": false
            }),
        ),
        (
            "forget_relations",
            "Permanently delete one or more relations by id",
            json!({
                "type": "object",
                "properties": {
                    "ids": {
                        "type": "array",
                        "items": {"type": "string"},
                        "minItems": 1,
                        "maxItems": 100
                    },
                    "space_id": {"type": "string"}
                },
                "required": ["ids"],
                "additionalProperties": false
            }),
        ),
        (
            "remember_memories",
            "Store a bounded batch of text memories atomically with temporal validity",
            json!({
                "type": "object",
                "properties": {
                    "memories": {
                        "type": "array",
                        "items": schema_memory_item(),
                        "minItems": 1,
                        "maxItems": 100
                    },
                    "space_id": {"type": "string"}
                },
                "required": ["memories"],
                "additionalProperties": false
            }),
        ),
        (
            "forget_memories",
            "Permanently delete one or more text memories by id",
            json!({
                "type": "object",
                "properties": {
                    "ids": {
                        "type": "array",
                        "items": {"type": "string"},
                        "minItems": 1,
                        "maxItems": 100
                    },
                    "space_id": {"type": "string"}
                },
                "required": ["ids"],
                "additionalProperties": false
            }),
        ),
        (
            "create_documents",
            "Create a bounded batch of versioned documents atomically from markdown or chunks",
            json!({
                "type": "object",
                "properties": {
                    "documents": {
                        "type": "array",
                        "items": schema_document_item(),
                        "minItems": 1,
                        "maxItems": 25
                    },
                    "space_id": {"type": "string"}
                },
                "required": ["documents"],
                "additionalProperties": false
            }),
        ),
        (
            "add_document_versions",
            "Add a bounded batch of versions to one document atomically with increasing valid_from",
            json!({
                "type": "object",
                "properties": {
                    "doc_id": {"type": "string"},
                    "versions": {
                        "type": "array",
                        "items": schema_version_item(),
                        "minItems": 1,
                        "maxItems": 25
                    },
                    "space_id": {"type": "string"}
                },
                "required": ["doc_id", "versions"],
                "additionalProperties": false
            }),
        ),
        (
            "create_space",
            "Create a named space for organizing memories and documents",
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "description": {"type": "string"}
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        ),
        (
            "list_spaces",
            "List your spaces including the immutable Default space",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        ),
        (
            "update_space",
            "Rename or update the description of a non-Default space",
            json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                    "name": {"type": "string"},
                    "description": {"type": "string"}
                },
                "required": ["id"],
                "additionalProperties": false
            }),
        ),
        (
            "delete_space",
            "Delete a non-Default space and its memories, documents, chunks and indexes",
            json!({
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"],
                "additionalProperties": false
            }),
        ),
    ];
    json!(tools
        .into_iter()
        .map(|(name, desc, schema)| {
            json!({"name": name, "description": desc, "inputSchema": schema})
        })
        .collect::<Vec<_>>())
}

fn tool_ok(value: Value) -> Value {
    let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".into());
    json!({
        "content": [{"type": "text", "text": text}],
        "structuredContent": value
    })
}

fn tool_err(err: &ApiError) -> Value {
    let body = err.body();
    let text = serde_json::to_string_pretty(&body).unwrap_or_else(|_| "{}".into());
    json!({
        "isError": true,
        "content": [{"type": "text", "text": text}],
        "structuredContent": body
    })
}

fn parse_args<T: serde::de::DeserializeOwned>(args: &Value) -> Result<T, ApiError> {
    let v = if args.is_null() {
        json!({})
    } else {
        args.clone()
    };
    serde_json::from_value::<T>(v)
        .map_err(|e| ApiError::validation(format!("invalid tool arguments: {e}")))
}

fn parse_uuid_arg(raw: &str, field: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw.trim()).map_err(|_| ApiError::validation(format!("{field} must be a UUID")))
}

fn optional_uuid_arg(raw: Option<&str>, field: &str) -> Result<Option<Uuid>, ApiError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(v) => Ok(Some(parse_uuid_arg(v, field)?)),
        None => Ok(None),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetMemoryArgs {
    id: String,
    #[serde(default)]
    include: Option<Vec<String>>,
    #[serde(default)]
    as_of: Option<String>,
    #[serde(default)]
    space_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListMemoriesArgs {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    kinds: Option<Vec<String>>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    as_of: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    include: Option<Vec<String>>,
    #[serde(default)]
    space_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IdArgs {
    id: String,
    #[serde(default)]
    space_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateSpaceArgs {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AddVersionArgs {
    doc_id: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    chunks: Option<Vec<crate::models::ChunkInput>>,
    #[serde(default)]
    valid_from: Option<String>,
    #[serde(default)]
    space_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetDocumentArgs {
    doc_id: String,
    #[serde(default)]
    version: Option<i32>,
    #[serde(default)]
    as_of: Option<String>,
    #[serde(default)]
    include: Option<Vec<String>>,
    #[serde(default)]
    space_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DocIdArgs {
    doc_id: String,
    #[serde(default)]
    space_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RememberRelationsArgs {
    relations: Vec<CreateRelationRequest>,
    #[serde(default)]
    space_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryGraphArgs {
    entity: crate::models::EntityRef,
    #[serde(default)]
    depth: Option<usize>,
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    predicate: Option<String>,
    #[serde(default)]
    as_of: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    space_id: Option<String>,
    #[serde(default)]
    semantic: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ForgetRelationsArgs {
    ids: Vec<String>,
    #[serde(default)]
    space_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RememberMemoriesArgs {
    memories: Vec<CreateMemoryRequest>,
    #[serde(default)]
    space_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ForgetMemoriesArgs {
    ids: Vec<String>,
    #[serde(default)]
    space_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateDocumentsArgs {
    documents: Vec<CreateDocumentRequest>,
    #[serde(default)]
    space_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AddDocumentVersionsArgs {
    doc_id: String,
    versions: Vec<crate::models::AddVersionRequest>,
    #[serde(default)]
    space_id: Option<String>,
}

async fn call_tool(
    state: &AppState,
    actor: &AuthUser,
    name: &str,
    args: &Value,
) -> Result<Value, ApiError> {
    match name {
        "remember" => {
            actor.require(auth::PERM_MEMORIES_WRITE)?;
            let req: CreateMemoryRequest = parse_args(args)?;
            let row = memories::create_memory(state, actor, &req).await?;
            let include: Vec<String> = MEMORY_GET_INCLUDES.iter().map(|s| s.to_string()).collect();
            let v = memories::memory_detail_json(state, &row, &include, OffsetDateTime::now_utc())
                .await;
            Ok(tool_ok(v))
        }
        "query" => {
            actor.require(auth::PERM_MEMORIES_READ)?;
            let req: QueryRequest = parse_args(args)?;
            let wants_chunks = req
                .include
                .as_ref()
                .map(|v| v.iter().any(|x| x == "chunks"))
                .unwrap_or(true);
            if wants_chunks {
                actor.require(auth::PERM_DOCUMENTS_READ)?;
            }
            let out = query::run_query(state, actor, &req).await?;
            Ok(tool_ok(out))
        }
        "get_memory" => {
            actor.require(auth::PERM_MEMORIES_READ)?;
            let a: GetMemoryArgs = parse_args(args)?;
            let id = parse_uuid_arg(&a.id, "id")?;
            let include = match a.include {
                None => MEMORY_GET_INCLUDES.iter().map(|s| s.to_string()).collect(),
                Some(list) => includes_from_vec(Some(&list), MEMORY_GET_INCLUDES)?,
            };
            let as_of = parse_time_field(a.as_of.as_deref(), "as_of")?
                .unwrap_or_else(OffsetDateTime::now_utc);
            let requested = optional_uuid_arg(a.space_id.as_deref(), "space_id")?;
            let space_filter = spaces::resolve_read_space(state, actor, requested).await?;
            let row = memories::get_memory_row_in_space(state, actor, id, space_filter).await?;
            let v = memories::memory_detail_json(state, &row, &include, as_of).await;
            Ok(tool_ok(v))
        }
        "list_memories" => {
            actor.require(auth::PERM_MEMORIES_READ)?;
            let a: ListMemoriesArgs = parse_args(args)?;
            let mut params: HashMap<String, String> = HashMap::new();
            if let Some(k) = a.kind {
                params.insert("kind".into(), k);
            }
            if let Some(ks) = a.kinds {
                params.insert("kinds".into(), ks.join(","));
            }
            if let Some(s) = a.source {
                params.insert("source".into(), s);
            }
            if let Some(t) = a.as_of {
                params.insert("as_of".into(), t);
            }
            if let Some(l) = a.limit {
                params.insert("limit".into(), l.to_string());
            }
            if let Some(c) = a.cursor {
                params.insert("cursor".into(), c);
            }
            if let Some(inc) = a.include {
                params.insert("include".into(), inc.join(","));
            }
            if let Some(s) = a.space_id {
                params.insert("space_id".into(), s);
            }
            let out = api::mcp_list_memories(state, actor, &params).await?;
            Ok(tool_ok(out))
        }
        "forget_memory" => {
            actor.require(auth::PERM_MEMORIES_DELETE)?;
            let a: IdArgs = parse_args(args)?;
            let id = parse_uuid_arg(&a.id, "id")?;
            let requested = optional_uuid_arg(a.space_id.as_deref(), "space_id")?;
            let space_filter = spaces::resolve_read_space(state, actor, requested).await?;
            memories::delete_memory(state, actor, id, space_filter).await?;
            Ok(tool_ok(json!({"deleted": true, "id": id})))
        }
        "create_document" => {
            actor.require(auth::PERM_DOCUMENTS_WRITE)?;
            let req: CreateDocumentRequest = parse_args(args)?;
            let (doc, _ver) = documents::create_document(state, actor, &req).await?;
            let v = documents::document_detail(
                state,
                actor,
                doc.id,
                &DetailOptions {
                    space_id: None,
                    version: None,
                    as_of: None,
                    include: Vec::new(),
                    explicit_include: false,
                },
            )
            .await?;
            Ok(tool_ok(v))
        }
        "add_document_version" => {
            actor.require(auth::PERM_DOCUMENTS_WRITE)?;
            let a: AddVersionArgs = parse_args(args)?;
            let doc_id = parse_uuid_arg(&a.doc_id, "doc_id")?;
            let req = AddVersionRequest {
                content: a.content,
                chunks: a.chunks,
                valid_from: a.valid_from,
                space_id: optional_uuid_arg(a.space_id.as_deref(), "space_id")?,
            };
            let (_doc, ver) = documents::add_document_version(state, actor, doc_id, &req).await?;
            let v = documents::document_detail(
                state,
                actor,
                doc_id,
                &DetailOptions {
                    space_id: None,
                    version: Some(ver.version),
                    as_of: None,
                    include: Vec::new(),
                    explicit_include: false,
                },
            )
            .await?;
            Ok(tool_ok(v))
        }
        "get_document" => {
            actor.require(auth::PERM_DOCUMENTS_READ)?;
            let a: GetDocumentArgs = parse_args(args)?;
            let doc_id = parse_uuid_arg(&a.doc_id, "doc_id")?;
            let as_of = parse_time_field(a.as_of.as_deref(), "as_of")?;
            if a.version.is_some() && as_of.is_some() {
                return Err(ApiError::validation(
                    "provide either version or as_of, not both",
                ));
            }
            let (include, explicit_include) = match a.include {
                None => (
                    DOCUMENT_GET_INCLUDES
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                    false,
                ),
                Some(list) => (includes_from_vec(Some(&list), DOCUMENT_GET_INCLUDES)?, true),
            };
            let requested = optional_uuid_arg(a.space_id.as_deref(), "space_id")?;
            let space_filter = spaces::resolve_read_space(state, actor, requested).await?;
            let v = documents::document_detail(
                state,
                actor,
                doc_id,
                &DetailOptions {
                    space_id: space_filter,
                    version: a.version,
                    as_of,
                    include,
                    explicit_include,
                },
            )
            .await?;
            Ok(tool_ok(v))
        }
        "delete_document" => {
            actor.require(auth::PERM_DOCUMENTS_DELETE)?;
            let a: DocIdArgs = parse_args(args)?;
            let doc_id = parse_uuid_arg(&a.doc_id, "doc_id")?;
            let requested = optional_uuid_arg(a.space_id.as_deref(), "space_id")?;
            let space_filter = spaces::resolve_read_space(state, actor, requested).await?;
            documents::delete_document(state, actor, doc_id, space_filter).await?;
            Ok(tool_ok(json!({"deleted": true, "id": doc_id})))
        }
        "remember_relations" => {
            actor.require(auth::PERM_MEMORIES_WRITE)?;
            let a: RememberRelationsArgs = parse_args(args)?;
            let batch_space = optional_uuid_arg(a.space_id.as_deref(), "space_id")?;
            let rows = relations::create_relations(state, actor, &a.relations, batch_space).await?;
            let now = OffsetDateTime::now_utc();
            let items: Vec<Value> = rows
                .iter()
                .map(|r| relations::relation_json(r, now))
                .collect();
            Ok(tool_ok(json!({"relations": items, "count": items.len()})))
        }
        "query_graph" => {
            actor.require(auth::PERM_MEMORIES_READ)?;
            let a: QueryGraphArgs = parse_args(args)?;
            let req = TraverseRequest {
                entity: a.entity,
                depth: a.depth,
                direction: a.direction,
                predicate: a.predicate,
                as_of: a.as_of,
                limit: a.limit,
                space_id: optional_uuid_arg(a.space_id.as_deref(), "space_id")?,
                semantic: a.semantic,
            };
            let out = relations::traverse_relations(state, actor, &req).await?;
            Ok(tool_ok(out))
        }
        "forget_relations" => {
            actor.require(auth::PERM_MEMORIES_DELETE)?;
            let a: ForgetRelationsArgs = parse_args(args)?;
            if a.ids.is_empty() {
                return Err(ApiError::validation("ids must not be empty"));
            }
            if a.ids.len() > relations::MAX_RELATION_BATCH {
                return Err(ApiError::validation(format!(
                    "ids must not exceed {} items",
                    relations::MAX_RELATION_BATCH
                )));
            }
            let mut ids = Vec::with_capacity(a.ids.len());
            for raw in &a.ids {
                ids.push(parse_uuid_arg(raw, "ids")?);
            }
            let requested = optional_uuid_arg(a.space_id.as_deref(), "space_id")?;
            let space_filter = spaces::resolve_read_space(state, actor, requested).await?;
            let deleted = relations::delete_relations(state, actor, &ids, space_filter).await?;
            Ok(tool_ok(json!({"deleted": deleted, "count": deleted.len()})))
        }
        "remember_memories" => {
            actor.require(auth::PERM_MEMORIES_WRITE)?;
            let a: RememberMemoriesArgs = parse_args(args)?;
            let batch_space = optional_uuid_arg(a.space_id.as_deref(), "space_id")?;
            let out = memories::create_memories_batch(state, actor, &a.memories, batch_space, None)
                .await?;
            Ok(tool_ok(out))
        }
        "forget_memories" => {
            actor.require(auth::PERM_MEMORIES_DELETE)?;
            let a: ForgetMemoriesArgs = parse_args(args)?;
            if a.ids.is_empty() {
                return Err(ApiError::validation("ids must not be empty"));
            }
            if a.ids.len() > memories::MAX_MEMORY_BATCH {
                return Err(ApiError::validation(format!(
                    "ids must not exceed {} items",
                    memories::MAX_MEMORY_BATCH
                )));
            }
            let mut ids = Vec::with_capacity(a.ids.len());
            for raw in &a.ids {
                ids.push(parse_uuid_arg(raw, "ids")?);
            }
            let batch_id = Uuid::now_v7().to_string();
            let requested = optional_uuid_arg(a.space_id.as_deref(), "space_id")?;
            let space_filter = spaces::resolve_read_space(state, actor, requested).await?;
            let out =
                memories::delete_memories_batch(state, actor, &ids, &batch_id, space_filter, None)
                    .await?;
            Ok(tool_ok(out))
        }
        "create_documents" => {
            actor.require(auth::PERM_DOCUMENTS_WRITE)?;
            let a: CreateDocumentsArgs = parse_args(args)?;
            let batch_space = optional_uuid_arg(a.space_id.as_deref(), "space_id")?;
            let out =
                documents::create_documents_batch(state, actor, &a.documents, batch_space, None)
                    .await?;
            Ok(tool_ok(out))
        }
        "add_document_versions" => {
            actor.require(auth::PERM_DOCUMENTS_WRITE)?;
            let a: AddDocumentVersionsArgs = parse_args(args)?;
            let doc_id = parse_uuid_arg(&a.doc_id, "doc_id")?;
            let space_filter = optional_uuid_arg(a.space_id.as_deref(), "space_id")?;
            let out = documents::add_document_versions_batch(
                state,
                actor,
                doc_id,
                &a.versions,
                space_filter,
                None,
            )
            .await?;
            Ok(tool_ok(out))
        }
        "create_space" => {
            let req: CreateSpaceRequest = parse_args(args)?;
            let out = spaces::create_space(state, actor, &req).await?;
            Ok(tool_ok(out))
        }
        "list_spaces" => {
            let _ = spaces::ensure_default_space(state, actor).await?;
            let out = spaces::list_spaces(state, actor).await?;
            Ok(tool_ok(out))
        }
        "update_space" => {
            let a: UpdateSpaceArgs = parse_args(args)?;
            let id = parse_uuid_arg(&a.id, "id")?;
            let req = UpdateSpaceRequest {
                name: a.name,
                description: a.description,
            };
            let out = spaces::update_space(state, actor, id, &req).await?;
            Ok(tool_ok(out))
        }
        "delete_space" => {
            let a: IdArgs = parse_args(args)?;
            let id = parse_uuid_arg(&a.id, "id")?;
            spaces::delete_space(state, actor, id).await?;
            Ok(tool_ok(json!({"deleted": true, "id": id})))
        }
        other => Err(ApiError::NotFound(format!("unknown tool: {other}"))),
    }
}

fn mcp_unauthorized(state: &AppState, err: &ApiError) -> Response {
    let resource_metadata = format!(
        "{}/.well-known/oauth-protected-resource",
        state.config.public_origin
    );
    let mut resp = (err.status(), Json(err.body())).into_response();
    if let Ok(v) =
        HeaderValue::from_str(&format!("Bearer resource_metadata=\"{resource_metadata}\""))
    {
        resp.headers_mut().insert(header::WWW_AUTHENTICATE, v);
    }
    resp
}

fn jsonrpc_error(id: Value, code: i64, message: &str, status: StatusCode) -> Response {
    (
        status,
        Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message}
        })),
    )
        .into_response()
}

pub async fn handle_mcp(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let actor = match auth::authenticate(&state, &headers, true).await {
        Ok(u) => u,
        Err(e) => {
            if e.status() == StatusCode::UNAUTHORIZED
                || matches!(
                    e,
                    ApiError::MissingTenant(_)
                        | ApiError::InsufficientScope(_)
                        | ApiError::Forbidden(_)
                )
            {
                return mcp_unauthorized(&state, &e);
            }
            return e.into_response();
        }
    };
    let parsed: Result<Value, _> = if body.is_empty() {
        Err(serde_json::Error::io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "empty body",
        )))
    } else {
        serde_json::from_slice(&body)
    };
    let body = match parsed {
        Ok(v) => v,
        Err(_) => return jsonrpc_error(Value::Null, -32700, "Parse error", StatusCode::OK),
    };
    if !body.is_object() {
        return jsonrpc_error(Value::Null, -32600, "Invalid Request", StatusCode::OK);
    }
    let method = body.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let id_val = body.get("id").cloned();
    let params = body.get("params").cloned().unwrap_or_else(|| json!({}));
    match method {
        "initialize" => {
            let proto = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2025-03-26");
            let result = json!({
                "protocolVersion": proto,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "cue-store", "version": crate::metrics::version()}
            });
            (
                StatusCode::OK,
                Json(json!({"jsonrpc": "2.0", "id": id_val.unwrap_or(Value::Null), "result": result})),
            )
                .into_response()
        }
        "ping" => (
            StatusCode::OK,
            Json(json!({"jsonrpc": "2.0", "id": id_val.unwrap_or(Value::Null), "result": {}})),
        )
            .into_response(),
        "tools/list" => (
            StatusCode::OK,
            Json(json!({
                "jsonrpc": "2.0",
                "id": id_val.unwrap_or(Value::Null),
                "result": {"tools": tool_list()}
            })),
        )
            .into_response(),
        "tools/call" => {
            let Some(id_val) = id_val else {
                return StatusCode::ACCEPTED.into_response();
            };
            let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let known = [
                "remember",
                "query",
                "get_memory",
                "list_memories",
                "forget_memory",
                "create_document",
                "add_document_version",
                "get_document",
                "delete_document",
                "remember_relations",
                "query_graph",
                "forget_relations",
                "remember_memories",
                "forget_memories",
                "create_documents",
                "add_document_versions",
                "create_space",
                "list_spaces",
                "update_space",
                "delete_space",
            ]
            .contains(&name);
            if !known {
                return jsonrpc_error(
                    id_val,
                    -32602,
                    &format!("unknown tool: {name}"),
                    StatusCode::OK,
                );
            }
            let out = match call_tool(&state, &actor, name, &args).await {
                Ok(v) => v,
                Err(e) => {
                    if matches!(e, ApiError::Internal(_)) {
                        tracing::error!(tool = name, error = %e.description(), "mcp tool internal error");
                    }
                    tool_err(&e)
                }
            };
            let status = if out.get("isError").and_then(|v| v.as_bool()) == Some(true) {
                "error"
            } else {
                "ok"
            };
            state.metrics.inc(
                "mcp_tool_calls_total",
                &[("tool", name), ("status", status)],
            );
            (
                StatusCode::OK,
                Json(json!({"jsonrpc": "2.0", "id": id_val, "result": out})),
            )
                .into_response()
        }
        "notifications/initialized" | "notifications/cancelled" | "notifications/progress" => {
            StatusCode::ACCEPTED.into_response()
        }
        other => {
            if let Some(id) = id_val {
                jsonrpc_error(
                    id,
                    -32601,
                    &format!("method not found: {other}"),
                    StatusCode::OK,
                )
            } else {
                StatusCode::ACCEPTED.into_response()
            }
        }
    }
}

/// GET /mcp: small discovery payload for humans and health checks. Full
/// Streamable HTTP JSON-RPC is served on POST /mcp.
pub async fn mcp_info(State(state): State<Arc<AppState>>) -> Json<Value> {
    let names: Vec<Value> = tool_list()
        .as_array()
        .map(|arr| arr.iter().filter_map(|t| t.get("name").cloned()).collect())
        .unwrap_or_default();
    Json(json!({
        "name": "cue-store",
        "version": crate::metrics::version(),
        "protocol": "streamable-http",
        "protocolVersion": "2025-03-26",
        "tools": names,
        "protected_resource_metadata": format!("{}/.well-known/oauth-protected-resource", state.config.public_origin)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_catalog_has_exact_twenty_tools() {
        let list = tool_list();
        let arr = list.as_array().expect("tool array");
        assert_eq!(arr.len(), 20);
        let names: Vec<&str> = arr
            .iter()
            .filter_map(|t| t.get("name").and_then(|n| n.as_str()))
            .collect();
        assert_eq!(
            names,
            vec![
                "remember",
                "query",
                "get_memory",
                "list_memories",
                "forget_memory",
                "create_document",
                "add_document_version",
                "get_document",
                "delete_document",
                "remember_relations",
                "query_graph",
                "forget_relations",
                "remember_memories",
                "forget_memories",
                "create_documents",
                "add_document_versions",
                "create_space",
                "list_spaces",
                "update_space",
                "delete_space"
            ]
        );
        for t in arr {
            assert_eq!(
                t.get("inputSchema")
                    .and_then(|s| s.get("additionalProperties")),
                Some(&json!(false))
            );
        }
    }

    #[test]
    fn tool_ok_and_err_shapes() {
        let ok = tool_ok(json!({"x": 1}));
        assert!(ok.get("isError").is_none());
        assert_eq!(ok["structuredContent"]["x"], 1);
        let err = tool_err(&ApiError::validation("bad"));
        assert_eq!(err["isError"], true);
        assert_eq!(err["structuredContent"]["error"], "validation_error");
        assert_eq!(err["structuredContent"]["error_description"], "bad");
    }

    #[test]
    fn args_reject_unknown_fields() {
        let r: Result<IdArgs, _> = serde_json::from_value(json!({"id": "x", "bogus": true}));
        assert!(r.is_err());
    }
}
