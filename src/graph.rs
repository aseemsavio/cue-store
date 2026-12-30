use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use uuid::Uuid;

use crate::auth::AppState;
use crate::error::ApiError;
use crate::ids::{parse_rfc3339, rfc3339};

pub const DGRAPH_SCHEMA: &str = r#"
tenant_id: string @index(exact) @upsert .
user_id: string @index(exact) .
space_id: string @index(exact) .
entity_id: string @index(exact) @upsert .
memory_id: string @index(exact) @upsert .
name: string @index(exact, trigram) .
canonical_name: string @index(exact) .
entity_type: string @index(exact) .
kind: string @index(exact) .
memory_kind: string @index(exact) .
predicate: string @index(exact) .
source: string .
valid_from: datetime .
valid_to: datetime .
subject: uid @reverse .
object: uid @reverse .
"#;

fn quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn endpoint(state: &AppState, path: &str) -> String {
    format!("{}{}", state.config.dgraph_url, path)
}

fn with_auth(state: &AppState, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    match &state.config.dgraph_auth_token {
        Some(t) => req.header("X-Dgraph-AuthToken", t),
        None => req,
    }
}

async fn post_json(state: &AppState, path: &str, body: &Value) -> Result<Value, ApiError> {
    let url = endpoint(state, path);
    let req = with_auth(state, state.http.post(&url))
        .timeout(Duration::from_secs(5))
        .json(body);
    let resp = req.send().await.map_err(|e| {
        state
            .metrics
            .inc("indexing_failures_total", &[("store", "dgraph")]);
        ApiError::IndexingUnavailable(format!("dgraph unavailable: {e}"))
    })?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(ApiError::IndexingUnavailable(format!(
            "dgraph error {}: {}",
            status.as_u16(),
            text.chars().take(200).collect::<String>()
        )));
    }
    let val: Value = serde_json::from_str(&text)
        .map_err(|e| ApiError::IndexingUnavailable(format!("dgraph bad response: {e}")))?;
    if let Some(errs) = val.get("errors").and_then(|v| v.as_array()) {
        if !errs.is_empty() {
            return Err(ApiError::IndexingUnavailable(format!(
                "dgraph query error: {}",
                errs[0].to_string().chars().take(200).collect::<String>()
            )));
        }
    }
    Ok(val)
}

pub async fn ensure_schema(state: &AppState) -> Result<(), ApiError> {
    let body = json!({ "schema": DGRAPH_SCHEMA });
    let _ = post_json(state, "/alter", &body).await?;
    Ok(())
}

/// Upsert an entity node using a Dgraph upsert block keyed by (tenant_id, entity_id).
pub async fn upsert_entity(
    state: &AppState,
    tenant_id: &str,
    entity_id: Uuid,
    name: &str,
    canonical_name: &str,
    entity_type: &str,
) -> Result<(), ApiError> {
    let id = entity_id.to_string();
    let query = format!(
        "query {{\n  q(func: eq(entity_id, {})) @filter(eq(tenant_id, {})) {{\n    v as uid\n  }}\n}}",
        quote(&id),
        quote(tenant_id)
    );
    let mutation = json!({
        "query": query,
        "mutations": [{
            "set": [{
                "uid": "uid(v)",
                "tenant_id": tenant_id,
                "entity_id": id,
                "name": name,
                "canonical_name": canonical_name,
                "entity_type": entity_type,
                "kind": "entity"
            }]
        }]
    });
    let _ = post_json(state, "/mutate?commitNow=true", &mutation).await?;
    Ok(())
}

pub struct MemoryGraphInput<'a> {
    pub tenant_id: &'a str,
    pub user_id: &'a str,
    pub space_id: Uuid,
    pub memory_id: Uuid,
    pub kind: &'a str,
    pub predicate: &'a str,
    pub source: Option<&'a str>,
    pub valid_from: time::OffsetDateTime,
    pub valid_to: Option<time::OffsetDateTime>,
    pub subject_id: Uuid,
    pub subject_name: &'a str,
    pub subject_canonical: &'a str,
    pub subject_type: &'a str,
    pub object_id: Uuid,
    pub object_name: &'a str,
    pub object_canonical: &'a str,
    pub object_type: &'a str,
}

