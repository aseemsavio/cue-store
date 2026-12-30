use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashSet;
use uuid::Uuid;

use crate::error::ApiError;
use crate::ids::new_id;
use crate::normalize::{canonical_predicate_key, norm, slug};

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct ResolvedEntity {
    pub id: Uuid,
    pub display_name: String,
    pub canonical_name: String,
    pub normalized: String,
}

/// Canonical predicate name: synonyms from `predicate_synonyms` win, otherwise a
/// normalized UPPER_SNAKE key is created.
pub async fn canonical_predicate(pool: &PgPool, raw: &str) -> Result<String, ApiError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(ApiError::validation("predicate is required"));
    }
    if raw.chars().count() > 160 {
        return Err(ApiError::validation("predicate is too long"));
    }
    let ns = norm(raw);
    if ns.is_empty() {
        return Err(ApiError::validation("predicate is invalid"));
    }
    let found: Option<String> =
        sqlx::query_scalar("SELECT predicate FROM predicate_synonyms WHERE synonym=$1")
            .bind(&ns)
            .fetch_optional(pool)
            .await?;
    if let Some(p) = found {
        return Ok(p);
    }
    let upper = canonical_predicate_key(raw);
    let by_name: Option<String> =
        sqlx::query_scalar("SELECT name FROM predicates WHERE upper(name)=upper($1) LIMIT 1")
            .bind(&upper)
            .fetch_optional(pool)
            .await?;
    if let Some(p) = by_name {
        return Ok(p);
    }
    sqlx::query("INSERT INTO predicates (name) VALUES ($1) ON CONFLICT (name) DO NOTHING")
        .bind(&upper)
        .execute(pool)
        .await?;
    Ok(upper)
}

/// Read-only predicate canonicalization for query filters (does not create predicates).
pub async fn canonical_predicate_read(pool: &PgPool, raw: &str) -> Result<String, ApiError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(ApiError::validation("predicate is required"));
    }
    let ns = norm(raw);
    let found: Option<String> =
        sqlx::query_scalar("SELECT predicate FROM predicate_synonyms WHERE synonym=$1")
            .bind(&ns)
            .fetch_optional(pool)
            .await?;
    if let Some(p) = found {
        return Ok(p);
    }
    let upper = canonical_predicate_key(raw);
    let by_name: Option<String> =
        sqlx::query_scalar("SELECT name FROM predicates WHERE upper(name)=upper($1) LIMIT 1")
            .bind(&upper)
            .fetch_optional(pool)
            .await?;
    Ok(by_name.unwrap_or(upper))
}

#[derive(sqlx::FromRow)]
struct EntityRow {
    id: Uuid,
    display_name: String,
    canonical_name: String,
}

