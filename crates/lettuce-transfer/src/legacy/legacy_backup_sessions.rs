use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;

use super::legacy_backup_authored::{default_mode, empty_json_array, nullable_bool};
use super::legacy_timestamp::legacy_updated_at;
use crate::{
    LegacyBackupConversionNotice, LegacyBackupConversionNoticeKind, LegacyBackupDocumentKind,
    LegacyBackupPricingPlan,
};

const TEXT_LIMIT: usize = lettuce_types::limits::MAX_TEXT_BYTES;
const JSON_LIMIT: usize = lettuce_types::limits::MAX_DOCUMENT_BYTES;

#[derive(Debug)]
pub struct LegacyBackupDirectSessionPlan {
    pub sessions: Vec<LegacyBackupDirectSession>,
    pub skipped: Vec<crate::LegacyImportSkip>,
    pub notices: Vec<LegacyBackupConversionNotice>,
    pub source: LegacyBackupPricingPlan,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LegacyBackupDirectSession {
    pub source_id: String,
    pub character_source_id: String,
    pub title: String,
    pub parent_session_source_id: Option<String>,
    pub branched_from_message_source_id: Option<String>,
    pub root_session_source_id: String,
    pub background_image_locator: Option<String>,
    pub deprecated_system_prompt: Option<String>,
    pub mode: String,
    pub selected_scene_source_id: Option<String>,
    pub author_note: Option<String>,
    pub persona_source_id: Option<String>,
    pub persona_disabled: bool,
    pub voice_autoplay: Option<bool>,
    pub prompt_source_id: Option<String>,
    pub lorebook_source_ids_override: Option<Vec<String>>,
    pub generation_settings: LegacyBackupSessionGenerationSettings,
    pub companion_state_json: Option<String>,
    pub memories_json: String,
    pub memory_embeddings_json: String,
    pub memory_summary: Option<String>,
    pub memory_summary_token_count: u64,
    pub memory_tool_events_json: String,
    pub memory_status: Option<String>,
    pub memory_error: Option<String>,
    pub memory_progress_step: Option<u64>,
    pub archived: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub messages: Vec<LegacyBackupDirectMessage>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LegacyBackupSessionGenerationSettings {
    pub model_settings: lettuce_models::ModelSettingsLayer,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LegacyBackupDirectMessage {
    pub source_id: String,
    pub ordinal: u64,
    pub role: String,
    pub content: String,
    pub created_at: i64,
    pub effective_at: Option<i64>,
    pub visible_in_chat: bool,
    pub scene_edited: bool,
    pub usage: LegacyBackupMessageUsage,
    pub model_source_id: Option<String>,
    pub selected_variant_source_id: Option<String>,
    pub pinned: bool,
    pub memory_refs_json: String,
    pub used_lorebook_entries_json: String,
    pub attachments_json: String,
    pub reasoning: Option<String>,
    pub parent_message_source_id: Option<String>,
    pub variants: Vec<LegacyBackupDirectMessageVariant>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LegacyBackupDirectMessageVariant {
    pub source_id: String,
    pub ordinal: u64,
    pub content: String,
    pub created_at: i64,
    pub usage: LegacyBackupMessageUsage,
    pub reasoning: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LegacyBackupMessageUsage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub first_token_ms: Option<u64>,
    pub tokens_per_second: Option<f64>,
    pub mtp_stats_json: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LegacyBackupSessionError {
    #[error("legacy backup direct session document is malformed")]
    Malformed { field: String },
    #[error("legacy backup direct session document exceeds its record limit: {reason}")]
    LimitExceeded { reason: &'static str },
    #[error("legacy backup direct session graph contains an orphaned link")]
    Orphan { field: String },
}

#[derive(Deserialize)]
struct SessionRow {
    id: String,
    character_id: String,
    title: String,
    parent_session_id: Option<String>,
    branched_from_message_id: Option<String>,
    root_session_id: Option<String>,
    background_image_path: Option<String>,
    system_prompt: Option<String>,
    #[serde(default = "default_mode")]
    mode: String,
    selected_scene_id: Option<String>,
    author_note: Option<String>,
    persona_id: Option<String>,
    #[serde(default, deserialize_with = "nullable_bool")]
    persona_disabled: bool,
    voice_autoplay: Option<bool>,
    prompt_template_id: Option<String>,
    lorebook_ids_override: Option<String>,
    temperature: Option<f64>,
    top_p: Option<f64>,
    max_output_tokens: Option<i64>,
    frequency_penalty: Option<f64>,
    presence_penalty: Option<f64>,
    top_k: Option<i64>,
    advanced_model_settings: Option<String>,
    companion_state: Option<String>,
    #[serde(default = "empty_json_array")]
    memories: String,
    memory_embeddings: String,
    memory_summary: Option<String>,
    #[serde(default)]
    memory_summary_token_count: i64,
    #[serde(default = "empty_json_array")]
    memory_tool_events: String,
    memory_status: Option<String>,
    memory_error: Option<String>,
    memory_progress_step: Option<i64>,
    #[serde(default, deserialize_with = "nullable_bool")]
    archived: bool,
    created_at: i64,
    updated_at: i64,
    #[serde(default)]
    messages: Vec<MessageRow>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct MessageRow {
    id: String,
    role: String,
    content: String,
    created_at: i64,
    effective_at: Option<i64>,
    #[serde(default, deserialize_with = "nullable_bool")]
    visible_in_chat: bool,
    #[serde(default, deserialize_with = "nullable_bool")]
    scene_edited: bool,
    prompt_tokens: Option<i64>,
    completion_tokens: Option<i64>,
    total_tokens: Option<i64>,
    first_token_ms: Option<i64>,
    tokens_per_second: Option<f64>,
    #[serde(
        default,
        deserialize_with = "crate::legacy::legacy_backup_json_values::json_text_or_absent"
    )]
    mtp_stats: Option<String>,
    model_id: Option<String>,
    selected_variant_id: Option<String>,
    #[serde(default, deserialize_with = "nullable_bool")]
    is_pinned: bool,
    #[serde(default = "empty_json_array")]
    memory_refs: String,
    #[serde(default = "empty_json_array")]
    used_lorebook_entries: String,
    #[serde(default = "empty_json_array")]
    attachments: String,
    reasoning: Option<String>,
    parent_message_id: Option<String>,
    #[serde(default)]
    variants: Vec<VariantRow>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct VariantRow {
    id: String,
    content: String,
    created_at: i64,
    prompt_tokens: Option<i64>,
    completion_tokens: Option<i64>,
    total_tokens: Option<i64>,
    first_token_ms: Option<i64>,
    tokens_per_second: Option<f64>,
    #[serde(
        default,
        deserialize_with = "crate::legacy::legacy_backup_json_values::json_text_or_absent"
    )]
    mtp_stats: Option<String>,
    reasoning: Option<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

pub fn plan_legacy_backup_direct_sessions(
    source: LegacyBackupPricingPlan,
) -> Result<LegacyBackupDirectSessionPlan, LegacyBackupSessionError> {
    let document = source
        .source
        .source
        .source
        .authored
        .configuration
        .source
        .documents
        .iter()
        .find(|document| document.kind == LegacyBackupDocumentKind::Sessions);
    let mut notices = source.notices.clone();
    let mut skipped = Vec::new();
    let sessions = match document {
        Some(document) => {
            let rows: Vec<SessionRow> =
                serde_json::from_slice(&document.bytes).map_err(|_| malformed("$"))?;
            map_sessions(rows, &source, &mut skipped, &mut notices)?
        }
        None => {
            notices.push(notice(LegacyBackupConversionNoticeKind::Absent, "$"));
            Vec::new()
        }
    };
    notices.sort();
    notices.dedup();
    skipped.sort();
    skipped.dedup();
    Ok(LegacyBackupDirectSessionPlan {
        sessions,
        skipped,
        notices,
        source,
    })
}

fn map_sessions(
    rows: Vec<SessionRow>,
    source: &LegacyBackupPricingPlan,
    skipped: &mut Vec<crate::LegacyImportSkip>,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) -> Result<Vec<LegacyBackupDirectSession>, LegacyBackupSessionError> {
    let authored = &source.source.source.source.authored;
    let character_ids = authored
        .characters
        .iter()
        .map(|value| value.id.to_string())
        .collect::<BTreeSet<_>>();
    let persona_ids = authored
        .personas
        .personas
        .iter()
        .map(|value| value.id.to_string())
        .collect::<BTreeSet<_>>();
    let prompt_ids = authored
        .configuration
        .prompts
        .prompts
        .iter()
        .map(|value| value.source_id.clone())
        .collect::<BTreeSet<_>>();
    let lorebook_ids = authored
        .lorebooks
        .lorebooks
        .iter()
        .map(|value| value.id.to_string())
        .collect::<BTreeSet<_>>();
    let model_ids = authored
        .configuration
        .provider_models
        .model_profiles
        .iter()
        .map(|value| value.id.to_string())
        .collect::<BTreeSet<_>>();
    let mut session_ids = BTreeSet::new();
    let mut message_ids = BTreeSet::new();
    let mut variant_ids = BTreeSet::new();
    let mut sessions = Vec::with_capacity(rows.len());
    for (session_index, mut row) in rows.into_iter().enumerate() {
        let path = format!("[{session_index}]");
        report_extra(&path, &row.extra, notices);
        validate_identifier(&row.id, &format!("{path}.id"))?;
        if !session_ids.insert(row.id.clone()) {
            return Err(malformed(format!("{path}.id")));
        }
        if !contains_case_insensitive(&character_ids, &row.character_id) {
            return Err(orphan(format!("{path}.character_id")));
        }
        if row
            .persona_id
            .as_ref()
            .is_some_and(|id| !contains_case_insensitive(&persona_ids, id))
        {
            return Err(orphan(format!("{path}.persona_id")));
        }
        let session_key = row.id.clone();
        let prompt_source_id = row.prompt_template_id.clone();
        if prompt_source_id
            .as_deref()
            .is_some_and(|id| !prompt_ids.contains(id))
        {
            skipped.push(crate::LegacyImportSkip {
                kind: crate::LegacyImportSkipKind::PromptReference,
                source_key: format!("sessions.prompt_template_id:{session_key}"),
                reason: crate::LegacyImportSkipReason::MissingPrompt,
            });
        }
        let mut lorebook_override = optional_string_array(
            row.lorebook_ids_override.as_deref(),
            &format!("{path}.lorebook_ids_override"),
        )?;
        if let Some(ids) = lorebook_override.as_mut() {
            ids.retain(|lorebook_id| {
                let present = contains_case_insensitive(&lorebook_ids, lorebook_id);
                if !present {
                    skipped.push(crate::LegacyImportSkip {
                        kind: crate::LegacyImportSkipKind::LorebookReference,
                        source_key: format!(
                            "sessions.lorebook_ids_override:{session_key}:{lorebook_id}"
                        ),
                        reason: crate::LegacyImportSkipReason::MissingLorebook,
                    });
                }
                present
            });
        }
        if crate::shorten_label(&mut row.title) {
            skipped.push(crate::legacy_value_skip(
                "sessions.title",
                &row.id,
                crate::LegacyImportSkipReason::MalformedLegacyValue,
            ));
        }
        for field in repair_session_settings(&mut row) {
            skipped.push(crate::legacy_value_skip(
                &format!("sessions.{field}"),
                &row.id,
                crate::LegacyImportSkipReason::MalformedLegacyValue,
            ));
            notices.push(notice(
                LegacyBackupConversionNoticeKind::Lossy,
                &format!("{path}.{field}"),
            ));
        }
        validate_session_settings(&row, &path)?;
        let model_settings = session_model_settings(&row, &path, notices);
        let created_at = timestamp(row.created_at, &format!("{path}.created_at"))?;
        let updated_at = legacy_updated_at(
            created_at,
            row.updated_at,
            LegacyBackupDocumentKind::Sessions,
            notices,
        );
        if row.memory_summary_token_count < 0 {
            row.memory_summary_token_count = 0;
            notices.push(notice(
                LegacyBackupConversionNoticeKind::Lossy,
                &format!("{path}.memory_summary_token_count"),
            ));
        }
        if row.memory_progress_step.take_if(|step| *step < 0).is_some() {
            notices.push(notice(
                LegacyBackupConversionNoticeKind::Lossy,
                &format!("{path}.memory_progress_step"),
            ));
        }
        for (field, raw, expected) in [
            (
                "advanced_model_settings",
                row.advanced_model_settings.as_deref(),
                JsonShape::Object,
            ),
            (
                "companion_state",
                row.companion_state.as_deref(),
                JsonShape::Object,
            ),
            ("memories", Some(row.memories.as_str()), JsonShape::Array),
            (
                "memory_embeddings",
                Some(row.memory_embeddings.as_str()),
                JsonShape::Array,
            ),
            (
                "memory_tool_events",
                Some(row.memory_tool_events.as_str()),
                JsonShape::Array,
            ),
        ] {
            if let Some(raw) = raw {
                validate_json(raw, expected, &format!("{path}.{field}"))?;
            }
        }
        let messages = map_messages(
            row.messages,
            &path,
            &model_ids,
            &mut message_ids,
            &mut variant_ids,
            skipped,
            notices,
        )?;
        let root_session_source_id = row
            .root_session_id
            .clone()
            .unwrap_or_else(|| row.id.clone());
        sessions.push(LegacyBackupDirectSession {
            source_id: row.id,
            character_source_id: row.character_id,
            title: row.title,
            parent_session_source_id: row.parent_session_id,
            branched_from_message_source_id: row.branched_from_message_id,
            root_session_source_id,
            background_image_locator: row.background_image_path,
            deprecated_system_prompt: row.system_prompt,
            mode: row.mode,
            selected_scene_source_id: row.selected_scene_id,
            author_note: row.author_note,
            persona_source_id: row.persona_id,
            persona_disabled: row.persona_disabled,
            voice_autoplay: row.voice_autoplay,
            prompt_source_id,
            lorebook_source_ids_override: lorebook_override,
            generation_settings: LegacyBackupSessionGenerationSettings { model_settings },
            companion_state_json: row.companion_state,
            memories_json: row.memories,
            memory_embeddings_json: row.memory_embeddings,
            memory_summary: row.memory_summary,
            memory_summary_token_count: count(
                row.memory_summary_token_count,
                &format!("{path}.memory_summary_token_count"),
            )?,
            memory_tool_events_json: row.memory_tool_events,
            memory_status: row.memory_status,
            memory_error: row.memory_error,
            memory_progress_step: optional_count(
                row.memory_progress_step,
                &format!("{path}.memory_progress_step"),
            )?,
            archived: row.archived,
            created_at,
            updated_at,
            messages,
        });
    }
    repair_session_graph(&mut sessions, skipped);
    reconcile_authored_session_links(&mut sessions, authored, skipped)?;
    if !sessions.is_empty() {
        notices.push(notice(
            LegacyBackupConversionNoticeKind::Lossy,
            "[].currentGenerationAttempts",
        ));
        notices.push(notice(
            LegacyBackupConversionNoticeKind::Lossy,
            "[].currentProtectedSnapshots",
        ));
        if sessions
            .iter()
            .any(|session| session.parent_session_source_id.is_some())
        {
            notices.push(notice(
                LegacyBackupConversionNoticeKind::Lossy,
                "[].currentSelectedBranch",
            ));
        }
    }
    Ok(sessions)
}

fn map_messages(
    rows: Vec<MessageRow>,
    session_path: &str,
    model_ids: &BTreeSet<String>,
    all_message_ids: &mut BTreeSet<String>,
    all_variant_ids: &mut BTreeSet<String>,
    skipped: &mut Vec<crate::LegacyImportSkip>,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) -> Result<Vec<LegacyBackupDirectMessage>, LegacyBackupSessionError> {
    let local_ids = rows
        .iter()
        .map(|row| row.id.clone())
        .collect::<BTreeSet<_>>();
    let mut messages = Vec::with_capacity(rows.len());
    let mut tied_timestamps = BTreeSet::new();
    for (index, mut row) in rows.into_iter().enumerate() {
        let path = format!("{session_path}.messages[{index}]");
        report_extra(&path, &row.extra, notices);
        validate_identifier(&row.id, &format!("{path}.id"))?;
        if !all_message_ids.insert(row.id.clone()) {
            return Err(malformed(format!("{path}.id")));
        }
        if !matches!(row.role.as_str(), "user" | "assistant" | "system" | "scene") {
            return Err(malformed(format!("{path}.role")));
        }
        let mut parent_message_source_id = row.parent_message_id;
        if parent_message_source_id
            .take_if(|id| !local_ids.contains(id))
            .is_some()
        {
            skipped.push(crate::legacy_value_skip(
                "messages.parent_message_id",
                &row.id,
                crate::LegacyImportSkipReason::MissingMessage,
            ));
            notices.push(notice(
                LegacyBackupConversionNoticeKind::Lossy,
                &format!("{path}.parent_message_id"),
            ));
        }
        let mut model_source_id = row.model_id.map(|id| {
            crate::legacy::legacy_backup_configuration::canonical_model_id(
                &id,
                notices,
                &format!("{path}.model_id"),
            )
            .to_string()
        });
        if model_source_id
            .take_if(|id| !model_ids.contains(id))
            .is_some()
        {
            skipped.push(crate::LegacyImportSkip {
                kind: crate::LegacyImportSkipKind::ModelReference,
                source_key: format!("messages.model_id:{}", row.id),
                reason: crate::LegacyImportSkipReason::MissingModelProfile,
            });
        }
        if repair_message_content(&mut row.content) {
            notices.push(notice(
                LegacyBackupConversionNoticeKind::Lossy,
                &format!("{path}.content"),
            ));
        }
        validate_text(&row.content, &format!("{path}.content"))?;
        for (field, raw) in [
            ("memory_refs", row.memory_refs.as_str()),
            ("used_lorebook_entries", row.used_lorebook_entries.as_str()),
            ("attachments", row.attachments.as_str()),
        ] {
            validate_json(raw, JsonShape::Array, &format!("{path}.{field}"))?;
        }
        if let Some(raw) = &row.mtp_stats {
            validate_mtp_stats(raw, &format!("{path}.mtp_stats"))?;
        }
        let created_at = timestamp(row.created_at, &format!("{path}.created_at"))?;
        if !tied_timestamps.insert(created_at) {
            notices.push(notice(
                LegacyBackupConversionNoticeKind::Lossy,
                &format!("{session_path}.messages[].created_at_order"),
            ));
        }
        let variants = map_variants(row.variants, &path, all_variant_ids, notices)?;
        let mut selected_variant_source_id = row.selected_variant_id;
        if selected_variant_source_id
            .as_ref()
            .is_some_and(|id| !variants.iter().any(|variant| variant.source_id == *id))
        {
            selected_variant_source_id = variants
                .iter()
                .rev()
                .find(|variant| variant.content == row.content)
                .map(|variant| variant.source_id.clone());
            skipped.push(crate::LegacyImportSkip {
                kind: crate::LegacyImportSkipKind::MessageVariantReference,
                source_key: format!("messages.selected_variant_id:{}", row.id),
                reason: crate::LegacyImportSkipReason::MissingMessageVariant,
            });
        }
        messages.push(LegacyBackupDirectMessage {
            source_id: row.id,
            ordinal: u64::try_from(index).map_err(|_| LegacyBackupSessionError::LimitExceeded {
                reason: "message ordinal exceeds the u64 range",
            })?,
            role: row.role,
            content: row.content,
            created_at,
            effective_at: row.effective_at,
            visible_in_chat: row.visible_in_chat,
            scene_edited: row.scene_edited,
            usage: usage(
                row.prompt_tokens,
                row.completion_tokens,
                row.total_tokens,
                row.first_token_ms,
                row.tokens_per_second,
                row.mtp_stats,
                &path,
            )?,
            model_source_id,
            selected_variant_source_id,
            pinned: row.is_pinned,
            memory_refs_json: row.memory_refs,
            used_lorebook_entries_json: row.used_lorebook_entries,
            attachments_json: row.attachments,
            reasoning: row.reasoning,
            parent_message_source_id,
            variants,
        });
    }
    let looping = looping_message_parents(messages.iter().map(|message| {
        (
            message.source_id.as_str(),
            message.parent_message_source_id.as_deref(),
        )
    }));
    for index in looping {
        messages[index].parent_message_source_id = None;
        skipped.push(crate::legacy_value_skip(
            "messages.parent_message_id",
            &messages[index].source_id,
            crate::LegacyImportSkipReason::MalformedLegacyValue,
        ));
        notices.push(notice(
            LegacyBackupConversionNoticeKind::Lossy,
            &format!("{session_path}.messages[{index}].parent_message_id"),
        ));
    }
    Ok(messages)
}

fn map_variants(
    rows: Vec<VariantRow>,
    message_path: &str,
    all_variant_ids: &mut BTreeSet<String>,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) -> Result<Vec<LegacyBackupDirectMessageVariant>, LegacyBackupSessionError> {
    if rows.len() > 1 {
        notices.push(notice(
            LegacyBackupConversionNoticeKind::Lossy,
            &format!("{message_path}.variants[].source_order"),
        ));
    }
    rows.into_iter()
        .enumerate()
        .map(|(index, mut row)| {
            let path = format!("{message_path}.variants[{index}]");
            report_extra(&path, &row.extra, notices);
            validate_identifier(&row.id, &format!("{path}.id"))?;
            if repair_message_content(&mut row.content) {
                notices.push(notice(
                    LegacyBackupConversionNoticeKind::Lossy,
                    &format!("{path}.content"),
                ));
            }
            validate_text(&row.content, &format!("{path}.content"))?;
            if !all_variant_ids.insert(row.id.clone()) {
                return Err(malformed(format!("{path}.id")));
            }
            if let Some(raw) = &row.mtp_stats {
                validate_mtp_stats(raw, &format!("{path}.mtp_stats"))?;
            }
            Ok(LegacyBackupDirectMessageVariant {
                source_id: row.id,
                ordinal: u64::try_from(index).map_err(|_| {
                    LegacyBackupSessionError::LimitExceeded {
                        reason: "variant ordinal exceeds the u64 range",
                    }
                })?,
                content: row.content,
                created_at: timestamp(row.created_at, &format!("{path}.created_at"))?,
                usage: usage(
                    row.prompt_tokens,
                    row.completion_tokens,
                    row.total_tokens,
                    row.first_token_ms,
                    row.tokens_per_second,
                    row.mtp_stats,
                    &path,
                )?,
                reasoning: row.reasoning,
            })
        })
        .collect()
}

fn usage(
    prompt_tokens: Option<i64>,
    completion_tokens: Option<i64>,
    total_tokens: Option<i64>,
    first_token_ms: Option<i64>,
    tokens_per_second: Option<f64>,
    mtp_stats_json: Option<String>,
    path: &str,
) -> Result<LegacyBackupMessageUsage, LegacyBackupSessionError> {
    if tokens_per_second.is_some_and(|value| !value.is_finite() || value < 0.0) {
        return Err(malformed(format!("{path}.tokens_per_second")));
    }
    Ok(LegacyBackupMessageUsage {
        prompt_tokens: optional_count(prompt_tokens, &format!("{path}.prompt_tokens"))?,
        completion_tokens: optional_count(completion_tokens, &format!("{path}.completion_tokens"))?,
        total_tokens: optional_count(total_tokens, &format!("{path}.total_tokens"))?,
        first_token_ms: optional_count(first_token_ms, &format!("{path}.first_token_ms"))?,
        tokens_per_second,
        mtp_stats_json,
    })
}

fn repair_session_graph(
    sessions: &mut [LegacyBackupDirectSession],
    skipped: &mut Vec<crate::LegacyImportSkip>,
) {
    let mut links = sessions
        .iter()
        .map(|session| LegacySessionLinks {
            source_id: session.source_id.clone(),
            parent_session_source_id: session.parent_session_source_id.clone(),
            root_session_source_id: session.root_session_source_id.clone(),
            branched_from_message_source_id: session.branched_from_message_source_id.clone(),
            message_source_ids: session
                .messages
                .iter()
                .map(|message| message.source_id.clone())
                .collect(),
        })
        .collect::<Vec<_>>();
    repair_legacy_session_links(&mut links, "sessions", skipped);
    for (session, links) in sessions.iter_mut().zip(links) {
        session.parent_session_source_id = links.parent_session_source_id;
        session.root_session_source_id = links.root_session_source_id;
        session.branched_from_message_source_id = links.branched_from_message_source_id;
    }
}

pub(crate) struct LegacySessionLinks {
    pub(crate) source_id: String,
    pub(crate) parent_session_source_id: Option<String>,
    pub(crate) root_session_source_id: String,
    pub(crate) branched_from_message_source_id: Option<String>,
    pub(crate) message_source_ids: BTreeSet<String>,
}

/// Clears branch links that no longer resolve and records each one as a
/// skip: a parent or root that was deleted, a parent chain that loops, and a
/// branch message missing from the session.
/// The root becomes the topmost surviving ancestor.
pub(crate) fn repair_legacy_session_links(
    links: &mut [LegacySessionLinks],
    table: &str,
    skipped: &mut Vec<crate::LegacyImportSkip>,
) {
    let index = links
        .iter()
        .enumerate()
        .map(|(position, link)| (link.source_id.clone(), position))
        .collect::<BTreeMap<_, _>>();
    let mut record = |field: &str, id: &str, reason: crate::LegacyImportSkipReason| {
        skipped.push(crate::LegacyImportSkip {
            kind: crate::LegacyImportSkipKind::SessionLink,
            source_key: format!("{table}.{field}:{id}"),
            reason,
        });
    };
    for link in links.iter_mut() {
        let Some(parent_id) = &link.parent_session_source_id else {
            continue;
        };
        let reason = if !index.contains_key(parent_id) {
            crate::LegacyImportSkipReason::MissingSession
        } else if *parent_id == link.source_id {
            crate::LegacyImportSkipReason::MalformedLegacyValue
        } else {
            continue;
        };
        link.parent_session_source_id = None;
        record("parent_session_id", &link.source_id, reason);
    }
    for position in 0..links.len() {
        let mut visited = BTreeSet::from([position]);
        let mut child = position;
        while let Some(parent) = links[child]
            .parent_session_source_id
            .as_ref()
            .and_then(|id| index.get(id).copied())
        {
            if !visited.insert(parent) {
                links[child].parent_session_source_id = None;
                record(
                    "parent_session_id",
                    &links[child].source_id,
                    crate::LegacyImportSkipReason::MalformedLegacyValue,
                );
                break;
            }
            child = parent;
        }
    }
    for position in 0..links.len() {
        let mut top = position;
        while let Some(parent) = links[top]
            .parent_session_source_id
            .as_ref()
            .and_then(|id| index.get(id).copied())
        {
            top = parent;
        }
        let root_id = links[top].source_id.clone();
        if links[position].root_session_source_id != root_id {
            let reason = match index.get(&links[position].root_session_source_id) {
                None => crate::LegacyImportSkipReason::MissingSession,
                Some(_) => crate::LegacyImportSkipReason::MalformedLegacyValue,
            };
            record("root_session_id", &links[position].source_id, reason);
            links[position].root_session_source_id = root_id;
        }
        if links[position]
            .branched_from_message_source_id
            .as_ref()
            .is_some_and(|id| !links[position].message_source_ids.contains(id))
        {
            links[position].branched_from_message_source_id = None;
            record(
                "branched_from_message_id",
                &links[position].source_id,
                crate::LegacyImportSkipReason::MissingMessage,
            );
        }
    }
}

fn reconcile_authored_session_links(
    sessions: &mut [LegacyBackupDirectSession],
    authored: &crate::LegacyBackupAuthoredPlan,
    skipped: &mut Vec<crate::LegacyImportSkip>,
) -> Result<(), LegacyBackupSessionError> {
    for session in sessions {
        let character = authored
            .characters
            .iter()
            .find(|candidate| {
                candidate
                    .id
                    .to_string()
                    .eq_ignore_ascii_case(&session.character_source_id)
            })
            .ok_or_else(|| orphan("[].character_id"))?;
        if session.selected_scene_source_id.as_ref().is_some_and(|id| {
            !character
                .scenes
                .iter()
                .any(|scene| scene.id.to_string().eq_ignore_ascii_case(id))
        }) {
            session.selected_scene_source_id = None;
            skipped.push(crate::LegacyImportSkip {
                kind: crate::LegacyImportSkipKind::SceneReference,
                source_key: format!("sessions.selected_scene_id:{}", session.source_id),
                reason: crate::LegacyImportSkipReason::MissingScene,
            });
        }
    }
    Ok(())
}

/// Legacy used a session's `advanced_model_settings` when it parsed and
/// otherwise its flat sampling columns (`build_session_advanced_model_settings`).
/// Fields legacy never read from a session are left out with Lossy notices
/// (`legacy_settings_layer`).
fn session_model_settings(
    row: &SessionRow,
    path: &str,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) -> lettuce_models::ModelSettingsLayer {
    let advanced = row
        .advanced_model_settings
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|value| match value {
            Value::Object(object) => Some(object),
            _ => None,
        });
    if let Some(object) = advanced {
        let (layer, lossy, unknown) =
            crate::legacy::legacy_backup_model_settings::legacy_settings_layer(&object, false);
        for (kind, field) in lossy
            .iter()
            .map(|field| (LegacyBackupConversionNoticeKind::Lossy, field))
            .chain(
                unknown
                    .iter()
                    .map(|field| (LegacyBackupConversionNoticeKind::Unsupported, field)),
            )
        {
            notices.push(notice(
                kind,
                &format!("{path}.advanced_model_settings.{field}"),
            ));
        }
        return layer;
    }
    lettuce_models::ModelSettingsLayer {
        chat_parameters: lettuce_models::ChatParameterProfile {
            temperature: row.temperature,
            top_p: row.top_p,
            max_output_tokens: row
                .max_output_tokens
                .and_then(|value| u32::try_from(value).ok()),
            frequency_penalty: row.frequency_penalty,
            presence_penalty: row.presence_penalty,
            top_k: row.top_k.and_then(|value| u32::try_from(value).ok()),
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Clears generation settings outside their range, which leaves them to the
/// model, and names them.
fn repair_session_settings(row: &mut SessionRow) -> Vec<&'static str> {
    let mut repaired = Vec::new();
    for (field, value, range) in [
        ("temperature", &mut row.temperature, 0.0..=2.0),
        ("top_p", &mut row.top_p, 0.0..=1.0),
        ("frequency_penalty", &mut row.frequency_penalty, -2.0..=2.0),
        ("presence_penalty", &mut row.presence_penalty, -2.0..=2.0),
    ] {
        if value.take_if(|value| !range.contains(&*value)).is_some() {
            repaired.push(field);
        }
    }
    if row.max_output_tokens.take_if(|value| *value <= 0).is_some() {
        repaired.push("max_output_tokens");
    }
    if row
        .top_k
        .take_if(|value| !(1..=500).contains(&*value))
        .is_some()
    {
        repaired.push("top_k");
    }
    repaired
}

fn validate_session_settings(row: &SessionRow, path: &str) -> Result<(), LegacyBackupSessionError> {
    validate_identifier(&row.character_id, &format!("{path}.character_id"))?;
    validate_text(&row.title, &format!("{path}.title"))?;
    if row.mode.trim().is_empty() || row.mode.chars().any(char::is_control) {
        return Err(malformed(format!("{path}.mode")));
    }
    Ok(())
}

/// Finds the messages whose parent link has to be cleared so that no parent
/// chain loops. Each entry pairs a message id with its parent id.
pub(crate) fn looping_message_parents<'a>(
    links: impl Iterator<Item = (&'a str, Option<&'a str>)>,
) -> Vec<usize> {
    let links = links.collect::<Vec<_>>();
    let index = links
        .iter()
        .enumerate()
        .map(|(position, (id, _))| (*id, position))
        .collect::<BTreeMap<_, _>>();
    let mut settled = vec![false; links.len()];
    let mut looping = Vec::new();
    for start in 0..links.len() {
        let mut chain = BTreeSet::new();
        let mut cursor = Some(start);
        while let Some(position) = cursor.filter(|position| !settled[*position]) {
            if !chain.insert(position) {
                looping.push(position);
                break;
            }
            cursor = links[position].1.and_then(|id| index.get(id).copied());
        }
        for position in chain {
            settled[position] = true;
        }
    }
    looping
}

#[derive(Clone, Copy)]
enum JsonShape {
    Array,
    Object,
}

fn validate_json(raw: &str, shape: JsonShape, field: &str) -> Result<(), LegacyBackupSessionError> {
    if raw.len() > JSON_LIMIT {
        return Err(LegacyBackupSessionError::LimitExceeded {
            reason: "json document exceeds the size limit",
        });
    }
    let value: Value = serde_json::from_str(raw).map_err(|_| malformed(field))?;
    if !matches!(
        (shape, value),
        (JsonShape::Array, Value::Array(_)) | (JsonShape::Object, Value::Object(_))
    ) {
        return Err(malformed(field));
    }
    Ok(())
}

fn validate_mtp_stats(raw: &str, field: &str) -> Result<(), LegacyBackupSessionError> {
    validate_json(raw, JsonShape::Object, field)?;
    let value: Value = serde_json::from_str(raw).map_err(|_| malformed(field))?;
    let object = value.as_object().ok_or_else(|| malformed(field))?;
    for key in [
        "draftTokens",
        "finalDraftTokens",
        "adaptationCount",
        "rounds",
        "drafted",
        "accepted",
    ] {
        if object
            .get(key)
            .is_some_and(|value| !value.is_null() && value.as_u64().is_none())
        {
            return Err(malformed(format!("{field}.{key}")));
        }
    }
    for key in ["tokensPerRound", "draftAcceptance"] {
        if object.get(key).is_some_and(|value| {
            !value.is_null() && !value.as_f64().is_some_and(|value| value >= 0.0)
        }) {
            return Err(malformed(format!("{field}.{key}")));
        }
    }
    Ok(())
}

fn optional_string_array(
    raw: Option<&str>,
    field: &str,
) -> Result<Option<Vec<String>>, LegacyBackupSessionError> {
    raw.map(|raw| {
        if raw.len() > JSON_LIMIT {
            return Err(LegacyBackupSessionError::LimitExceeded {
                reason: "string array json exceeds the size limit",
            });
        }
        let mut values: Vec<String> = serde_json::from_str(raw).map_err(|_| malformed(field))?;
        let mut seen = BTreeSet::new();
        values.retain(|value| !value.trim().is_empty() && seen.insert(value.to_ascii_lowercase()));
        Ok(values)
    })
    .transpose()
}

fn contains_case_insensitive(values: &BTreeSet<String>, expected: &str) -> bool {
    values
        .iter()
        .any(|value| value.eq_ignore_ascii_case(expected))
}

fn validate_identifier(value: &str, field: &str) -> Result<(), LegacyBackupSessionError> {
    if value.trim().is_empty()
        || value.trim() != value
        || value.chars().count() > 1_024
        || value.chars().any(char::is_control)
    {
        Err(malformed(field))
    } else {
        Ok(())
    }
}

pub(super) fn repair_message_content(content: &mut String) -> bool {
    if !content.contains('\0') {
        return false;
    }
    *content = content.replace('\0', "\u{fffd}");
    true
}

fn validate_text(value: &str, field: &str) -> Result<(), LegacyBackupSessionError> {
    if value.chars().count() > TEXT_LIMIT || value.contains('\0') {
        Err(malformed(field))
    } else {
        Ok(())
    }
}

// Legacy timestamps are epoch millis and may be negative (pre-1970), which the
// signed `TimestampMillis` preserves. The `_field` stays for call-site symmetry
// with the other validators even though any `i64` is a valid instant.
fn timestamp(value: i64, _field: &str) -> Result<i64, LegacyBackupSessionError> {
    Ok(value)
}

fn count(value: i64, field: &str) -> Result<u64, LegacyBackupSessionError> {
    u64::try_from(value).map_err(|_| malformed(field))
}

fn optional_count(
    value: Option<i64>,
    field: &str,
) -> Result<Option<u64>, LegacyBackupSessionError> {
    value.map(|value| count(value, field)).transpose()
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

fn notice(kind: LegacyBackupConversionNoticeKind, field: &str) -> LegacyBackupConversionNotice {
    LegacyBackupConversionNotice {
        kind,
        document: LegacyBackupDocumentKind::Sessions,
        field: field.to_owned(),
    }
}

fn malformed(field: impl Into<String>) -> LegacyBackupSessionError {
    LegacyBackupSessionError::Malformed {
        field: field.into(),
    }
}

fn orphan(field: impl Into<String>) -> LegacyBackupSessionError {
    LegacyBackupSessionError::Orphan {
        field: field.into(),
    }
}

#[cfg(test)]
mod tests {
    use lettuce_types::ContentHash;
    use serde_json::{Value, json};
    use zeroize::Zeroizing;

    use super::*;
    use crate::{
        LegacyBackupDocument, LegacyBackupInventory, plan_legacy_backup_asr,
        plan_legacy_backup_authored, plan_legacy_backup_authored_media,
        plan_legacy_backup_configuration, plan_legacy_backup_pricing, plan_legacy_backup_usage,
    };

    fn id(value: u128) -> String {
        uuid::Uuid::from_u128(value).to_string()
    }

    fn document(kind: LegacyBackupDocumentKind, value: Value) -> LegacyBackupDocument {
        LegacyBackupDocument {
            kind,
            bytes: Zeroizing::new(serde_json::to_vec(&value).expect("fixture document")),
        }
    }

    fn source(session_rows: Value, character_id: &str) -> LegacyBackupPricingPlan {
        source_with_characters(session_rows, &[character_id])
    }

    fn source_with_characters(
        session_rows: Value,
        character_ids: &[&str],
    ) -> LegacyBackupPricingPlan {
        let characters = character_ids
            .iter()
            .map(|character_id| {
                json!({
                    "id": character_id,
                    "name": "Mira",
                    "created_at": 1,
                    "updated_at": 1
                })
            })
            .collect::<Vec<_>>();
        let inventory = LegacyBackupInventory {
            warnings: Vec::new(),
            version: 1,
            created_at: 1,
            app_version: "legacy".into(),
            source_hash: ContentHash::parse("77".repeat(32)).expect("source hash"),
            documents: vec![
                document(LegacyBackupDocumentKind::Characters, json!(characters)),
                document(LegacyBackupDocumentKind::Sessions, session_rows),
            ],
            media: Vec::new(),
        };
        let configuration =
            plan_legacy_backup_configuration(inventory).expect("configuration plan");
        let authored = plan_legacy_backup_authored(configuration).expect("authored plan");
        let media = plan_legacy_backup_authored_media(authored).expect("media plan");
        let asr = plan_legacy_backup_asr(media).expect("ASR plan");
        let usage = plan_legacy_backup_usage(asr).expect("usage plan");
        plan_legacy_backup_pricing(usage).expect("pricing plan")
    }

    fn message(message_id: &str, parent_id: Option<&str>, variant_id: Option<&str>) -> Value {
        json!({
            "id": message_id,
            "role": "assistant",
            "content": "Hello",
            "created_at": 10,
            "effective_at": 11,
            "visible_in_chat": true,
            "scene_edited": false,
            "prompt_tokens": 4,
            "completion_tokens": 2,
            "total_tokens": 6,
            "first_token_ms": 20,
            "tokens_per_second": 12.5,
            "mtp_stats": "{\"draftTokens\":2}",
            "model_id": null,
            "selected_variant_id": variant_id,
            "is_pinned": true,
            "memory_refs": "[\"memory-1\"]",
            "used_lorebook_entries": "[]",
            "attachments": "[{\"id\":\"image-1\",\"storagePath\":\"photo.png\"}]",
            "reasoning": "Private reasoning",
            "parent_message_id": parent_id,
            "variants": variant_id.map(|variant_id| vec![json!({
                "id": variant_id,
                "content": "Alternative",
                "created_at": 12,
                "prompt_tokens": 4,
                "completion_tokens": 3,
                "total_tokens": 7,
                "first_token_ms": 22,
                "tokens_per_second": 10.0,
                "mtp_stats": null,
                "reasoning": "Alternative reasoning"
            })]).unwrap_or_default()
        })
    }

    fn session(
        session_id: &str,
        character_id: &str,
        parent_id: Option<&str>,
        root_id: &str,
        branched_message_id: Option<&str>,
        messages: Vec<Value>,
    ) -> Value {
        json!({
            "id": session_id,
            "character_id": character_id,
            "title": "Conversation",
            "parent_session_id": parent_id,
            "branched_from_message_id": branched_message_id,
            "root_session_id": root_id,
            "background_image_path": null,
            "system_prompt": "Legacy prompt",
            "mode": "roleplay",
            "selected_scene_id": null,
            "author_note": "Keep the tone calm",
            "persona_id": null,
            "persona_disabled": false,
            "voice_autoplay": true,
            "prompt_template_id": null,
            "lorebook_ids_override": "[]",
            "temperature": 0.8,
            "top_p": 0.9,
            "max_output_tokens": 512,
            "frequency_penalty": 0.0,
            "presence_penalty": 0.0,
            "top_k": 40,
            "advanced_model_settings": "{\"version\":1}",
            "companion_state": "{\"version\":1}",
            "memories": "[]",
            "memory_embeddings": "[]",
            "memory_summary": "Summary",
            "memory_summary_token_count": 3,
            "memory_tool_events": "[]",
            "memory_status": "complete",
            "memory_error": null,
            "memory_progress_step": 2,
            "archived": false,
            "created_at": 1,
            "updated_at": 20,
            "messages": messages
        })
    }

    #[test]
    fn recovery_preserves_chat_and_other_variants_across_many_damaged_fields() {
        let character = id(1);
        let root = id(2);
        let mut messages = (10..521)
            .map(|index| {
                let mut row = message(&id(index), None, None);
                row["attachments"] = json!("broken");
                row
            })
            .collect::<Vec<_>>();
        messages[0]["memory_refs"] = Value::Null;
        messages[1]["used_lorebook_entries"] = json!(["entry"]);
        let mut reply = message(&id(600), None, Some(&id(601)));
        reply["variants"][0]["content"] = json!("Hello");
        let mut other = reply["variants"][0].clone();
        other["content"] = json!("Other");
        other["id"] = json!(id(602));
        let variants = reply["variants"].as_array_mut().expect("variants");
        variants.push(other.clone());
        variants.push(other);
        reply["selected_variant_id"] = json!("deleted");
        messages.push(reply);
        let inventory = LegacyBackupInventory {
            warnings: vec![],
            version: 1,
            created_at: 1,
            app_version: "legacy".into(),
            source_hash: ContentHash::parse("77".repeat(32)).expect("hash"),
            documents: vec![
                document(
                    LegacyBackupDocumentKind::Characters,
                    json!([{
                        "id": character, "name": "Mira", "created_at": 1, "updated_at": 1
                    }]),
                ),
                document(
                    LegacyBackupDocumentKind::Sessions,
                    json!([session(&root, &character, None, &root, None, messages)]),
                ),
            ],
            media: vec![],
        };
        let plan = crate::plan_legacy_backup_recovering(|| {
            Ok::<_, crate::LegacyBackupCompatibilityError>(inventory.clone())
        })
        .expect("recovered");
        plan.verify_seal().expect("sealed");
        let messages = &plan.direct_sessions().sessions[0].messages;
        assert_eq!(messages.len(), 512);
        assert_eq!(messages[0].memory_refs_json, "[]");
        assert_eq!(messages[1].used_lorebook_entries_json, r#"["entry"]"#);
        assert_eq!(messages[510].attachments_json, "[]");
        assert_eq!(messages[511].variants.len(), 2);
        assert_eq!(messages[511].selected_variant_source_id, Some(id(601)));
    }

    #[test]
    fn direct_session_timestamps_keep_pre_1970_instants() {
        let character = id(11);
        let root = id(12);
        let message_id = id(13);
        // Legacy stored send dates as signed epoch millis; a chat edited to a
        // date before 1970 kept a negative value, which `TimestampMillis` holds.
        let pre_epoch = json!({
            "id": message_id,
            "role": "user",
            "content": "Sent in 1969",
            "created_at": -35_000_000_000i64,
            "effective_at": null,
            "visible_in_chat": true,
            "scene_edited": false,
            "prompt_tokens": null,
            "completion_tokens": null,
            "total_tokens": null,
            "first_token_ms": null,
            "tokens_per_second": null,
            "mtp_stats": null,
            "model_id": null,
            "selected_variant_id": null,
            "is_pinned": false,
            "memory_refs": "[]",
            "used_lorebook_entries": "[]",
            "attachments": "[]",
            "reasoning": null,
            "parent_message_id": null,
            "variants": []
        });
        let mut row = session(&root, &character, None, &root, None, vec![pre_epoch]);
        row["created_at"] = json!(-40_000_000_000i64);
        row["updated_at"] = json!(-30_000_000_000i64);
        let plan = plan_legacy_backup_direct_sessions(source(json!([row]), &character))
            .expect("pre-1970 timestamps import instead of being rejected as malformed");
        assert_eq!(plan.sessions[0].created_at, -40_000_000_000);
        assert_eq!(plan.sessions[0].updated_at, -30_000_000_000);
        assert_eq!(plan.sessions[0].messages[0].created_at, -35_000_000_000);
    }

    #[test]
    fn direct_sessions_preserve_branch_messages_variants_and_runtime_payloads() {
        let character = id(1);
        let root = id(2);
        let branch = id(3);
        let root_message = id(4);
        let branch_message = id(5);
        let variant = id(6);
        let rows = json!([
            session(
                &root,
                &character,
                None,
                &root,
                None,
                vec![message(&root_message, None, Some(&variant))]
            ),
            session(
                &branch,
                &character,
                Some(&root),
                &root,
                Some(&branch_message),
                vec![message(&branch_message, None, None)]
            )
        ]);
        let plan = plan_legacy_backup_direct_sessions(source(rows, &character))
            .expect("direct session plan");
        assert_eq!(plan.sessions.len(), 2);
        assert_eq!(plan.sessions[1].root_session_source_id, root);
        assert_eq!(
            plan.sessions[1].parent_session_source_id.as_deref(),
            Some(root.as_str())
        );
        let root_message = &plan.sessions[0].messages[0];
        assert_eq!(root_message.ordinal, 0);
        assert_eq!(
            root_message.selected_variant_source_id.as_deref(),
            Some(variant.as_str())
        );
        assert_eq!(root_message.variants[0].content, "Alternative");
        assert_eq!(root_message.usage.prompt_tokens, Some(4));
        assert_eq!(
            root_message.attachments_json,
            "[{\"id\":\"image-1\",\"storagePath\":\"photo.png\"}]"
        );
        assert!(plan.notices.iter().any(|notice| {
            notice.kind == LegacyBackupConversionNoticeKind::Lossy
                && notice.field == "[].currentGenerationAttempts"
        }));
    }

    #[test]
    fn session_model_settings_use_the_json_or_else_the_flat_columns() {
        let character = id(1);
        let with_json = id(2);
        let flat = id(3);
        let mut json_session = session(&with_json, &character, None, &with_json, None, Vec::new());
        json_session["advanced_model_settings"] = json!(
            "{\"temperature\":0.5,\"llamaGpuLayers\":10,\"promptCachingEnabled\":true,\"sdSteps\":20,\"featureGenerationSettings\":{\"helpMeReply\":{\"temperature\":0.2}}}"
        );
        let mut flat_session = session(&flat, &character, None, &flat, None, Vec::new());
        flat_session["advanced_model_settings"] = Value::Null;
        let plan = plan_legacy_backup_direct_sessions(source(
            json!([json_session, flat_session]),
            &character,
        ))
        .expect("direct session plan");
        let by_id = |id: &str| {
            &plan
                .sessions
                .iter()
                .find(|session| session.source_id == id)
                .expect("session")
                .generation_settings
                .model_settings
        };
        let json_settings = by_id(&with_json);
        assert_eq!(json_settings.chat_parameters.temperature, Some(0.5));
        assert_eq!(json_settings.chat_parameters.top_p, None);
        assert_eq!(json_settings.llama_cpp.gpu_layers, Some(10));
        assert_eq!(json_settings.chat_parameters.prompt_caching, None);
        assert!(json_settings.stable_diffusion.is_empty());
        for field in ["promptCachingEnabled", "sdSteps"] {
            assert!(plan.notices.iter().any(|notice| {
                notice.kind == LegacyBackupConversionNoticeKind::Lossy
                    && notice
                        .field
                        .ends_with(&format!(".advanced_model_settings.{field}"))
            }));
        }
        let flat_settings = by_id(&flat);
        assert_eq!(flat_settings.chat_parameters.temperature, Some(0.8));
        assert_eq!(flat_settings.chat_parameters.top_k, Some(40));
        assert_eq!(flat_settings.chat_parameters.max_output_tokens, Some(512));
        assert_eq!(flat_settings.chat_parameters.prompt_caching, None);
        assert!(plan.notices.iter().any(|notice| {
            notice.kind == LegacyBackupConversionNoticeKind::Lossy
                && notice
                    .field
                    .ends_with(".advanced_model_settings.featureGenerationSettings")
        }));
    }

    #[test]
    fn direct_sessions_keep_broken_branch_links_and_fall_back_selected_variants() {
        let character = id(10);
        let root = id(11);
        let message_id = id(12);
        let deleted_parent = id(13);
        let other_character = id(15);
        let cross_branch = id(16);
        let cross_message = id(17);
        let deleted_message = id(18);
        let rows = json!([
            session(
                &root,
                &character,
                Some(&deleted_parent),
                &deleted_parent,
                Some(&deleted_message),
                vec![message(&message_id, None, None)]
            ),
            session(
                &cross_branch,
                &other_character,
                Some(&root),
                &root,
                None,
                vec![message(&cross_message, None, None)]
            )
        ]);
        let plan = plan_legacy_backup_direct_sessions(source_with_characters(
            rows,
            &[&character, &other_character],
        ))
        .expect("a deleted parent or a cross-character branch keeps the chat");
        assert_eq!(plan.sessions.len(), 2);
        for session in &plan.sessions {
            assert_eq!(session.root_session_source_id, root);
            assert_eq!(session.branched_from_message_source_id, None);
            assert_eq!(session.messages.len(), 1);
        }
        assert_eq!(plan.sessions[0].parent_session_source_id, None);
        assert_eq!(
            plan.sessions[1].parent_session_source_id.as_deref(),
            Some(root.as_str())
        );
        let link = |field: &str, id: &str, reason| crate::LegacyImportSkip {
            kind: crate::LegacyImportSkipKind::SessionLink,
            source_key: format!("sessions.{field}:{id}"),
            reason,
        };
        let mut expected = vec![
            link(
                "parent_session_id",
                &root,
                crate::LegacyImportSkipReason::MissingSession,
            ),
            link(
                "root_session_id",
                &root,
                crate::LegacyImportSkipReason::MissingSession,
            ),
            link(
                "branched_from_message_id",
                &root,
                crate::LegacyImportSkipReason::MissingMessage,
            ),
        ];
        expected.sort();
        assert_eq!(plan.skipped, expected);

        let missing_variant = id(14);
        let rows = json!([session(
            &root,
            &character,
            None,
            &root,
            None,
            vec![message(&message_id, None, Some(&missing_variant))]
        )]);
        let mut value = rows;
        value[0]["messages"][0]["variants"] = json!([]);
        let plan = plan_legacy_backup_direct_sessions(source(value, &character))
            .expect("a missing selected variant falls back");
        assert_eq!(
            plan.sessions[0].messages[0].selected_variant_source_id,
            None
        );
        assert_eq!(
            plan.skipped,
            vec![crate::LegacyImportSkip {
                kind: crate::LegacyImportSkipKind::MessageVariantReference,
                source_key: format!("messages.selected_variant_id:{message_id}"),
                reason: crate::LegacyImportSkipReason::MissingMessageVariant,
            }]
        );
    }

    #[test]
    fn direct_sessions_have_no_session_count_cap() {
        let character = id(20);
        let rows = (0..10_001_u128)
            .map(|index| {
                let session_id = id(1_000_000 + index);
                session(&session_id, &character, None, &session_id, None, Vec::new())
            })
            .collect::<Vec<_>>();
        let plan = plan_legacy_backup_direct_sessions(source(json!(rows), &character))
            .expect("a library past the old session cap is planned");
        assert_eq!(plan.sessions.len(), 10_001);
    }

    #[test]
    fn direct_sessions_clear_and_record_stale_references() {
        let character = id(30);
        let root = id(31);
        let message_id = id(32);
        let missing_lorebook = id(33);
        let missing_scene = id(34);
        let missing_model = id(35);
        let mut rows = json!([session(
            &root,
            &character,
            None,
            &root,
            None,
            vec![message(&message_id, None, None)]
        )]);
        rows[0]["prompt_template_id"] = json!("deleted-prompt");
        rows[0]["lorebook_ids_override"] = json!(format!("[\"{missing_lorebook}\"]"));
        rows[0]["selected_scene_id"] = json!(missing_scene);
        rows[0]["messages"][0]["model_id"] = json!(missing_model);
        let plan = plan_legacy_backup_direct_sessions(source(rows, &character))
            .expect("stale references are cleared");
        let session = &plan.sessions[0];
        assert_eq!(session.prompt_source_id.as_deref(), Some("deleted-prompt"));
        assert_eq!(session.lorebook_source_ids_override, Some(Vec::new()));
        assert_eq!(session.selected_scene_source_id, None);
        assert_eq!(session.messages[0].model_source_id, None);
        let skip = |kind, source_key: String, reason| crate::LegacyImportSkip {
            kind,
            source_key,
            reason,
        };
        let mut expected = vec![
            skip(
                crate::LegacyImportSkipKind::PromptReference,
                format!("sessions.prompt_template_id:{root}"),
                crate::LegacyImportSkipReason::MissingPrompt,
            ),
            skip(
                crate::LegacyImportSkipKind::LorebookReference,
                format!("sessions.lorebook_ids_override:{root}:{missing_lorebook}"),
                crate::LegacyImportSkipReason::MissingLorebook,
            ),
            skip(
                crate::LegacyImportSkipKind::SceneReference,
                format!("sessions.selected_scene_id:{root}"),
                crate::LegacyImportSkipReason::MissingScene,
            ),
            skip(
                crate::LegacyImportSkipKind::ModelReference,
                format!("messages.model_id:{message_id}"),
                crate::LegacyImportSkipReason::MissingModelProfile,
            ),
        ];
        expected.sort();
        assert_eq!(plan.skipped, expected);
    }

    #[test]
    fn dangling_message_parents_keep_every_message_and_valid_link() {
        let first = id(701);
        let second = id(702);
        let third = id(703);
        let missing = id(704);
        let rows = serde_json::from_value(json!([
            message(&first, None, None),
            message(&second, Some(&missing), None),
            message(&third, Some(&first), None),
        ]))
        .expect("rows");
        let mut skipped = Vec::new();
        let mut notices = Vec::new();
        let messages = map_messages(
            rows,
            "[0]",
            &BTreeSet::new(),
            &mut BTreeSet::new(),
            &mut BTreeSet::new(),
            &mut skipped,
            &mut notices,
        )
        .expect("missing parent is stale metadata");
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1].source_id, second);
        assert_eq!(messages[1].content, "Hello");
        assert!(messages[1].parent_message_source_id.is_none());
        assert_eq!(
            messages[2].parent_message_source_id.as_deref(),
            Some(first.as_str())
        );
        assert_eq!(
            skipped,
            vec![crate::legacy_value_skip(
                "messages.parent_message_id",
                &second,
                crate::LegacyImportSkipReason::MissingMessage
            )]
        );
        assert!(notices.iter().any(|notice| notice.kind
            == LegacyBackupConversionNoticeKind::Lossy
            && notice.field == "[0].messages[1].parent_message_id"));
    }

    #[test]
    fn companion_sessions_preserve_effective_times_on_both_sides_of_epoch() {
        let character = id(1);
        let root = id(2);
        let first = id(3);
        for effective_at in [
            Some(i64::MIN),
            Some(-315_619_200_000),
            Some(0),
            Some(i64::MAX),
            None,
        ] {
            let mut row = session(
                &root,
                &character,
                None,
                &root,
                None,
                vec![message(&first, None, None)],
            );
            row["mode"] = json!("companion");
            row["messages"][0]["effective_at"] = json!(effective_at);
            let plan = plan_legacy_backup_direct_sessions(source(json!([row]), &character))
                .expect("companion session plan");
            let message = &plan.sessions[0].messages[0];
            assert_eq!(
                message.effective_at.map(i128::from),
                effective_at.map(i128::from)
            );
            assert_eq!(message.created_at, 10);
        }
    }

    #[test]
    fn settings_outside_their_range_are_left_to_the_model() {
        let character = id(30);
        let root = id(31);
        let mut damaged = session(&root, &character, None, &root, None, Vec::new());
        damaged["max_output_tokens"] = json!(0);
        damaged["temperature"] = json!(3.0);
        damaged["top_p"] = json!(0.5);
        let plan = plan_legacy_backup_direct_sessions(source(json!([damaged]), &character))
            .expect("session plan");
        assert_eq!(plan.sessions.len(), 1);
        assert_eq!(
            plan.skipped
                .iter()
                .map(|skip| skip.source_key.clone())
                .collect::<Vec<_>>(),
            [
                format!("sessions.max_output_tokens:{root}"),
                format!("sessions.temperature:{root}"),
            ]
        );
    }

    #[test]
    fn direct_sessions_reject_negative_metrics_and_clear_looping_parents() {
        let character = id(20);
        let root = id(21);
        let first = id(22);
        let second = id(23);
        let mut negative = session(
            &root,
            &character,
            None,
            &root,
            None,
            vec![message(&first, None, None)],
        );
        negative["messages"][0]["prompt_tokens"] = json!(-1);
        assert!(matches!(
            plan_legacy_backup_direct_sessions(source(json!([negative]), &character)),
            Err(LegacyBackupSessionError::Malformed { ref field })
                if field == "[0].messages[0].prompt_tokens"
        ));

        let mut invalid_mtp = session(
            &root,
            &character,
            None,
            &root,
            None,
            vec![message(&first, None, None)],
        );
        invalid_mtp["messages"][0]["mtp_stats"] = "{\"draftTokens\":-1}".into();
        assert!(matches!(
            plan_legacy_backup_direct_sessions(source(json!([invalid_mtp]), &character)),
            Err(LegacyBackupSessionError::Malformed { ref field })
                if field == "[0].messages[0].mtp_stats.draftTokens"
        ));

        let mut null_text_mtp = session(
            &root,
            &character,
            None,
            &root,
            None,
            vec![message(&first, None, None)],
        );
        null_text_mtp["messages"][0]["mtp_stats"] = "null".into();
        assert!(
            plan_legacy_backup_direct_sessions(source(json!([null_text_mtp]), &character)).is_ok()
        );

        let cycle = session(
            &root,
            &character,
            None,
            &root,
            None,
            vec![
                message(&first, Some(&second), None),
                message(&second, Some(&first), None),
            ],
        );
        let plan = plan_legacy_backup_direct_sessions(source(json!([cycle]), &character))
            .expect("a looping parent is stale metadata");
        let messages = &plan.sessions[0].messages;
        assert_eq!(messages.len(), 2);
        assert!(messages[0].parent_message_source_id.is_none());
        assert_eq!(
            messages[1].parent_message_source_id.as_deref(),
            Some(first.as_str())
        );
        assert!(plan.skipped.contains(&crate::legacy_value_skip(
            "messages.parent_message_id",
            &first,
            crate::LegacyImportSkipReason::MalformedLegacyValue,
        )));
    }
}