/// Ensure both endpoint entities exist and upsert the memory node with edges.
pub async fn upsert_memory(state: &AppState, input: &MemoryGraphInput<'_>) -> Result<(), ApiError> {
    upsert_entity(
        state,
        input.tenant_id,
        input.subject_id,
        input.subject_name,
        input.subject_canonical,
        input.subject_type,
    )
    .await?;
    upsert_entity(
        state,
        input.tenant_id,
        input.object_id,
        input.object_name,
        input.object_canonical,
        input.object_type,
    )
    .await?;
    let query = format!(
        "query {{\n  s(func: eq(entity_id, {})) @filter(eq(tenant_id, {})) {{ s as uid }}\n  o(func: eq(entity_id, {})) @filter(eq(tenant_id, {})) {{ o as uid }}\n  m(func: eq(memory_id, {})) @filter(eq(tenant_id, {})) {{ m as uid }}\n}}",
        quote(&input.subject_id.to_string()),
        quote(input.tenant_id),
        quote(&input.object_id.to_string()),
        quote(input.tenant_id),
        quote(&input.memory_id.to_string()),
        quote(input.tenant_id),
    );
    let mut node = json!({
        "uid": "uid(m)",
        "tenant_id": input.tenant_id,
        "user_id": input.user_id,
        "space_id": input.space_id.to_string(),
        "memory_id": input.memory_id.to_string(),
        "kind": "memory",
        "memory_kind": input.kind,
        "predicate": input.predicate,
        "valid_from": rfc3339(input.valid_from),
        "subject": {"uid": "uid(s)"},
        "object": {"uid": "uid(o)"}
    });
    if let Some(src) = input.source {
        node["source"] = json!(src);
    }
    if let Some(to) = input.valid_to {
        node["valid_to"] = json!(rfc3339(to));
    }
    let body = json!({"query": query, "mutations": [{"set": [node]}]});
    let _ = post_json(state, "/mutate?commitNow=true", &body).await?;
    Ok(())
}

async fn uid_for(
    state: &AppState,
    id_field: &str,
    tenant_id: &str,
    id: &str,
) -> Result<Option<String>, ApiError> {
    let query = format!(
        "query {{\n  q(func: eq({}, {})) @filter(eq(tenant_id, {})) {{ uid }}\n}}",
        id_field,
        quote(id),
        quote(tenant_id)
    );
    let val = post_json(state, "/query", &json!({"query": query})).await?;
    let uid = val
        .get("data")
        .and_then(|d| d.get("q"))
        .and_then(|q| q.as_array())
        .and_then(|a| a.first())
        .and_then(|n| n.get("uid"))
        .and_then(|u| u.as_str())
        .map(|s| s.to_string());
    Ok(uid)
}

pub async fn delete_memory(
    state: &AppState,
    tenant_id: &str,
    memory_id: Uuid,
) -> Result<(), ApiError> {
    let Some(uid) = uid_for(state, "memory_id", tenant_id, &memory_id.to_string()).await? else {
        return Ok(());
    };
    let deletion = json!([{
        "uid": uid,
        "tenant_id": null,
        "user_id": null,
        "memory_id": null,
        "kind": null,
        "memory_kind": null,
        "predicate": null,
        "source": null,
        "valid_from": null,
        "valid_to": null,
        "subject": null,
        "object": null
    }]);
    let _ = post_json(
        state,
        "/mutate?commitNow=true",
        &json!({"delete": deletion}),
    )
    .await?;
    Ok(())
}