/// Entity resolution: exact (canonical/display/alias) -> trigram similarity >= 0.92
/// -> create. Entities are tenant-scoped.
pub async fn resolve_entity(
    pool: &PgPool,
    tenant_id: &str,
    raw: &str,
    allow_create: bool,
) -> Result<Option<ResolvedEntity>, ApiError> {
    let raw_trim = raw.trim();
    if raw_trim.is_empty() {
        return Err(ApiError::validation("entity name is required"));
    }
    if raw_trim.chars().count() > 256 {
        return Err(ApiError::validation("entity name is too long"));
    }
    let ns = norm(raw_trim);
    if ns.is_empty() {
        return Err(ApiError::validation("entity name is invalid"));
    }
    let canonical = slug(&ns);
    let lower_display = raw_trim.to_lowercase();

    // 1) exact canonical/display/alias
    let exact: Option<EntityRow> = sqlx::query_as(
        r#"
        SELECT id, display_name, canonical_name
        FROM entities
        WHERE tenant_id = $1
          AND (canonical_name = $2
               OR lower(display_name) = $4
               OR $2 = ANY(aliases)
               OR $3 = ANY(aliases))
        ORDER BY (canonical_name = $2) DESC, created_at ASC
        LIMIT 1
        "#,
    )
    .bind(tenant_id)
    .bind(&canonical)
    .bind(&ns)
    .bind(&lower_display)
    .fetch_optional(pool)
    .await?;
    if let Some(e) = exact {
        return Ok(Some(ResolvedEntity {
            id: e.id,
            display_name: e.display_name,
            canonical_name: e.canonical_name,
            normalized: ns,
        }));
    }

    // 2) fuzzy trigram >= 0.92
    let fuzzy: Option<EntityRow> = sqlx::query_as(
        r#"
        SELECT id, display_name, canonical_name
        FROM entities
        WHERE tenant_id = $1 AND similarity(canonical_name, $2) >= 0.92
        ORDER BY similarity(canonical_name, $2) DESC, created_at ASC, id ASC
        LIMIT 1
        "#,
    )
    .bind(tenant_id)
    .bind(&canonical)
    .fetch_optional(pool)
    .await?;
    if let Some(e) = fuzzy {
        return Ok(Some(ResolvedEntity {
            id: e.id,
            display_name: e.display_name,
            canonical_name: e.canonical_name,
            normalized: ns,
        }));
    }

    if !allow_create {
        return Ok(None);
    }

    // 3) create (idempotent race handling); enqueue vector indexing in the
    // same transaction so a newly created entity is never missing a job.
    let id = new_id();
    let display = raw_trim.to_string();
    let mut tx = pool.begin().await?;
    let row: EntityRow = sqlx::query_as(
        r#"
        INSERT INTO entities (id, tenant_id, type, canonical_name, display_name, aliases)
        VALUES ($1, $2, 'entity', $3, $4, ARRAY[$5]::text[])
        ON CONFLICT (tenant_id, type, canonical_name)
        DO UPDATE SET display_name = entities.display_name
        RETURNING id, display_name, canonical_name
        "#,
    )
    .bind(id)
    .bind(tenant_id)
    .bind(&canonical)
    .bind(&display)
    .bind(&ns)
    .fetch_one(&mut *tx)
    .await?;
    crate::outbox::enqueue_tx(
        &mut tx,
        tenant_id,
        "qdrant",
        "entities.upsert",
        json!({"entity_ids": [row.id.to_string()]}),
    )
    .await?;
    tx.commit().await?;
    Ok(Some(ResolvedEntity {
        id: row.id,
        display_name: row.display_name,
        canonical_name: row.canonical_name,
        normalized: ns,
    }))
}

/// Entity label derived from a normalized triple for embedding/search.
pub fn derive_triple_text(subject: &str, predicate: &str, object: &str) -> String {
    let pretty = predicate.to_lowercase().replace('_', " ");
    format!("{} {} {}", subject.trim(), pretty.trim(), object.trim())
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Entity card text embedded into the entities collection: display name,
/// unique aliases, and the entity type when it is not the generic `entity`.
pub fn derive_entity_text(display_name: &str, aliases: &[String], entity_type: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut add = |raw: &str| {
        let cleaned = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if cleaned.is_empty() {
            return;
        }
        if seen.insert(cleaned.to_lowercase()) {
            out.push(cleaned);
        }
    };
    add(display_name);
    for alias in aliases {
        add(alias);
    }
    let ty = entity_type.trim();
    if !ty.is_empty() && !ty.eq_ignore_ascii_case("entity") {
        add(&ty.replace('_', " "));
    }
    out.join(" ")
}

/// Qdrant payload stored for an entity point.
pub fn entity_payload(
    tenant_id: &str,
    id: Uuid,
    entity_type: &str,
    canonical_name: &str,
    display_name: &str,
) -> Value {
    json!({
        "kind": "entity",
        "tenant_id": tenant_id,
        "entity_id": id.to_string(),
        "entity_type": entity_type,
        "canonical_name": canonical_name,
        "name": display_name
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triple_text_is_readable_and_stable() {
        assert_eq!(
            derive_triple_text(" Alice ", "WORKS_AT", " Acme Corp "),
            "Alice works at Acme Corp"
        );
    }

    #[test]
    fn entity_text_dedupes_aliases_and_skips_generic_type() {
        let aliases = vec![
            "Alice".into(),
            "   ".into(),
            "alice smith".into(),
            "A  Smith".into(),
        ];
        assert_eq!(
            derive_entity_text(" Alice ", &aliases, "entity"),
            "Alice alice smith A Smith"
        );
        assert_eq!(
            derive_entity_text("Acme", &[], "organization"),
            "Acme organization"
        );
        assert_eq!(derive_entity_text("", &[], "entity"), "");
    }

    #[test]
    fn entity_payload_carries_scope_and_card_fields() {
        let id = Uuid::from_u128(7);
        let p = entity_payload("tenant-a", id, "entity", "alice", "Alice");
        assert_eq!(p["kind"], "entity");
        assert_eq!(p["tenant_id"], "tenant-a");
        assert_eq!(p["entity_id"], id.to_string());
        assert_eq!(p["entity_type"], "entity");
        assert_eq!(p["name"], "Alice");
    }
}
