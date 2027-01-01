use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;

use crate::{
    LegacyBackupCompanionSharedMemoryPlan, LegacyBackupConversionNotice,
    LegacyBackupConversionNoticeKind, LegacyBackupDocumentKind,
};

const JSON_LIMIT: usize = 256 * 1024 * 1024;
const TEXT_LIMIT: usize = lettuce_memory::MAX_MEMORY_TEXT_BYTES;

#[derive(Debug)]
pub struct LegacyBackupMemoryEmbeddingPlan {
    pub owners: Vec<LegacyBackupMemoryEmbeddingOwner>,
    pub skipped: Vec<crate::LegacyImportSkip>,
    pub notices: Vec<LegacyBackupConversionNotice>,
    pub source: LegacyBackupCompanionSharedMemoryPlan,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LegacyBackupMemoryEmbeddingOwner {
    pub ordinal: u64,
    pub source_id: String,
    pub kind: LegacyBackupMemoryOwnerKind,
    pub memory_embeddings_json: String,
    pub memories: Vec<LegacyBackupMemoryEmbedding>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LegacyBackupMemoryOwnerKind {
    DirectConversation,
    GroupConversation,
    CompanionShared,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LegacyBackupMemoryEmbedding {
    pub ordinal: u64,
    pub id: String,
    pub text: String,
    pub embedding: Vec<f32>,
    pub created_at: i64,
    pub token_count: u32,
    pub is_cold: bool,
    pub last_accessed_at: i64,
    pub importance_score: f32,
    pub persistence_importance: f32,
    pub prompt_importance: f32,
    pub volatility: f32,
    pub is_pinned: bool,
    pub access_count: u32,
    pub embedding_source_version: Option<String>,
    pub embedding_dimensions: Option<usize>,
    pub match_score: Option<f32>,
    pub category: Option<String>,
    pub observed_at: Option<i64>,
    pub observed_time_precision: Option<String>,
    pub canonical_entities: Vec<LegacyBackupMemoryEntityAnchor>,
    pub fact_signature: Option<String>,
    pub fact_polarity: Option<i8>,
    pub source_role: Option<String>,
    pub source_message_id: Option<String>,
    pub superseded_by: Option<String>,
    pub superseded_at: Option<i64>,
    pub supersedes: Vec<String>,
    pub materialization: LegacyBackupMemoryMaterialization,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LegacyBackupMemoryEntityAnchor {
    pub label: String,
    pub surface: String,
    pub canonical_key: String,
    pub canonical_name: String,
    pub confidence: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyBackupMemoryMaterialization {
    InitialItemAndProjection,
    InitialItemNeedsProjection,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LegacyBackupMemoryEmbeddingError {
    #[error("legacy backup memory-embedding document is malformed")]
    Malformed { field: String },
    #[error("legacy backup memory-embedding document exceeds its record limit: {reason}")]
    LimitExceeded { reason: &'static str },
    #[error("legacy backup memory-embedding copies disagree")]
    Conflict { field: String },
}

#[derive(Deserialize)]
struct OwnerRow {
    session_id: String,
    session_kind: String,
    memory_embeddings: String,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MemoryRow {
    id: String,
    text: String,
    embedding: Vec<f32>,
    #[serde(default, deserialize_with = "crate::deserialize_legacy_timestamp")]
    created_at: i64,
    #[serde(default)]
    token_count: u32,
    #[serde(default)]
    is_cold: bool,
    #[serde(default, deserialize_with = "crate::deserialize_legacy_timestamp")]
    last_accessed_at: i64,
    #[serde(default = "full_score")]
    importance_score: f32,
    #[serde(default = "full_score")]
    persistence_importance: f32,
    #[serde(default = "full_score")]
    prompt_importance: f32,
    #[serde(default = "legacy_volatility")]
    volatility: f32,
    #[serde(default)]
    is_pinned: bool,
    #[serde(default)]
    access_count: u32,
    #[serde(default)]
    embedding_source_version: Option<String>,
    #[serde(default)]
    embedding_dimensions: Option<usize>,
    #[serde(default)]
    match_score: Option<f32>,
    #[serde(default)]
    category: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::deserialize_optional_legacy_timestamp"
    )]
    observed_at: Option<i64>,
    #[serde(default)]
    observed_time_precision: Option<String>,
    #[serde(default)]
    canonical_entities: Vec<EntityAnchorRow>,
    #[serde(default)]
    fact_signature: Option<String>,
    #[serde(default)]
    fact_polarity: Option<i8>,
    #[serde(default)]
    source_role: Option<String>,
    #[serde(default)]
    source_message_id: Option<String>,
    #[serde(default)]
    superseded_by: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::deserialize_optional_legacy_timestamp"
    )]
    superseded_at: Option<i64>,
    #[serde(default)]
    supersedes: Vec<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EntityAnchorRow {
    label: String,
    surface: String,
    canonical_key: String,
    canonical_name: String,
    #[serde(default)]
    confidence: f32,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

pub fn plan_legacy_backup_memory_embeddings(
    source: LegacyBackupCompanionSharedMemoryPlan,
) -> Result<LegacyBackupMemoryEmbeddingPlan, LegacyBackupMemoryEmbeddingError> {
    let document = source
        .source
        .source
        .source
        .source
        .source
        .source
        .source
        .authored
        .configuration
        .source
        .documents
        .iter()
        .find(|document| document.kind == LegacyBackupDocumentKind::MemoryEmbeddings);
    let mut notices = source.notices.clone();
    let mut skipped = Vec::new();
    let rows = match document {
        Some(document) => serde_json::from_slice(&document.bytes).map_err(|_| malformed("$"))?,
        None => {
            notices.push(notice(LegacyBackupConversionNoticeKind::Absent, "$"));
            Vec::new()
        }
    };
    let owners = map_owners(rows, &source, &mut skipped, &mut notices)?;
    notices.sort();
    notices.dedup();
    skipped.sort();
    skipped.dedup();
    Ok(LegacyBackupMemoryEmbeddingPlan {
        owners,
        skipped,
        notices,
        source,
    })
}

/// Maps every owner's memories. Legacy moved a conversation's memories out of
/// the conversation row only when it next saved that conversation, so an owner
/// without a row of its own is read from its embedded copy.
fn map_owners(
    mut rows: Vec<OwnerRow>,
    source: &LegacyBackupCompanionSharedMemoryPlan,
    skipped: &mut Vec<crate::LegacyImportSkip>,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) -> Result<Vec<LegacyBackupMemoryEmbeddingOwner>, LegacyBackupMemoryEmbeddingError> {
    let group = &source.source.source;
    let direct = &group.source;
    let embedded = embedded_copies(source);
    let listed = rows
        .iter()
        .map(|row| (row.session_kind.clone(), row.session_id.clone()))
        .collect::<BTreeSet<_>>();
    rows.extend(
        embedded
            .iter()
            .filter(|(_, raw)| **raw != "[]")
            .map(|((kind, source_id), raw)| OwnerRow {
                session_id: source_id.clone(),
                session_kind: owner_kind_name(*kind).to_owned(),
                memory_embeddings: (*raw).to_owned(),
                extra: BTreeMap::new(),
            })
            .filter(|row| !listed.contains(&(row.session_kind.clone(), row.session_id.clone()))),
    );
    let mut identities = BTreeSet::new();
    let mut owners = Vec::with_capacity(rows.len());
    for (index, row) in rows.into_iter().enumerate() {
        let path = format!("[{index}]");
        report_extra(&path, &row.extra, notices);
        validate_identifier(&row.session_id, &format!("{path}.session_id"))?;
        let kind = match row.session_kind.as_str() {
            "session" => LegacyBackupMemoryOwnerKind::DirectConversation,
            "group_session" => LegacyBackupMemoryOwnerKind::GroupConversation,
            "companion_shared" => LegacyBackupMemoryOwnerKind::CompanionShared,
            _ => return Err(malformed(format!("{path}.session_kind"))),
        };
        if !identities.insert((kind, row.session_id.clone())) {
            return Err(malformed(format!("{path}.session_id")));
        }
        let owner_exists = match kind {
            LegacyBackupMemoryOwnerKind::DirectConversation => direct
                .sessions
                .iter()
                .any(|session| session.source_id == row.session_id),
            LegacyBackupMemoryOwnerKind::GroupConversation => group
                .sessions
                .iter()
                .any(|session| session.source_id == row.session_id),
            LegacyBackupMemoryOwnerKind::CompanionShared => source
                .states
                .iter()
                .any(|state| state.character_id.to_string() == row.session_id),
        };
        if !owner_exists {
            notices.push(notice(
                LegacyBackupConversionNoticeKind::Lossy,
                &format!("{path}.session_id"),
            ));
            continue;
        }
        if embedded.get(&(kind, row.session_id.clone())).copied()
            != Some(row.memory_embeddings.as_str())
        {
            return Err(conflict(format!("{path}.memory_embeddings")));
        }
        let Some(parsed) = parse_rows(&row.memory_embeddings)? else {
            skip_value(&format!("{path}.memory_embeddings"), skipped, notices);
            continue;
        };
        let source_message_ids = source_message_ids(kind, &row.session_id, source);
        let memories = map_memories(parsed, &source_message_ids, &path, skipped, notices)?;
        owners.push(LegacyBackupMemoryEmbeddingOwner {
            ordinal: u64::try_from(index).map_err(|_| {
                LegacyBackupMemoryEmbeddingError::LimitExceeded {
                    reason: "owner ordinal exceeds the u64 range",
                }
            })?,
            source_id: row.session_id,
            kind,
            memory_embeddings_json: row.memory_embeddings,
            memories,
        });
    }
    Ok(owners)
}

fn embedded_copies(
    source: &LegacyBackupCompanionSharedMemoryPlan,
) -> BTreeMap<(LegacyBackupMemoryOwnerKind, String), &str> {
    let group = &source.source.source;
    let direct = &group.source;
    let mut copies = BTreeMap::new();
    for session in &direct.sessions {
        copies.insert(
            (
                LegacyBackupMemoryOwnerKind::DirectConversation,
                session.source_id.clone(),
            ),
            session.memory_embeddings_json.as_str(),
        );
    }
    for session in &group.sessions {
        copies.insert(
            (
                LegacyBackupMemoryOwnerKind::GroupConversation,
                session.source_id.clone(),
            ),
            session.memory_embeddings_json.as_str(),
        );
    }
    for state in &source.states {
        copies.insert(
            (
                LegacyBackupMemoryOwnerKind::CompanionShared,
                state.character_id.to_string(),
            ),
            state.memory_embeddings_json.as_str(),
        );
    }
    copies
}

fn map_memories(
    rows: Vec<Value>,
    source_message_ids: &BTreeSet<&str>,
    parent_path: &str,
    skipped: &mut Vec<crate::LegacyImportSkip>,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) -> Result<Vec<LegacyBackupMemoryEmbedding>, LegacyBackupMemoryEmbeddingError> {
    let mut ids = BTreeSet::new();
    let mut created_at_values = BTreeSet::new();
    let mut memories = Vec::with_capacity(rows.len());
    for (index, row) in rows.into_iter().enumerate() {
        let path = format!("{parent_path}.memory_embeddings[{index}]");
        let Some(mut row) = memory_row(row, &path, skipped, notices) else {
            skip_value(&path, skipped, notices);
            continue;
        };
        report_extra(&path, &row.extra, notices);
        if !valid_identifier(&row.id) || !ids.insert(row.id.clone()) {
            skip_value(&format!("{path}.id"), skipped, notices);
            continue;
        }
        if !valid_text(&row.text) {
            ids.remove(&row.id);
            skip_value(&format!("{path}.text"), skipped, notices);
            continue;
        }
        for field in repair_memory(&mut row) {
            skip_value(&format!("{path}.{field}"), skipped, notices);
        }
        if !created_at_values.insert(row.created_at) {
            notices.push(notice(
                LegacyBackupConversionNoticeKind::Lossy,
                &format!("{parent_path}.memory_embeddings[].created_at_order"),
            ));
        }
        // Legacy kept a memory whose source message or chat was deleted.
        let source_exists = row
            .source_message_id
            .as_deref()
            .is_some_and(|value| source_message_ids.contains(value));
        if !source_exists {
            if row.source_message_id.take().is_some() || row.source_role.is_some() {
                skip_reference(
                    &format!("{path}.source_message_id"),
                    crate::LegacyImportSkipReason::MissingMessage,
                    skipped,
                    notices,
                );
            }
            row.source_role = None;
        }
        if row.observed_at.is_none()
            || (row.source_role.is_none() && row.observed_time_precision.as_deref() != Some("user"))
        {
            row.observed_at = None;
            row.observed_time_precision = None;
        }
        let canonical_entities = row
            .canonical_entities
            .into_iter()
            .enumerate()
            .map(|(anchor_index, anchor)| {
                report_extra(
                    &format!("{path}.canonical_entities[{anchor_index}]"),
                    &anchor.extra,
                    notices,
                );
                LegacyBackupMemoryEntityAnchor {
                    label: anchor.label,
                    surface: anchor.surface,
                    canonical_key: anchor.canonical_key,
                    canonical_name: anchor.canonical_name,
                    confidence: anchor.confidence,
                }
            })
            .collect::<Vec<_>>();
        // Legacy generated six-digit string identities. Materialization derives
        // a space-owned UUID from that string, including supersession links.
        let materialization = if row.embedding.is_empty() || row.embedding_source_version.is_none()
        {
            LegacyBackupMemoryMaterialization::InitialItemNeedsProjection
        } else {
            LegacyBackupMemoryMaterialization::InitialItemAndProjection
        };
        memories.push(LegacyBackupMemoryEmbedding {
            ordinal: u64::try_from(index).map_err(|_| {
                LegacyBackupMemoryEmbeddingError::LimitExceeded {
                    reason: "memory ordinal exceeds the u64 range",
                }
            })?,
            id: row.id,
            text: row.text,
            embedding: row.embedding,
            created_at: row.created_at,
            token_count: row.token_count,
            is_cold: row.is_cold,
            last_accessed_at: row.last_accessed_at,
            importance_score: row.importance_score,
            persistence_importance: row.persistence_importance,
            prompt_importance: row.prompt_importance,
            volatility: row.volatility,
            is_pinned: row.is_pinned,
            access_count: row.access_count,
            embedding_source_version: row.embedding_source_version,
            embedding_dimensions: row.embedding_dimensions,
            match_score: row.match_score,
            category: row.category,
            observed_at: row.observed_at,
            observed_time_precision: row.observed_time_precision,
            canonical_entities,
            fact_signature: row.fact_signature,
            fact_polarity: row.fact_polarity,
            source_role: row.source_role,
            source_message_id: row.source_message_id,
            superseded_by: row.superseded_by,
            superseded_at: row.superseded_at,
            supersedes: row.supersedes,
            materialization,
        });
    }
    // Legacy left links to a memory behind when that memory was deleted.
    for memory in &mut memories {
        let links = memory.supersedes.len() + usize::from(memory.superseded_by.is_some());
        memory.supersedes.retain(|id| ids.contains(id));
        if memory
            .superseded_by
            .take_if(|id| !ids.contains(id))
            .is_some()
        {
            memory.superseded_at = None;
        }
        if memory.supersedes.len() + usize::from(memory.superseded_by.is_some()) != links {
            skip_reference(
                &format!(
                    "{parent_path}.memory_embeddings[{}].supersession",
                    memory.ordinal
                ),
                crate::LegacyImportSkipReason::IncompatibleReference,
                skipped,
                notices,
            );
        }
    }
    Ok(memories)
}

fn source_message_ids<'a>(
    kind: LegacyBackupMemoryOwnerKind,
    source_id: &str,
    source: &'a LegacyBackupCompanionSharedMemoryPlan,
) -> BTreeSet<&'a str> {
    let group = &source.source.source;
    let direct = &group.source;
    match kind {
        LegacyBackupMemoryOwnerKind::DirectConversation => direct
            .sessions
            .iter()
            .filter(|session| session.source_id == source_id)
            .flat_map(|session| session.messages.iter())
            .map(|message| message.source_id.as_str())
            .collect(),
        LegacyBackupMemoryOwnerKind::GroupConversation => group
            .sessions
            .iter()
            .filter(|session| session.source_id == source_id)
            .flat_map(|session| session.messages.iter())
            .map(|message| message.source_id.as_str())
            .collect(),
        LegacyBackupMemoryOwnerKind::CompanionShared => direct
            .sessions
            .iter()
            .filter(|session| session.character_source_id == source_id)
            .flat_map(|session| session.messages.iter())
            .map(|message| message.source_id.as_str())
            .collect(),
    }
}

/// Reads a stored memory; a field of the wrong type falls back to its default,
/// and only a memory without a usable id or text is lost.
fn memory_row(
    value: Value,
    path: &str,
    skipped: &mut Vec<crate::LegacyImportSkip>,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) -> Option<MemoryRow> {
    if let Ok(row) = MemoryRow::deserialize(&value) {
        return Some(row);
    }
    let Value::Object(mut object) = value else {
        return None;
    };
    for key in object.keys().cloned().collect::<Vec<_>>() {
        let mut probe = serde_json::Map::from_iter([
            ("id".to_owned(), Value::String(String::new())),
            ("text".to_owned(), Value::String(String::new())),
            ("embedding".to_owned(), Value::Array(Vec::new())),
        ]);
        probe.insert(key.clone(), object[&key].clone());
        if MemoryRow::deserialize(Value::Object(probe)).is_err() {
            object.remove(&key);
            skip_value(&format!("{path}.{key}"), skipped, notices);
        }
    }
    object
        .entry("embedding")
        .or_insert_with(|| Value::Array(Vec::new()));
    serde_json::from_value(Value::Object(object)).ok()
}

/// Brings damaged values back into what a memory accepts and names them.
fn repair_memory(row: &mut MemoryRow) -> Vec<&'static str> {
    let mut repaired = Vec::new();
    for (field, value, default) in [
        ("importance_score", &mut row.importance_score, full_score()),
        (
            "persistence_importance",
            &mut row.persistence_importance,
            full_score(),
        ),
        (
            "prompt_importance",
            &mut row.prompt_importance,
            full_score(),
        ),
        ("volatility", &mut row.volatility, legacy_volatility()),
    ] {
        if !value.is_finite() || !(0.0..=1.0).contains(value) {
            *value = if value.is_finite() {
                value.clamp(0.0, 1.0)
            } else {
                default
            };
            repaired.push(field);
        }
    }
    if row.is_pinned && row.is_cold {
        row.is_cold = false;
        repaired.push("is_cold");
    }
    // A memory without an embedding is embedded again after the import.
    // Older inline embeddings did not store a separate dimension count.
    if row.embedding_dimensions.is_none() && !row.embedding.is_empty() {
        row.embedding_dimensions = Some(row.embedding.len());
    }
    let dimensions = row.embedding_dimensions.unwrap_or_default();
    if dimensions != row.embedding.len()
        || !matches!(dimensions, 0 | 64 | 128 | 256 | 512 | 768)
        || row.embedding.iter().any(|value| !value.is_finite())
    {
        row.embedding.clear();
        row.embedding_dimensions = None;
        repaired.push("embedding");
    }
    if row
        .match_score
        .take_if(|value| !value.is_finite())
        .is_some()
    {
        repaired.push("match_score");
    }
    if row
        .category
        .take_if(|value| !known_category(value))
        .is_some()
    {
        repaired.push("category");
    }
    if row
        .source_role
        .take_if(|value| !matches!(value.as_str(), "user" | "assistant"))
        .is_some()
    {
        row.source_message_id = None;
        repaired.push("source_role");
    }
    if row
        .observed_time_precision
        .take_if(|value| !matches!(value.as_str(), "user" | "turn"))
        .is_some()
    {
        repaired.push("observed_time_precision");
    }
    for (field, value) in [
        (
            "embedding_source_version",
            &mut row.embedding_source_version,
        ),
        ("fact_signature", &mut row.fact_signature),
    ] {
        if value.take_if(|value| !valid_text(value)).is_some() {
            repaired.push(field);
        }
    }
    if row
        .fact_polarity
        .take_if(|value| !(-1..=1).contains(value))
        .is_some()
    {
        repaired.push("fact_polarity");
    }
    let id = row.id.as_str();
    if row.superseded_by.is_some() != row.superseded_at.is_some()
        || row.superseded_by.as_deref() == Some(id)
    {
        row.superseded_by = None;
        row.superseded_at = None;
        repaired.push("superseded_by");
    }
    let links = row.supersedes.len();
    row.supersedes.retain(|value| value != id);
    if row.supersedes.len() != links {
        repaired.push("supersedes");
    }
    repaired
}

fn known_category(value: &str) -> bool {
    matches!(
        value,
        "character_trait"
            | "relationship"
            | "plot_event"
            | "world_detail"
            | "preference"
            | "other"
            | "milestone"
            | "boundary"
            | "profile"
            | "routine"
            | "episodic"
            | "emotional_snapshot"
    )
}

fn parse_rows(raw: &str) -> Result<Option<Vec<Value>>, LegacyBackupMemoryEmbeddingError> {
    if raw.len() > JSON_LIMIT {
        return Err(LegacyBackupMemoryEmbeddingError::LimitExceeded {
            reason: "json document exceeds the size limit",
        });
    }
    Ok(serde_json::from_str(raw).ok())
}

fn valid_text(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= TEXT_LIMIT && !value.contains('\0')
}

fn valid_identifier(value: &str) -> bool {
    !value.trim().is_empty()
        && value.trim() == value
        && value.len() <= 1_024
        && !value.chars().any(char::is_control)
}

fn validate_identifier(value: &str, field: &str) -> Result<(), LegacyBackupMemoryEmbeddingError> {
    if valid_identifier(value) {
        Ok(())
    } else {
        Err(malformed(field))
    }
}

fn skip_value(
    field: &str,
    skipped: &mut Vec<crate::LegacyImportSkip>,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) {
    let reason = crate::LegacyImportSkipReason::MalformedLegacyValue;
    skip_reference(field, reason, skipped, notices);
}

fn skip_reference(
    field: &str,
    reason: crate::LegacyImportSkipReason,
    skipped: &mut Vec<crate::LegacyImportSkip>,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) {
    skipped.push(crate::LegacyImportSkip {
        kind: crate::LegacyImportSkipKind::LegacyValue,
        source_key: format!("memory_embeddings:{field}"),
        reason,
    });
    notices.push(notice(LegacyBackupConversionNoticeKind::Lossy, field));
}

fn report_extra(
    path: &str,
    extra: &BTreeMap<String, Value>,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) {
    for field in extra.keys() {
        notices.push(notice(
            LegacyBackupConversionNoticeKind::Unsupported,
            &format!("{path}.{field}"),
        ));
    }
}

fn owner_kind_name(kind: LegacyBackupMemoryOwnerKind) -> &'static str {
    match kind {
        LegacyBackupMemoryOwnerKind::DirectConversation => "session",
        LegacyBackupMemoryOwnerKind::GroupConversation => "group_session",
        LegacyBackupMemoryOwnerKind::CompanionShared => "companion_shared",
    }
}

fn notice(kind: LegacyBackupConversionNoticeKind, field: &str) -> LegacyBackupConversionNotice {
    LegacyBackupConversionNotice {
        kind,
        document: LegacyBackupDocumentKind::MemoryEmbeddings,
        field: field.to_owned(),
    }
}

fn malformed(field: impl Into<String>) -> LegacyBackupMemoryEmbeddingError {
    LegacyBackupMemoryEmbeddingError::Malformed {
        field: field.into(),
    }
}

fn conflict(field: impl Into<String>) -> LegacyBackupMemoryEmbeddingError {
    LegacyBackupMemoryEmbeddingError::Conflict {
        field: field.into(),
    }
}

const fn full_score() -> f32 {
    1.0
}

const fn legacy_volatility() -> f32 {
    0.4
}

#[cfg(test)]
mod tests {
    use lettuce_types::ContentHash;
    use serde_json::{Value, json};
    use uuid::Uuid;
    use zeroize::Zeroizing;

    use super::*;
    use crate::{
        LegacyBackupDocument, LegacyBackupInventory, plan_legacy_backup_asr,
        plan_legacy_backup_authored, plan_legacy_backup_authored_media,
        plan_legacy_backup_companion_shared_memory, plan_legacy_backup_configuration,
        plan_legacy_backup_direct_sessions, plan_legacy_backup_group_sessions,
        plan_legacy_backup_pricing, plan_legacy_backup_scheduled_notes, plan_legacy_backup_usage,
    };

    fn id(value: u128) -> String {
        Uuid::from_u128(value).to_string()
    }

    fn document(kind: LegacyBackupDocumentKind, value: Value) -> LegacyBackupDocument {
        LegacyBackupDocument {
            kind,
            bytes: Zeroizing::new(serde_json::to_vec(&value).expect("fixture document")),
        }
    }

    fn memory(memory_id: &str, dimensions: usize) -> Value {
        json!({
            "id": memory_id,
            "text": "The garden gate is blue.",
            "embedding": vec![0.25_f32; dimensions],
            "createdAt": 10,
            "tokenCount": 6,
            "isCold": false,
            "lastAccessedAt": 20,
            "importanceScore": 0.9,
            "persistenceImportance": 0.8,
            "promptImportance": 0.7,
            "volatility": 0.4,
            "isPinned": true,
            "accessCount": 3,
            "embeddingSourceVersion": "v4",
            "embeddingDimensions": dimensions,
            "matchScore": null,
            "category": "world_detail",
            "observedAt": null,
            "observedTimePrecision": null,
            "canonicalEntities": [],
            "factSignature": null,
            "factPolarity": null,
            "sourceRole": null,
            "sourceMessageId": null,
            "supersededBy": null,
            "supersededAt": null,
            "supersedes": []
        })
    }

    fn session(session_id: &str, character_id: &str, embeddings: &str) -> Value {
        json!({
            "id": session_id,
            "character_id": character_id,
            "title": "Conversation",
            "parent_session_id": null,
            "branched_from_message_id": null,
            "root_session_id": session_id,
            "background_image_path": null,
            "system_prompt": null,
            "mode": "roleplay",
            "selected_scene_id": null,
            "author_note": null,
            "persona_id": null,
            "persona_disabled": false,
            "voice_autoplay": false,
            "prompt_template_id": null,
            "lorebook_ids_override": null,
            "temperature": null,
            "top_p": null,
            "max_output_tokens": null,
            "frequency_penalty": null,
            "presence_penalty": null,
            "top_k": null,
            "advanced_model_settings": null,
            "companion_state": null,
            "memories": "[]",
            "memory_embeddings": embeddings,
            "memory_summary": null,
            "memory_summary_token_count": 0,
            "memory_tool_events": "[]",
            "memory_status": "idle",
            "memory_error": null,
            "memory_progress_step": null,
            "archived": false,
            "created_at": 1,
            "updated_at": 20,
            "messages": []
        })
    }

    fn source(
        standalone: Option<Value>,
        embedded: &str,
        character_id: &str,
        session_id: &str,
    ) -> LegacyBackupCompanionSharedMemoryPlan {
        let mut documents = vec![
            document(
                LegacyBackupDocumentKind::Characters,
                json!([{
                    "id": character_id,
                    "name": "Mira",
                    "mode": "roleplay",
                    "created_at": 1,
                    "updated_at": 20
                }]),
            ),
            document(
                LegacyBackupDocumentKind::Sessions,
                json!([session(session_id, character_id, embedded)]),
            ),
        ];
        if let Some(standalone) = standalone {
            documents.push(document(
                LegacyBackupDocumentKind::MemoryEmbeddings,
                standalone,
            ));
        }
        let inventory = LegacyBackupInventory {
            warnings: Vec::new(),
            version: 1,
            created_at: 1,
            app_version: "legacy".into(),
            source_hash: ContentHash::parse("bb".repeat(32)).expect("source hash"),
            documents,
            media: Vec::new(),
        };
        let configuration =
            plan_legacy_backup_configuration(inventory).expect("configuration plan");
        let authored = plan_legacy_backup_authored(configuration).expect("authored plan");
        let media = plan_legacy_backup_authored_media(authored).expect("media plan");
        let asr = plan_legacy_backup_asr(media).expect("ASR plan");
        let usage = plan_legacy_backup_usage(asr).expect("usage plan");
        let pricing = plan_legacy_backup_pricing(usage).expect("pricing plan");
        let direct = plan_legacy_backup_direct_sessions(pricing).expect("direct session plan");
        let group = plan_legacy_backup_group_sessions(direct).expect("group session plan");
        let notes = plan_legacy_backup_scheduled_notes(group).expect("scheduled-note plan");
        plan_legacy_backup_companion_shared_memory(notes).expect("shared-memory plan")
    }

    #[test]
    fn legacy_short_memory_ids_and_supersession_materialize() {
        let character_id = id(41);
        let session_id = id(42);
        let mut old = memory("123456", 64);
        old["supersededBy"] = json!("654321");
        old["supersededAt"] = json!(20);
        let mut replacement = memory("654321", 64);
        replacement["supersedes"] = json!(["123456"]);
        let raw = serde_json::to_string(&json!([old, replacement])).expect("memory JSON");
        let plan = plan_legacy_backup_memory_embeddings(source(
            Some(json!([{
                "session_id": session_id,
                "session_kind": "session",
                "memory_embeddings": raw
            }])),
            &raw,
            &character_id,
            &session_id,
        ))
        .expect("short legacy identities are valid");
        assert_eq!(plan.owners[0].memories.len(), 2);
        for memory in &plan.owners[0].memories {
            assert_eq!(
                memory.materialization,
                LegacyBackupMemoryMaterialization::InitialItemAndProjection
            );
        }
        assert_eq!(
            plan.owners[0].memories[0].superseded_by.as_deref(),
            Some("654321")
        );
        assert_eq!(plan.owners[0].memories[1].supersedes, ["123456"]);
    }

    #[test]
    fn standalone_embeddings_preserve_every_field_and_match_embedded_copy() {
        let character_id = id(1);
        let session_id = id(2);
        let memory_id = id(3);
        let raw = serde_json::to_string(&json!([memory(&memory_id, 64)])).expect("memory JSON");
        let standalone = json!([{
            "session_id": session_id,
            "session_kind": "session",
            "memory_embeddings": raw
        }]);
        let plan = plan_legacy_backup_memory_embeddings(source(
            Some(standalone),
            &raw,
            &character_id,
            &session_id,
        ))
        .expect("embedding plan");
        let owner = &plan.owners[0];
        let memory = &owner.memories[0];
        assert_eq!(owner.kind, LegacyBackupMemoryOwnerKind::DirectConversation);
        assert_eq!(owner.memory_embeddings_json, raw);
        assert_eq!(memory.embedding.len(), 64);
        assert_eq!(memory.token_count, 6);
        assert!(memory.is_pinned);
        assert_eq!(memory.embedding_source_version.as_deref(), Some("v4"));
        assert_eq!(
            memory.materialization,
            LegacyBackupMemoryMaterialization::InitialItemAndProjection
        );
    }

    #[test]
    fn companion_and_null_categories_import_without_retaining_only_evidence() {
        for category in [
            json!("milestone"),
            json!("boundary"),
            json!("profile"),
            json!("routine"),
            json!("episodic"),
            json!("emotional_snapshot"),
            Value::Null,
        ] {
            let character_id = id(41);
            let session_id = id(42);
            let mut row = memory(&id(43), 64);
            row["category"] = category.clone();
            let raw = serde_json::to_string(&json!([row])).expect("memory JSON");
            let standalone = json!([{
                "session_id": session_id,
                "session_kind": "session",
                "memory_embeddings": raw
            }]);
            let plan = plan_legacy_backup_memory_embeddings(source(
                Some(standalone),
                &raw,
                &character_id,
                &session_id,
            ))
            .expect("embedding plan");
            let memory = &plan.owners[0].memories[0];
            assert_eq!(memory.category, category.as_str().map(str::to_owned));
            assert_eq!(
                memory.materialization,
                LegacyBackupMemoryMaterialization::InitialItemAndProjection
            );
        }
    }

    #[test]
    fn user_observed_time_imports_as_an_item_with_its_projection() {
        let character_id = id(41);
        let session_id = id(42);
        let mut row = memory(&id(43), 64);
        row["observedAt"] = json!(15);
        row["observedTimePrecision"] = json!("user");
        let raw = serde_json::to_string(&json!([row])).expect("memory JSON");
        let standalone = json!([{
            "session_id": session_id,
            "session_kind": "session",
            "memory_embeddings": raw
        }]);
        let plan = plan_legacy_backup_memory_embeddings(source(
            Some(standalone),
            &raw,
            &character_id,
            &session_id,
        ))
        .expect("embedding plan");
        let memory = &plan.owners[0].memories[0];
        assert_eq!(memory.observed_at, Some(15));
        assert_eq!(memory.observed_time_precision.as_deref(), Some("user"));
        assert_eq!(
            memory.materialization,
            LegacyBackupMemoryMaterialization::InitialItemAndProjection
        );
    }

    #[test]
    fn signed_and_wrapped_memory_dates_are_preserved_without_losing_materialization() {
        let character = id(50);
        let session = id(51);
        for date in [i64::MIN, -315_619_200_000, -1, 0, i64::MAX] {
            for encoded in [json!(date), json!(u64::from_le_bytes(date.to_le_bytes()))] {
                let mut row = memory(&id(52), 64);
                row["createdAt"] = encoded.clone();
                row["lastAccessedAt"] = encoded.clone();
                row["observedAt"] = encoded;
                row["observedTimePrecision"] = json!("user");
                let raw = serde_json::to_string(&json!([row])).expect("JSON");
                let standalone = json!([{ "session_id": session, "session_kind": "session", "memory_embeddings": raw }]);
                let plan = plan_legacy_backup_memory_embeddings(source(
                    Some(standalone),
                    &raw,
                    &character,
                    &session,
                ))
                .expect("signed memory dates");
                let stored = &plan.owners[0].memories[0];
                assert_eq!(stored.created_at, date);
                assert_eq!(stored.last_accessed_at, date);
                assert_eq!(stored.observed_at, Some(date));
                assert_eq!(
                    stored.materialization,
                    LegacyBackupMemoryMaterialization::InitialItemAndProjection
                );
                assert_eq!(plan.owners[0].memory_embeddings_json, raw);
            }
        }
    }

    #[test]
    fn missing_standalone_document_is_explicit_when_embedded_copy_is_empty() {
        let character_id = id(10);
        let session_id = id(11);
        let plan =
            plan_legacy_backup_memory_embeddings(source(None, "[]", &character_id, &session_id))
                .expect("empty embedding plan");
        assert!(plan.owners.is_empty());
        assert!(plan.notices.iter().any(|notice| {
            notice.document == LegacyBackupDocumentKind::MemoryEmbeddings
                && notice.kind == LegacyBackupConversionNoticeKind::Absent
        }));
    }

    #[test]
    fn memories_still_embedded_in_their_conversation_are_imported() {
        let character_id = id(51);
        let session_id = id(52);
        let raw = serde_json::to_string(&json!([
            { "id": "123456", "text": "The garden gate is blue.", "embedding": vec![0.25_f32; 64] }
        ]))
        .expect("memory JSON");
        for standalone in [None, Some(json!([]))] {
            let plan = plan_legacy_backup_memory_embeddings(source(
                standalone,
                &raw,
                &character_id,
                &session_id,
            ))
            .expect("embedded memories");
            assert_eq!(plan.owners.len(), 1);
            assert_eq!(plan.owners[0].source_id, session_id);
            assert_eq!(
                plan.owners[0].kind,
                LegacyBackupMemoryOwnerKind::DirectConversation
            );
            assert_eq!(plan.owners[0].memories[0].id, "123456");
            assert_eq!(plan.owners[0].memories[0].embedding_dimensions, Some(64));
            assert_eq!(plan.owners[0].memories[0].embedding.len(), 64);
            assert_eq!(plan.owners[0].memories[0].text, "The garden gate is blue.");
            assert!(plan.skipped.is_empty());
        }
    }

    #[test]
    fn standalone_embeddings_reject_conflicting_copies() {
        let character_id = id(20);
        let session_id = id(21);
        let memory_id = id(22);
        let valid_raw =
            serde_json::to_string(&json!([memory(&memory_id, 64)])).expect("valid memory JSON");
        let conflicting_raw = serde_json::to_string(&json!([memory(&memory_id, 128)]))
            .expect("conflicting memory JSON");
        let conflicting = json!([{
            "session_id": session_id,
            "session_kind": "session",
            "memory_embeddings": conflicting_raw
        }]);
        assert!(matches!(
            plan_legacy_backup_memory_embeddings(source(
                Some(conflicting),
                &valid_raw,
                &character_id,
                &session_id,
            )),
            Err(LegacyBackupMemoryEmbeddingError::Conflict { ref field })
                if field == "[0].memory_embeddings"
        ));
    }

    fn plan_memories(
        rows: Value,
        character_id: &str,
        session_id: &str,
    ) -> LegacyBackupMemoryEmbeddingPlan {
        let raw = rows.to_string();
        let standalone = json!([
            { "session_id": session_id, "session_kind": "session", "memory_embeddings": raw },
            { "session_id": id(999), "session_kind": "session", "memory_embeddings": raw }
        ]);
        plan_legacy_backup_memory_embeddings(source(
            Some(standalone),
            &raw,
            character_id,
            session_id,
        ))
        .expect("embedding plan")
    }

    #[test]
    fn damaged_memories_are_repaired_or_skipped_one_by_one() {
        let mut wrong_dimensions = memory("wrong-dimensions", 63);
        wrong_dimensions["importanceScore"] = json!(1.5);
        wrong_dimensions["volatility"] = Value::Null;
        wrong_dimensions["category"] = json!("unheard_of");
        let mut broken_vector = memory("broken-vector", 64);
        broken_vector["embedding"][3] = Value::Null;
        let mut no_text = memory("no-text", 64);
        no_text["text"] = json!("  ");
        let plan = plan_memories(
            json!([
                memory("a", 64),
                memory("a", 64),
                wrong_dimensions,
                broken_vector,
                no_text,
                5
            ]),
            &id(20),
            &id(21),
        );
        assert_eq!(
            plan.owners.len(),
            1,
            "memories of a missing chat have no owner"
        );
        let memories = &plan.owners[0].memories;
        assert_eq!(
            memories
                .iter()
                .map(|memory| memory.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "wrong-dimensions", "broken-vector"]
        );
        assert_eq!(memories[1].importance_score, 1.0);
        assert_eq!(memories[1].volatility, 0.4);
        assert_eq!(memories[1].category, None);
        for memory in &memories[1..] {
            assert!(memory.embedding.is_empty());
            assert_eq!(
                memory.materialization,
                LegacyBackupMemoryMaterialization::InitialItemNeedsProjection
            );
        }
        for field in [
            "[1].id",
            "[2].embedding",
            "[2].volatility",
            "[3].embedding",
            "[4].text",
            "[5]",
        ] {
            let key = format!("memory_embeddings:[0].memory_embeddings{field}");
            assert!(
                plan.skipped.iter().any(|skip| skip.source_key == key),
                "{key}"
            );
        }
    }

    #[test]
    fn memories_outlive_their_deleted_source_message_and_replacement() {
        let mut turn = memory("turn", 64);
        turn["sourceRole"] = json!("user");
        turn["sourceMessageId"] = json!(id(77));
        turn["observedAt"] = json!(15);
        turn["observedTimePrecision"] = json!("turn");
        turn["supersededBy"] = json!("deleted");
        turn["supersededAt"] = json!(30);
        let mut user_time = memory("user-time", 64);
        user_time["sourceRole"] = json!("assistant");
        user_time["sourceMessageId"] = json!(id(78));
        user_time["observedAt"] = json!(16);
        user_time["observedTimePrecision"] = json!("user");
        user_time["supersedes"] = json!(["deleted", "turn"]);
        user_time["factSignature"] = json!("garden gate");
        let plan = plan_memories(json!([turn, user_time]), &id(20), &id(21));
        let memories = &plan.owners[0].memories;
        assert_eq!(memories.len(), 2);
        for memory in memories {
            assert_eq!(
                (&memory.source_role, &memory.source_message_id),
                (&None, &None)
            );
            assert_eq!((&memory.superseded_by, memory.superseded_at), (&None, None));
            assert_eq!(
                memory.materialization,
                LegacyBackupMemoryMaterialization::InitialItemAndProjection
            );
        }
        assert_eq!(
            (
                memories[0].observed_at,
                &memories[0].observed_time_precision
            ),
            (None, &None)
        );
        assert_eq!(memories[1].observed_at, Some(16));
        assert_eq!(memories[1].supersedes, ["turn"]);
        assert_eq!(
            plan.skipped
                .iter()
                .map(|skip| skip.source_key.as_str())
                .collect::<Vec<_>>(),
            [
                "memory_embeddings:[0].memory_embeddings[0].source_message_id",
                "memory_embeddings:[0].memory_embeddings[0].supersession",
                "memory_embeddings:[0].memory_embeddings[1].source_message_id",
                "memory_embeddings:[0].memory_embeddings[1].supersession",
            ]
        );
    }
}