/// Delete every memory/relation node belonging to one space. Entities are
/// user-global and intentionally preserved.
pub async fn delete_space_memories(
    state: &AppState,
    tenant_id: &str,
    space_id: Uuid,
) -> Result<(), ApiError> {
    let query = format!(
        "query {{\n  q(func: eq(space_id, {})) @filter(eq(tenant_id, {})) {{ uid }}\n}}",
        quote(&space_id.to_string()),
        quote(tenant_id)
    );
    let val = post_json(state, "/query", &json!({"query": query})).await?;
    let uids: Vec<String> = val
        .get("data")
        .and_then(|d| d.get("q"))
        .and_then(|q| q.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|n| n.get("uid").and_then(|u| u.as_str()).map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    if uids.is_empty() {
        return Ok(());
    }
    let deletion: Vec<Value> = uids
        .into_iter()
        .map(|uid| {
            json!({
                "uid": uid,
                "tenant_id": null,
                "user_id": null,
                "space_id": null,
                "memory_id": null,
                "kind": null,
                "memory_kind": null,
                "predicate": null,
                "source": null,
                "valid_from": null,
                "valid_to": null,
                "subject": null,
                "object": null
            })
        })
        .collect();
    let _ = post_json(
        state,
        "/mutate?commitNow=true",
        &json!({"delete": deletion}),
    )
    .await?;
    Ok(())
}

pub async fn delete_entity(
    state: &AppState,
    tenant_id: &str,
    entity_id: Uuid,
) -> Result<(), ApiError> {
    let Some(uid) = uid_for(state, "entity_id", tenant_id, &entity_id.to_string()).await? else {
        return Ok(());
    };
    let deletion = json!([{
        "uid": uid,
        "tenant_id": null,
        "entity_id": null,
        "name": null,
        "canonical_name": null,
        "entity_type": null,
        "kind": null
    }]);
    let _ = post_json(
        state,
        "/mutate?commitNow=true",
        &json!({"delete": deletion}),
    )
    .await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct PathEntity {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TraversalPath {
    pub from: PathEntity,
    pub predicate: String,
    pub to: PathEntity,
    pub memory_id: String,
    pub kind: Option<String>,
    pub source: Option<String>,
    pub hops: usize,
    pub direction: String,
    pub valid_from: String,
    pub valid_to: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct EdgeNode {
    #[serde(default)]
    entity_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct MemoryNode {
    #[serde(default)]
    memory_id: Option<String>,
    #[serde(default)]
    predicate: Option<String>,
    #[serde(default)]
    memory_kind: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    valid_from: Option<String>,
    #[serde(default)]
    valid_to: Option<String>,
    #[serde(default)]
    subject: Option<EdgeNode>,
    #[serde(default)]
    object: Option<EdgeNode>,
}

#[derive(Debug, Clone, Deserialize)]
struct EntityResult {
    #[serde(default)]
    entity_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, rename = "~subject")]
    reverse_subject: Vec<MemoryNode>,
    #[serde(default, rename = "~object")]
    reverse_object: Vec<MemoryNode>,
}

fn memory_valid_at(m: &MemoryNode, user_id: &str, tenant_as_of: time::OffsetDateTime) -> bool {
    if m.kind.as_deref() != Some("memory") {
        return false;
    }
    if m.user_id.as_deref() != Some(user_id) {
        return false;
    }
    let from = m.valid_from.as_deref().and_then(parse_rfc3339);
    let from_ok = from.map(|f| f <= tenant_as_of).unwrap_or(false);
    let to_ok = match m.valid_to.as_deref() {
        None | Some("") => true,
        Some(s) => parse_rfc3339(s).map(|t| t > tenant_as_of).unwrap_or(false),
    };
    from_ok && to_ok
}

/// 1-hop and 2-hop traversal starting from entities, filtered to tenant, user
/// and temporal validity at `as_of` (`valid_from <= as_of < valid_to`). Optional
/// predicate and direction filters apply to each traversed edge.
#[allow(clippy::too_many_arguments)]
pub async fn traverse(
    state: &AppState,
    tenant_id: &str,
    user_id: &str,
    starts: &[Uuid],
    as_of: time::OffsetDateTime,
    max_hops: usize,
    limit: usize,
    predicate: Option<&str>,
    direction: &str,
    space_id: Option<Uuid>,
) -> Result<Vec<TraversalPath>, ApiError> {
    if starts.is_empty() || max_hops == 0 || limit == 0 {
        return Ok(Vec::new());
    }
    let mut visited: HashSet<String> = HashSet::new();
    let mut frontier: Vec<String> = Vec::new();
    for s in starts {
        let id = s.to_string();
        visited.insert(id.clone());
        frontier.push(id);
    }
    let mut paths: Vec<TraversalPath> = Vec::new();
    let mut seen_memories: HashSet<(String, String)> = HashSet::new();

    for hop in 1..=max_hops {
        if frontier.is_empty() || paths.len() >= limit {
            break;
        }
        let ids: Vec<String> = frontier.iter().map(|id| quote(id)).collect();
        let edge_filter = match space_id {
            Some(sid) => format!(
                "eq(tenant_id, {}) AND eq(space_id, {})",
                quote(tenant_id),
                quote(&sid.to_string())
            ),
            None => format!("eq(tenant_id, {})", quote(tenant_id)),
        };
        let query = format!(
            r#"query {{
  q(func: eq(entity_id, [{}])) @filter(eq(tenant_id, {})) {{
    entity_id
    name
    ~subject @filter({}) {{
      memory_id predicate memory_kind kind source user_id valid_from valid_to
      subject {{ entity_id name }}
      object {{ entity_id name }}
    }}
    ~object @filter({}) {{
      memory_id predicate memory_kind kind source user_id valid_from valid_to
      subject {{ entity_id name }}
      object {{ entity_id name }}
    }}
  }}
}}"#,
            ids.join(", "),
            quote(tenant_id),
            edge_filter,
            edge_filter
        );
        let val = post_json(state, "/query", &json!({"query": query})).await?;
        let entities: Vec<EntityResult> = val
            .get("data")
            .and_then(|d| d.get("q"))
            .cloned()
            .and_then(|v| serde_json::from_value::<Vec<EntityResult>>(v).ok())
            .unwrap_or_default();

        let frontier_set: HashSet<String> = frontier.iter().cloned().collect();
        let mut next_frontier: Vec<String> = Vec::new();
        let mut by_id: HashMap<String, EntityResult> = HashMap::new();
        for e in &entities {
            if let Some(id) = &e.entity_id {
                by_id.insert(id.clone(), e.clone());
            }
        }
        // Stable iteration by frontier order.
        for fid in &frontier {
            let Some(ent) = by_id.get(fid) else { continue };
            let from_name = ent.name.clone().unwrap_or_else(|| fid.clone());
            for m in ent.reverse_subject.iter().chain(ent.reverse_object.iter()) {
                if !memory_valid_at(m, user_id, as_of) {
                    continue;
                }
                let Some(mid) = m.memory_id.clone() else {
                    continue;
                };
                let Some(pred) = m.predicate.clone() else {
                    continue;
                };
                if let Some(want) = predicate {
                    if pred != want {
                        continue;
                    }
                }
                let sub = match &m.subject {
                    Some(s) => s.clone(),
                    None => continue,
                };
                let obj = match &m.object {
                    Some(o) => o.clone(),
                    None => continue,
                };
                let sub_id = sub.entity_id.clone().unwrap_or_default();
                let obj_id = obj.entity_id.clone().unwrap_or_default();
                let (other_id, other_name, edge_direction) = if sub_id == *fid {
                    (
                        obj_id.clone(),
                        obj.name.clone().unwrap_or_else(|| obj_id.clone()),
                        "out",
                    )
                } else if obj_id == *fid {
                    (
                        sub_id.clone(),
                        sub.name.clone().unwrap_or_else(|| sub_id.clone()),
                        "in",
                    )
                } else {
                    (String::new(), String::new(), "")
                };
                if other_id.is_empty() || (direction != "both" && edge_direction != direction) {
                    continue;
                }
                if paths.len() >= limit {
                    break;
                }
                let key = (mid.clone(), fid.clone());
                if !seen_memories.insert(key) {
                    continue;
                }
                paths.push(TraversalPath {
                    from: PathEntity {
                        id: fid.clone(),
                        name: from_name.clone(),
                    },
                    predicate: pred,
                    to: PathEntity {
                        id: other_id.clone(),
                        name: other_name,
                    },
                    memory_id: mid,
                    kind: m.memory_kind.clone(),
                    source: m.source.clone(),
                    hops: hop,
                    direction: edge_direction.to_string(),
                    valid_from: m.valid_from.clone().unwrap_or_default(),
                    valid_to: m.valid_to.clone(),
                });
                if hop < max_hops && !visited.contains(&other_id) {
                    visited.insert(other_id.clone());
                    next_frontier.push(other_id);
                }
                // Avoid pushing duplicates within this frontier.
                let _ = &frontier_set;
            }
        }
        // Bound frontier growth deterministically.
        next_frontier.sort();
        next_frontier.dedup();
        next_frontier.truncate(64);
        frontier = next_frontier;
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_contains_required_predicates() {
        for pred in [
            "tenant_id:",
            "user_id:",
            "space_id:",
            "entity_id:",
            "memory_id:",
            "predicate:",
            "valid_from:",
            "valid_to:",
            "subject: uid @reverse",
            "object: uid @reverse",
        ] {
            assert!(DGRAPH_SCHEMA.contains(pred), "missing {pred}");
        }
    }

    #[test]
    fn validity_check_uses_half_open_interval() {
        let as_of = parse_rfc3339("2026-01-01T00:00:00Z").unwrap();
        let base = MemoryNode {
            memory_id: Some("m".into()),
            predicate: Some("LIKES".into()),
            memory_kind: Some("fact".into()),
            kind: Some("memory".into()),
            source: None,
            user_id: Some("u".into()),
            valid_from: Some("2025-01-01T00:00:00Z".into()),
            valid_to: Some("2026-01-01T00:00:00Z".into()),
            subject: None,
            object: None,
        };
        // valid_to == as_of is exclusive -> invalid
        assert!(!memory_valid_at(&base, "u", as_of));
        let mut open = base.clone();
        open.valid_to = None;
        assert!(memory_valid_at(&open, "u", as_of));
        let mut other_user = open.clone();
        other_user.user_id = Some("other".into());
        assert!(!memory_valid_at(&other_user, "u", as_of));
        let mut not_yet = open;
        not_yet.valid_from = Some("2026-01-02T00:00:00Z".into());
        assert!(!memory_valid_at(&not_yet, "u", as_of));
    }

    #[test]
    fn quote_escapes_dql_strings() {
        assert_eq!(quote("a\"b\\c"), "\"a\\\"b\\\\c\"");
    }
}
