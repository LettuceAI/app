use std::collections::{BTreeMap, BTreeSet};

use lettuce_types::ContentHash;
use serde::Deserialize;
use serde_json::Value;

use super::legacy_backup_recovery::{DamageSearch, HISTORY_DOCUMENTS, location};

use crate::{
    LegacyBackupAsrError, LegacyBackupAuthoredError, LegacyBackupConfigurationError,
    LegacyBackupConversionNotice, LegacyBackupCreationHelperError, LegacyBackupCreationHelperPlan,
    LegacyBackupDocumentKind, LegacyBackupGroupSessionError, LegacyBackupInventory,
    LegacyBackupMediaPlanError, LegacyBackupMediaRoot, LegacyBackupMemoryEmbeddingError,
    LegacyBackupPricingError, LegacyBackupScheduledNoteError, LegacyBackupSessionError,
    LegacyBackupUsageError, plan_legacy_backup_asr, plan_legacy_backup_authored,
    plan_legacy_backup_authored_media, plan_legacy_backup_companion_shared_memory,
    plan_legacy_backup_configuration, plan_legacy_backup_direct_sessions,
    plan_legacy_backup_group_sessions, plan_legacy_backup_memory_embeddings,
    plan_legacy_backup_pricing, plan_legacy_backup_scheduled_notes, plan_legacy_backup_usage,
};

const DOCUMENT_KINDS: [LegacyBackupDocumentKind; 26] = [
    LegacyBackupDocumentKind::Meta,
    LegacyBackupDocumentKind::Settings,
    LegacyBackupDocumentKind::ProviderCredentials,
    LegacyBackupDocumentKind::Models,
    LegacyBackupDocumentKind::AudioProviders,
    LegacyBackupDocumentKind::UserVoices,
    LegacyBackupDocumentKind::ModelPricingCache,
    LegacyBackupDocumentKind::Secrets,
    LegacyBackupDocumentKind::PromptTemplates,
    LegacyBackupDocumentKind::ChatTemplates,
    LegacyBackupDocumentKind::Personas,
    LegacyBackupDocumentKind::Characters,
    LegacyBackupDocumentKind::CompanionScheduledNotes,
    LegacyBackupDocumentKind::CompanionSharedMemory,
    LegacyBackupDocumentKind::MemoryEmbeddings,
    LegacyBackupDocumentKind::Sessions,
    LegacyBackupDocumentKind::CreationHelperSessions,
    LegacyBackupDocumentKind::AsrLearning,
    LegacyBackupDocumentKind::GroupCharacters,
    LegacyBackupDocumentKind::GroupSessions,
    LegacyBackupDocumentKind::UsageRecords,
    LegacyBackupDocumentKind::Lorebooks,
    LegacyBackupDocumentKind::CharacterLorebooks,
    LegacyBackupDocumentKind::ImageLoras,
    LegacyBackupDocumentKind::PlaygroundGenerations,
    LegacyBackupDocumentKind::LlmGenerationMetrics,
];
const META_TEXT_LIMIT: usize = 1_000_000;

#[derive(Debug)]
pub struct LegacyBackupCompatibilityPlan {
    pub fingerprint: ContentHash,
    pub coverage: LegacyBackupCompatibilityCoverage,
    pub notices: Vec<LegacyBackupConversionNotice>,
    pub creation_helpers: LegacyBackupCreationHelperPlan,
    pub images: crate::LegacyBackupImagePlan,
    pub llm_metrics: crate::LegacyBackupLlmMetricsPlan,
    /// What had to be cleared or left out before the source could be planned.
    pub left_out: Vec<crate::LegacyImportSkip>,
}

impl LegacyBackupCompatibilityPlan {
    #[must_use]
    pub fn warnings(&self) -> &[crate::LegacyBackupWarning] {
        &self.inventory().warnings
    }

    #[must_use]
    pub fn legacy_import_plan(&self) -> crate::LegacyImportPlan {
        let asr = &self
            .creation_helpers
            .source
            .source
            .source
            .source
            .source
            .source
            .source
            .source;
        let authored = &asr.source.authored;
        let group_sessions = &self.creation_helpers.source.source.source.source;
        let direct_sessions = &group_sessions.source;
        let companion_shared = &self.creation_helpers.source.source;
        let mut plan = crate::LegacyImportPlan {
            provider_models: authored.configuration.provider_models.clone(),
            prompts: authored.configuration.prompts.clone(),
            personas: authored.personas.clone(),
            lorebooks: authored.lorebooks.clone(),
            asr: asr.asr.clone(),
            media: asr.source.media.clone(),
            source_fingerprint: Some(self.fingerprint.clone()),
            later_skips: Vec::new(),
        };
        let sealed = [
            &plan.provider_models.skipped,
            &plan.prompts.skipped,
            &plan.personas.skipped,
            &plan.lorebooks.skipped,
            &plan.media.skipped,
        ]
        .into_iter()
        .flatten()
        .map(|skip| (skip.kind, skip.source_key.clone()))
        .collect::<BTreeSet<_>>();
        let mut later_skips = authored
            .configuration
            .skipped
            .iter()
            .chain(&authored.skipped)
            .chain(&direct_sessions.skipped)
            .chain(&group_sessions.skipped)
            .chain(&companion_shared.source.skipped)
            .chain(&companion_shared.skipped)
            .chain(&self.memory_embeddings().skipped)
            .chain(&self.images.skipped)
            .chain(&self.llm_metrics.skipped)
            .chain(&self.left_out)
            .filter(|skip| !sealed.contains(&(skip.kind, skip.source_key.clone())))
            .cloned()
            .collect::<Vec<_>>();
        later_skips.sort();
        later_skips
            .dedup_by(|left, right| left.kind == right.kind && left.source_key == right.source_key);
        plan.later_skips = later_skips;
        plan
    }

    #[must_use]
    pub fn authored_plan(&self) -> &crate::LegacyBackupAuthoredPlan {
        &self
            .creation_helpers
            .source
            .source
            .source
            .source
            .source
            .source
            .source
            .source
            .source
            .authored
    }

    #[must_use]
    pub fn usage_records(&self) -> &crate::LegacyBackupUsagePlan {
        &self.direct_sessions().source.source
    }

    #[must_use]
    pub fn memory_embeddings(&self) -> &crate::LegacyBackupMemoryEmbeddingPlan {
        &self.creation_helpers.source
    }

    #[must_use]
    pub fn group_sessions(&self) -> &crate::LegacyBackupGroupSessionPlan {
        &self.creation_helpers.source.source.source.source
    }

    #[must_use]
    pub fn direct_sessions(&self) -> &crate::LegacyBackupDirectSessionPlan {
        &self.creation_helpers.source.source.source.source.source
    }

    /// One planned media object of the source, by its archive path.
    #[must_use]
    pub fn media(&self, relative_path: &str) -> Option<&crate::LegacyBackupMedia> {
        self.inventory()
            .media
            .iter()
            .find(|media| crate::legacy::legacy_backup_media::archive_path(media) == relative_path)
    }

    /// The source counts a legacy import admission validates, derived from the
    /// planned source.
    #[must_use]
    pub fn database_inventory(&self) -> crate::LegacyDatabaseInventory {
        let authored = self.authored_plan();
        let configuration = &authored.configuration;
        let count = |value: usize| u64::try_from(value).unwrap_or(u64::MAX);
        crate::LegacyDatabaseInventory {
            schema_version: configuration.source_schema_version,
            provider_accounts: count(
                configuration
                    .provider_models
                    .provider_accounts
                    .iter()
                    .filter(|provider| {
                        provider.origin == crate::LegacyProviderAccountOrigin::Stored
                    })
                    .count(),
            ),
            models: count(configuration.provider_models.model_profiles.len()),
            prompts: count(configuration.prompts.prompts.len()),
            personas: count(authored.personas.personas.len()),
            characters: count(authored.characters.len()),
            lorebooks: count(authored.lorebooks.lorebooks.len()),
            chat_templates: count(configuration.chat_templates.len()),
            direct_conversations: count(self.direct_sessions().sessions.len()),
            group_profiles: count(authored.groups.len()),
            group_conversations: count(self.group_sessions().sessions.len()),
        }
    }

    pub(crate) fn inventory(&self) -> &LegacyBackupInventory {
        &self.configuration().source
    }

    pub(crate) fn secret_count(&self) -> usize {
        self.configuration().secrets.len()
    }

    fn configuration(&self) -> &crate::LegacyBackupConfigurationPlan {
        &self
            .creation_helpers
            .source
            .source
            .source
            .source
            .source
            .source
            .source
            .source
            .source
            .authored
            .configuration
    }

    pub(crate) fn verify_seal(&self) -> Result<(), LegacyBackupCompatibilityError> {
        let coverage = build_coverage(self.inventory())?;
        let images = crate::plan_legacy_backup_images(self.inventory())?;
        let llm_metrics = crate::plan_legacy_backup_llm_metrics(self.inventory())?;
        let mut notices = validate_meta(self.inventory())?;
        notices.extend(self.creation_helpers.notices.iter().cloned());
        notices.extend(images.notices.iter().cloned());
        notices.extend(llm_metrics.notices.iter().cloned());
        notices.sort();
        notices.dedup();
        let fingerprint = fingerprint(&self.creation_helpers, &coverage, &notices)?;
        if coverage != self.coverage
            || notices != self.notices
            || fingerprint != self.fingerprint
            || images != self.images
            || llm_metrics != self.llm_metrics
        {
            return Err(LegacyBackupCompatibilityError::InvalidSeal);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyBackupCompatibilityCoverage {
    pub documents: Vec<LegacyBackupDocumentCoverage>,
    pub media: Vec<LegacyBackupMediaCoverage>,
    pub present_document_count: u64,
    pub absent_document_count: u64,
    pub media_object_count: u64,
    pub media_byte_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyBackupDocumentCoverage {
    pub kind: LegacyBackupDocumentKind,
    pub present: bool,
    pub byte_count: u64,
    pub content_hash: Option<ContentHash>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyBackupMediaCoverage {
    pub root: LegacyBackupMediaRoot,
    pub relative_segments: Vec<String>,
    pub byte_count: u64,
    pub content_hash: ContentHash,
}

#[derive(Debug, thiserror::Error)]
pub enum LegacyBackupCompatibilityError {
    #[error("legacy backup inventory contains duplicate document or media identities")]
    DuplicateInventory,
    #[error("legacy backup inventory size cannot be represented: {reason}")]
    LimitExceeded { reason: &'static str },
    #[error("legacy backup metadata document is malformed: {reason}")]
    InvalidMeta { reason: String },
    #[error("legacy backup compatibility seal is invalid")]
    InvalidSeal,
    #[error(transparent)]
    Configuration(#[from] LegacyBackupConfigurationError),
    #[error(transparent)]
    Authored(#[from] LegacyBackupAuthoredError),
    #[error(transparent)]
    Media(#[from] LegacyBackupMediaPlanError),
    #[error(transparent)]
    Asr(#[from] LegacyBackupAsrError),
    #[error(transparent)]
    Usage(#[from] LegacyBackupUsageError),
    #[error(transparent)]
    Pricing(#[from] LegacyBackupPricingError),
    #[error(transparent)]
    DirectSessions(#[from] LegacyBackupSessionError),
    #[error(transparent)]
    GroupSessions(#[from] LegacyBackupGroupSessionError),
    #[error(transparent)]
    ScheduledNotes(#[from] LegacyBackupScheduledNoteError),
    #[error(transparent)]
    CompanionSharedMemory(#[from] crate::LegacyBackupCompanionSharedMemoryError),
    #[error(transparent)]
    MemoryEmbeddings(#[from] LegacyBackupMemoryEmbeddingError),
    #[error(transparent)]
    CreationHelpers(#[from] LegacyBackupCreationHelperError),
    #[error(transparent)]
    Images(#[from] crate::LegacyBackupImageError),
    #[error(transparent)]
    LlmMetrics(#[from] crate::LegacyBackupLlmMetricsError),
}

pub fn plan_legacy_backup_compatibility(
    mut inventory: LegacyBackupInventory,
) -> Result<LegacyBackupCompatibilityPlan, LegacyBackupCompatibilityError> {
    super::legacy_backup_group_sessions::restore_group_overrides(&mut inventory);
    let coverage = build_coverage(&inventory)?;
    let mut meta_notices = validate_meta(&inventory)?;
    let images = crate::plan_legacy_backup_images(&inventory)?;
    let llm_metrics = crate::plan_legacy_backup_llm_metrics(&inventory)?;
    let configuration = plan_legacy_backup_configuration(inventory)?;
    let authored = plan_legacy_backup_authored(configuration)?;
    let media = plan_legacy_backup_authored_media(authored)?;
    let asr = plan_legacy_backup_asr(media)?;
    let usage = plan_legacy_backup_usage(asr)?;
    let pricing = plan_legacy_backup_pricing(usage)?;
    let direct = plan_legacy_backup_direct_sessions(pricing)?;
    let group = plan_legacy_backup_group_sessions(direct)?;
    let notes = plan_legacy_backup_scheduled_notes(group)?;
    let shared = plan_legacy_backup_companion_shared_memory(notes)?;
    let embeddings = plan_legacy_backup_memory_embeddings(shared)?;
    let creation_helpers =
        super::legacy_backup_creation_helper::skip_legacy_backup_creation_helpers(embeddings);
    meta_notices.extend(creation_helpers.notices.iter().cloned());
    meta_notices.extend(images.notices.iter().cloned());
    meta_notices.extend(llm_metrics.notices.iter().cloned());
    meta_notices.sort();
    meta_notices.dedup();
    let notices = meta_notices;
    let fingerprint = fingerprint(&creation_helpers, &coverage, &notices)?;
    Ok(LegacyBackupCompatibilityPlan {
        fingerprint,
        coverage,
        notices,
        creation_helpers,
        images,
        llm_metrics,
        left_out: Vec::new(),
    })
}

// Repair required JSON columns together. Clearing them to null would make
// the entire typed sessions document unreadable on the next planning pass.
fn repair_chat_arrays(
    inventory: &mut LegacyBackupInventory,
    skips: &mut Vec<crate::LegacyImportSkip>,
) {
    use LegacyBackupDocumentKind::{GroupSessions, Sessions};
    for document in &mut inventory.documents {
        if !matches!(document.kind, Sessions | GroupSessions) {
            continue;
        }
        let Ok(mut sessions) = serde_json::from_slice::<Vec<Value>>(&document.bytes) else {
            continue;
        };
        let before = skips.len();
        let mut repair = |row: &mut Value, table: &str, fields: &[&str]| {
            let Some(object) = row.as_object_mut() else {
                return;
            };
            for &field in fields {
                let value = object.get(field);
                if value.and_then(Value::as_str).is_some_and(|raw| {
                    serde_json::from_str::<Vec<serde::de::IgnoredAny>>(raw).is_ok()
                }) {
                    continue;
                }
                let replacement = value
                    .filter(|v| v.is_array())
                    .map_or_else(|| "[]".to_owned(), Value::to_string);
                let id = object
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                skips.push(crate::legacy_value_skip(
                    &format!("{table}.{field}"),
                    id,
                    crate::LegacyImportSkipReason::MalformedLegacyValue,
                ));
                object.insert(field.to_owned(), Value::String(replacement));
            }
        };
        let group = document.kind == GroupSessions;
        for session in &mut sessions {
            repair(
                session,
                document_name(document.kind),
                &["memories", "memory_embeddings", "memory_tool_events"],
            );
            let Some(messages) = session.get_mut("messages").and_then(Value::as_array_mut) else {
                continue;
            };
            for message in messages {
                repair(
                    message,
                    if group { "group_messages" } else { "messages" },
                    &["attachments", "memory_refs", "used_lorebook_entries"],
                );
                if group
                    && let Some(variants) =
                        message.get_mut("variants").and_then(Value::as_array_mut)
                {
                    for variant in variants {
                        repair(variant, "group_message_variants", &["attachments"]);
                    }
                }
            }
        }
        if skips.len() > before {
            document.bytes = zeroize::Zeroizing::new(
                serde_json::to_vec(&sessions).expect("JSON values serialize"),
            );
        }
    }
}

/// Plans a legacy source, and when a damaged record stops the plan, clears the
/// damaged value or else leaves out its record and plans again. A source that
/// plans at once is read once and not copied.
pub fn plan_legacy_backup_recovering<E: From<LegacyBackupCompatibilityError>>(
    mut read: impl FnMut() -> Result<LegacyBackupInventory, E>,
) -> Result<LegacyBackupCompatibilityPlan, E> {
    let mut error = match plan_legacy_backup_compatibility(read()?) {
        Ok(plan) => return Ok(plan),
        Err(error) if location(&error).is_none() => return Err(error.into()),
        Err(error) => error,
    };
    let mut inventory = read()?;
    let mut left_out = Vec::new();
    repair_chat_arrays(&mut inventory, &mut left_out);
    if !left_out.is_empty() {
        match plan_legacy_backup_compatibility(inventory.clone()) {
            Ok(mut plan) => {
                plan.left_out = left_out;
                return Ok(plan);
            }
            Err(next) => error = next,
        }
    }
    let mut search = DamageSearch::default();
    // Each retry either clears a non-null scalar or removes a record.
    loop {
        tracing::warn!(error = ?error, "a damaged legacy record was found");
        let found = damage(&error);
        if let Some(found) = &found
            && let Some(skip) = clear_value(&mut inventory, found)
        {
            match plan_legacy_backup_compatibility(inventory.clone()) {
                Ok(mut plan) => {
                    left_out.push(skip);
                    plan.left_out = left_out;
                    return Ok(plan);
                }
                Err(next) if damage(&next).is_some_and(|next| next != *found) => {
                    left_out.push(skip);
                    error = next;
                    continue;
                }
                Err(_) => {}
            }
        }
        let in_history = found
            .as_ref()
            .is_some_and(|found| HISTORY_DOCUMENTS.contains(&found.document));
        let mut skip = None;
        if !in_history {
            skip = search.repair(&mut inventory, &error);
        }
        let Some(skip) = skip
            .or_else(|| leave_out_record(&mut inventory, &found?))
            .or_else(|| {
                in_history
                    .then(|| search.repair(&mut inventory, &error))
                    .flatten()
            })
        else {
            break;
        };
        left_out.push(skip);
        match plan_legacy_backup_compatibility(inventory.clone()) {
            Ok(mut plan) => {
                plan.left_out = left_out;
                return Ok(plan);
            }
            Err(next) => error = next,
        }
    }
    Err(error.into())
}

#[derive(Debug, PartialEq, Eq)]
struct Damage {
    document: LegacyBackupDocumentKind,
    index: usize,
    /// The path of the damaged value inside its record.
    path: String,
}

/// The record a planning error names, when the error names a single one.
fn damage(error: &LegacyBackupCompatibilityError) -> Option<Damage> {
    use LegacyBackupCompatibilityError as Error;
    let (document, field) = match error {
        Error::Configuration(
            LegacyBackupConfigurationError::Malformed { document, field }
            | LegacyBackupConfigurationError::Orphan { document, field },
        ) => (*document, field),
        Error::Usage(LegacyBackupUsageError::Malformed { field }) => {
            (LegacyBackupDocumentKind::UsageRecords, field)
        }
        Error::Pricing(LegacyBackupPricingError::Malformed { field }) => {
            (LegacyBackupDocumentKind::ModelPricingCache, field)
        }
        Error::DirectSessions(
            LegacyBackupSessionError::Malformed { field }
            | LegacyBackupSessionError::Orphan { field },
        ) => (LegacyBackupDocumentKind::Sessions, field),
        Error::GroupSessions(
            LegacyBackupGroupSessionError::Malformed { field }
            | LegacyBackupGroupSessionError::Orphan { field },
        ) => (LegacyBackupDocumentKind::GroupSessions, field),
        Error::MemoryEmbeddings(
            LegacyBackupMemoryEmbeddingError::Malformed { field }
            | LegacyBackupMemoryEmbeddingError::Conflict { field },
        ) => (LegacyBackupDocumentKind::MemoryEmbeddings, field),
        _ => return None,
    };
    let (index, path) = field.strip_prefix('[')?.split_once(']')?;
    Some(Damage {
        document,
        index: index.parse().ok()?,
        path: path.trim_start_matches('.').to_owned(),
    })
}

/// Clears the damaged value; a path that leads into a JSON text clears the
/// whole text. Returns nothing when there is no value to clear.
fn clear_value(
    inventory: &mut LegacyBackupInventory,
    damage: &Damage,
) -> Option<crate::LegacyImportSkip> {
    if damage.path.is_empty() || damage.path.rsplit('.').next() == Some("id") {
        return None;
    }
    edit_records(inventory, damage, |records| {
        let record = records.get_mut(damage.index)?;
        let key = record_key(record, damage);
        let mut value = record;
        for step in damage.path.replace('[', ".[").split('.') {
            if step.is_empty() {
                continue;
            }
            if !(value.is_object() || value.is_array()) {
                break;
            }
            value = match step.strip_prefix('[') {
                Some(index) => value.get_mut(index.strip_suffix(']')?.parse::<usize>().ok()?)?,
                None => value.get_mut(step)?,
            };
        }
        if value.is_null() || value.is_object() || value.is_array() {
            return None;
        }
        *value = Value::Null;
        Some(format!("{key}:{}", damage.path))
    })
}

fn leave_out_record(
    inventory: &mut LegacyBackupInventory,
    damage: &Damage,
) -> Option<crate::LegacyImportSkip> {
    edit_records(inventory, damage, |records| {
        if let Some(path) = damage.path.strip_prefix("messages[") {
            let (index, rest) = path.split_once(']')?;
            let messages = records
                .get_mut(damage.index)?
                .get_mut("messages")?
                .as_array_mut()?;
            let index = index.parse::<usize>().ok()?;
            let group = damage.document == LegacyBackupDocumentKind::GroupSessions;
            let (rows, index, table) = if let Some(path) = rest.strip_prefix(".variants[") {
                let variants = messages
                    .get_mut(index)?
                    .get_mut("variants")?
                    .as_array_mut()?;
                (
                    variants,
                    path.split_once(']')?.0.parse().ok()?,
                    if group {
                        "group_message_variants"
                    } else {
                        "message_variants"
                    },
                )
            } else {
                (
                    messages,
                    index,
                    if group { "group_messages" } else { "messages" },
                )
            };
            let row = (index < rows.len()).then(|| rows.remove(index))?;
            let id = row.get("id").and_then(Value::as_str).unwrap_or("unknown");
            return Some(format!("{table}:{id}"));
        }
        let record = (damage.index < records.len()).then(|| records.remove(damage.index))?;
        Some(record_key(&record, damage))
    })
}

fn record_key(record: &Value, damage: &Damage) -> String {
    let id = record
        .get("id")
        .and_then(Value::as_str)
        .map_or_else(|| damage.index.to_string(), str::to_owned);
    format!("{}:{id}", document_name(damage.document))
}

fn edit_records(
    inventory: &mut LegacyBackupInventory,
    damage: &Damage,
    edit: impl FnOnce(&mut Vec<Value>) -> Option<String>,
) -> Option<crate::LegacyImportSkip> {
    let document = inventory
        .documents
        .iter_mut()
        .find(|document| document.kind == damage.document)?;
    let mut records = serde_json::from_slice::<Vec<Value>>(&document.bytes).ok()?;
    let source_key = edit(&mut records)?;
    document.bytes = zeroize::Zeroizing::new(serde_json::to_vec(&records).ok()?);
    Some(crate::LegacyImportSkip {
        kind: crate::LegacyImportSkipKind::LegacyValue,
        source_key,
        reason: crate::LegacyImportSkipReason::MalformedLegacyValue,
    })
}

#[derive(Deserialize)]
struct MetaEntry {
    key: String,
    value: Option<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

fn validate_meta(
    inventory: &LegacyBackupInventory,
) -> Result<Vec<LegacyBackupConversionNotice>, LegacyBackupCompatibilityError> {
    let mut notices = inventory
        .warnings
        .iter()
        .filter_map(|warning| {
            let crate::LegacyBackupWarning::UnknownEntry { name } = warning else {
                return None;
            };
            Some(LegacyBackupConversionNotice {
                kind: crate::LegacyBackupConversionNoticeKind::Unsupported,
                document: LegacyBackupDocumentKind::Meta,
                field: format!("archive:{name}"),
            })
        })
        .collect::<Vec<_>>();
    let Some(document) = inventory
        .documents
        .iter()
        .find(|document| document.kind == LegacyBackupDocumentKind::Meta)
    else {
        notices.push(LegacyBackupConversionNotice {
            kind: crate::LegacyBackupConversionNoticeKind::Absent,
            document: LegacyBackupDocumentKind::Meta,
            field: "$".into(),
        });
        return Ok(notices);
    };
    let rows: Vec<MetaEntry> = serde_json::from_slice(&document.bytes).map_err(|error| {
        LegacyBackupCompatibilityError::InvalidMeta {
            reason: format!("meta document is not a json array of entries: {error}"),
        }
    })?;
    let mut keys = BTreeSet::new();
    for (index, row) in rows.into_iter().enumerate() {
        if row.key.is_empty()
            || row.key.len() > META_TEXT_LIMIT
            || row
                .value
                .as_ref()
                .is_some_and(|value| value.len() > META_TEXT_LIMIT)
            || !keys.insert(row.key)
        {
            return Err(LegacyBackupCompatibilityError::InvalidMeta {
                reason: "meta entry has an oversized value or a duplicated key".to_owned(),
            });
        }
        for field in row.extra.keys() {
            notices.push(LegacyBackupConversionNotice {
                kind: crate::LegacyBackupConversionNoticeKind::Unsupported,
                document: LegacyBackupDocumentKind::Meta,
                field: format!("[{index}].{field}"),
            });
        }
    }
    notices.push(LegacyBackupConversionNotice {
        kind: crate::LegacyBackupConversionNoticeKind::Unsupported,
        document: LegacyBackupDocumentKind::Meta,
        field: "$[].legacy_database_metadata".into(),
    });
    Ok(notices)
}

fn build_coverage(
    inventory: &LegacyBackupInventory,
) -> Result<LegacyBackupCompatibilityCoverage, LegacyBackupCompatibilityError> {
    let mut seen_documents = BTreeSet::new();
    for document in &inventory.documents {
        if !seen_documents.insert(document.kind) {
            return Err(LegacyBackupCompatibilityError::DuplicateInventory);
        }
    }
    let documents = DOCUMENT_KINDS
        .iter()
        .map(|kind| {
            let document = inventory
                .documents
                .iter()
                .find(|document| document.kind == *kind);
            Ok(LegacyBackupDocumentCoverage {
                kind: *kind,
                present: document.is_some(),
                byte_count: document
                    .map(|document| u64::try_from(document.bytes.len()))
                    .transpose()
                    .map_err(|_| LegacyBackupCompatibilityError::LimitExceeded {
                        reason: "document byte count exceeds the u64 range",
                    })?
                    .unwrap_or(0),
                content_hash: document.map(|document| hash_bytes(&document.bytes)),
            })
        })
        .collect::<Result<Vec<_>, LegacyBackupCompatibilityError>>()?;
    if seen_documents.len() != inventory.documents.len() {
        return Err(LegacyBackupCompatibilityError::DuplicateInventory);
    }

    let mut seen_media = BTreeSet::new();
    let mut media = Vec::with_capacity(inventory.media.len());
    let mut media_byte_count = 0_u64;
    for item in inventory
        .media
        .iter()
        .filter(|item| item.root != LegacyBackupMediaRoot::Inline)
    {
        if !seen_media.insert((item.root, item.relative_segments.clone())) {
            return Err(LegacyBackupCompatibilityError::DuplicateInventory);
        }
        let byte_count = item.byte_len;
        media_byte_count = media_byte_count.checked_add(byte_count).ok_or(
            LegacyBackupCompatibilityError::LimitExceeded {
                reason: "media byte count overflowed",
            },
        )?;
        media.push(LegacyBackupMediaCoverage {
            root: item.root,
            relative_segments: item.relative_segments.clone(),
            byte_count,
            content_hash: item.content_hash.clone(),
        });
    }
    media.sort_by(|left, right| {
        (left.root, &left.relative_segments).cmp(&(right.root, &right.relative_segments))
    });

    let present_document_count = u64::try_from(seen_documents.len()).map_err(|_| {
        LegacyBackupCompatibilityError::LimitExceeded {
            reason: "present document count exceeds the u64 range",
        }
    })?;
    let document_count = u64::try_from(DOCUMENT_KINDS.len()).map_err(|_| {
        LegacyBackupCompatibilityError::LimitExceeded {
            reason: "document kind count exceeds the u64 range",
        }
    })?;
    let media_object_count =
        u64::try_from(media.len()).map_err(|_| LegacyBackupCompatibilityError::LimitExceeded {
            reason: "media object count exceeds the u64 range",
        })?;
    Ok(LegacyBackupCompatibilityCoverage {
        documents,
        media,
        present_document_count,
        absent_document_count: document_count - present_document_count,
        media_object_count,
        media_byte_count,
    })
}

fn fingerprint(
    plan: &LegacyBackupCreationHelperPlan,
    coverage: &LegacyBackupCompatibilityCoverage,
    notices: &[LegacyBackupConversionNotice],
) -> Result<ContentHash, LegacyBackupCompatibilityError> {
    let inventory = &plan
        .source
        .source
        .source
        .source
        .source
        .source
        .source
        .source
        .source
        .authored
        .configuration
        .source;
    let mut hasher = blake3::Hasher::new();
    add_bytes(&mut hasher, b"lettuce.legacy-backup.compatibility-plan.v1");
    add_u64(&mut hasher, u64::from(inventory.version));
    add_u64(&mut hasher, inventory.created_at);
    add_bytes(&mut hasher, inventory.app_version.as_bytes());
    add_bytes(&mut hasher, inventory.source_hash.as_str().as_bytes());
    for document in &coverage.documents {
        add_bytes(&mut hasher, document_name(document.kind).as_bytes());
        add_u64(&mut hasher, u64::from(document.present));
        add_u64(&mut hasher, document.byte_count);
        add_bytes(
            &mut hasher,
            document
                .content_hash
                .as_ref()
                .map_or(&[][..], |value| value.as_str().as_bytes()),
        );
    }
    for item in &coverage.media {
        add_bytes(&mut hasher, media_root_name(item.root).as_bytes());
        add_u64(
            &mut hasher,
            u64::try_from(item.relative_segments.len()).map_err(|_| {
                LegacyBackupCompatibilityError::LimitExceeded {
                    reason: "relative segment count exceeds the u64 range",
                }
            })?,
        );
        for segment in &item.relative_segments {
            add_bytes(&mut hasher, segment.as_bytes());
        }
        add_u64(&mut hasher, item.byte_count);
        add_bytes(&mut hasher, item.content_hash.as_str().as_bytes());
    }
    for notice in notices {
        add_bytes(&mut hasher, notice_kind_name(notice.kind).as_bytes());
        add_bytes(&mut hasher, document_name(notice.document).as_bytes());
        add_bytes(&mut hasher, notice.field.as_bytes());
    }
    Ok(ContentHash::parse(hasher.finalize().to_hex().to_string()).expect("BLAKE3 is valid"))
}

fn add_bytes(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    add_u64(hasher, bytes.len() as u64);
    hasher.update(bytes);
}

fn add_u64(hasher: &mut blake3::Hasher, value: u64) {
    hasher.update(&value.to_le_bytes());
}

fn hash_bytes(bytes: &[u8]) -> ContentHash {
    ContentHash::parse(blake3::hash(bytes).to_hex().to_string()).expect("BLAKE3 is valid")
}

fn notice_kind_name(kind: crate::LegacyBackupConversionNoticeKind) -> &'static str {
    match kind {
        crate::LegacyBackupConversionNoticeKind::Absent => "absent",
        crate::LegacyBackupConversionNoticeKind::Unsupported => "unsupported",
        crate::LegacyBackupConversionNoticeKind::Lossy => "lossy",
    }
}

fn media_root_name(root: LegacyBackupMediaRoot) -> &'static str {
    match root {
        LegacyBackupMediaRoot::Images => "images",
        LegacyBackupMediaRoot::Avatars => "avatars",
        LegacyBackupMediaRoot::Attachments => "attachments",
        LegacyBackupMediaRoot::Sessions => "sessions",
        LegacyBackupMediaRoot::GeneratedImages => "generated_images",
        LegacyBackupMediaRoot::Inline => "inline",
    }
}

pub(super) fn document_name(kind: LegacyBackupDocumentKind) -> &'static str {
    match kind {
        LegacyBackupDocumentKind::Meta => "meta",
        LegacyBackupDocumentKind::Settings => "settings",
        LegacyBackupDocumentKind::ProviderCredentials => "provider_credentials",
        LegacyBackupDocumentKind::Models => "models",
        LegacyBackupDocumentKind::AudioProviders => "audio_providers",
        LegacyBackupDocumentKind::UserVoices => "user_voices",
        LegacyBackupDocumentKind::ModelPricingCache => "model_pricing_cache",
        LegacyBackupDocumentKind::Secrets => "secrets",
        LegacyBackupDocumentKind::PromptTemplates => "prompt_templates",
        LegacyBackupDocumentKind::ChatTemplates => "chat_templates",
        LegacyBackupDocumentKind::Personas => "personas",
        LegacyBackupDocumentKind::Characters => "characters",
        LegacyBackupDocumentKind::CompanionScheduledNotes => "companion_scheduled_notes",
        LegacyBackupDocumentKind::CompanionSharedMemory => "companion_shared_memory",
        LegacyBackupDocumentKind::MemoryEmbeddings => "memory_embeddings",
        LegacyBackupDocumentKind::Sessions => "sessions",
        LegacyBackupDocumentKind::CreationHelperSessions => "creation_helper_sessions",
        LegacyBackupDocumentKind::AsrLearning => "asr_learning",
        LegacyBackupDocumentKind::GroupCharacters => "group_characters",
        LegacyBackupDocumentKind::GroupSessions => "group_sessions",
        LegacyBackupDocumentKind::UsageRecords => "usage_records",
        LegacyBackupDocumentKind::Lorebooks => "lorebooks",
        LegacyBackupDocumentKind::CharacterLorebooks => "character_lorebooks",
        LegacyBackupDocumentKind::ImageLoras => "image_loras",
        LegacyBackupDocumentKind::PlaygroundGenerations => "playground_generations",
        LegacyBackupDocumentKind::LlmGenerationMetrics => "llm_generation_metrics",
    }
}

#[cfg(test)]
mod tests {
    use lettuce_types::ContentHash;
    use zeroize::Zeroizing;

    use super::*;
    use crate::{LegacyBackupDocument, LegacyBackupMedia};

    fn inventory() -> LegacyBackupInventory {
        LegacyBackupInventory {
            warnings: Vec::new(),
            version: 2,
            created_at: 1_700_000_000_000,
            app_version: "1.0.0".into(),
            source_hash: ContentHash::parse("ab".repeat(32)).expect("source hash"),
            documents: Vec::new(),
            media: Vec::new(),
        }
    }

    #[test]
    fn creation_helper_documents_are_skipped_without_parsing_their_contents() {
        let empty = plan_legacy_backup_compatibility(inventory()).expect("empty plan");
        let malformed_session = serde_json::to_vec(&serde_json::json!([{
            "session_json": "{\"messages\":[{\"toolCalls\":[{\"id\":null}]}]}",
            "uploaded_images_json": "not JSON"
        }]))
        .expect("creation helper document");
        for bytes in [b"not JSON".to_vec(), malformed_session] {
            let mut source = inventory();
            source.documents.push(LegacyBackupDocument {
                kind: LegacyBackupDocumentKind::CreationHelperSessions,
                bytes: Zeroizing::new(bytes.clone()),
            });

            let plan = plan_legacy_backup_compatibility(source).expect("ignored creation helpers");

            assert!(plan.creation_helpers.sessions.is_empty());
            assert!(plan.notices.iter().any(|notice| {
                notice.kind == crate::LegacyBackupConversionNoticeKind::Unsupported
                    && notice.document == LegacyBackupDocumentKind::CreationHelperSessions
                    && notice.field == "$"
            }));
            assert_eq!(plan.coverage.present_document_count, 1);
            assert_eq!(
                plan.inventory().documents[0].bytes.as_slice(),
                bytes.as_slice()
            );
            assert_ne!(plan.fingerprint, empty.fingerprint);
            plan.verify_seal().expect("ignored document remains sealed");
        }
    }

    #[test]
    fn skipping_creation_helpers_does_not_skip_other_document_validation() {
        let mut source = inventory();
        source.documents.push(LegacyBackupDocument {
            kind: LegacyBackupDocumentKind::Settings,
            bytes: Zeroizing::new(b"not JSON".to_vec()),
        });

        assert!(matches!(
            plan_legacy_backup_compatibility(source),
            Err(LegacyBackupCompatibilityError::Configuration(_))
        ));
    }

    #[test]
    fn a_damaged_record_is_cleared_or_left_out_and_the_rest_is_planned() {
        let model = |id: &str, name: &str| {
            serde_json::json!({
                "id": id, "session_id": "s", "character_id": "c", "character_name": name,
                "model_id": "m", "model_name": "m", "provider_id": "openai",
                "provider_label": "OpenAI", "operation_type": "chat", "timestamp": 5,
                "success": true, "metadata": []
            })
        };
        let mut unreadable = model("bad", "Mira");
        unreadable["prompt_tokens"] = serde_json::json!(-1);
        let mut duplicate = model("good", "Mira");
        duplicate["prompt_tokens"] = serde_json::json!(4);
        let mut source = inventory();
        source.documents.push(LegacyBackupDocument {
            kind: LegacyBackupDocumentKind::UsageRecords,
            bytes: Zeroizing::new(
                serde_json::to_vec(&serde_json::json!([
                    unreadable,
                    model("good", "Mira"),
                    duplicate
                ]))
                .expect("usage records"),
            ),
        });
        assert!(plan_legacy_backup_compatibility(source.clone()).is_err());

        let mut reads = 0;
        let plan = plan_legacy_backup_recovering(|| {
            reads += 1;
            Ok::<_, LegacyBackupCompatibilityError>(source.clone())
        })
        .expect("recovered plan");

        assert_eq!(reads, 2);
        plan.verify_seal().expect("recovered plan stays sealed");
        assert_eq!(plan.usage_records().records.len(), 2);
        assert_eq!(
            plan.left_out
                .iter()
                .map(|skip| skip.source_key.as_str())
                .collect::<Vec<_>>(),
            ["usage_records:bad:prompt_tokens", "usage_records:good"]
        );
        assert_eq!(plan.legacy_import_plan().later_skips, plan.left_out);
        assert!(crate::legacy_left_out_warnings(&plan.legacy_import_plan()).is_empty());
    }

    #[test]
    fn non_finite_cost_metadata_does_not_remove_the_charge_or_other_metadata() {
        let mut source = inventory();
        source.documents.push(LegacyBackupDocument {
            kind: LegacyBackupDocumentKind::UsageRecords,
            bytes: Zeroizing::new(
                serde_json::to_vec(&serde_json::json!([{
                    "id": "request", "timestamp": -1, "session_id": "s", "character_id": "c",
                    "character_name": "M".repeat(20_000), "model_id": "m", "model_name": "m",
                    "provider_id": "openai", "provider_label": "OpenAI", "success": true,
                    "prompt_tokens": 42, "total_cost": 0.5, "metadata": [
                        {"key":"api_cost","value":"inf"},
                        {"key":"cost_reasoning","value":"NaN"},
                        {"key":"cached_prompt_tokens","value":"5"}
                    ]
                }]))
                .expect("usage"),
            ),
        });
        let plan = plan_legacy_backup_recovering(|| {
            Ok::<_, LegacyBackupCompatibilityError>(source.clone())
        })
        .expect("recovery");
        plan.verify_seal().expect("sealed");
        let record = &plan.usage_records().records[0];
        assert_eq!(record.timestamp, -1);
        assert_eq!(record.character_name.len(), 16_384);
        assert_eq!(record.prompt_tokens, Some(42));
        assert_eq!(record.metadata.len(), 1);
        assert_eq!(record.metadata["cached_prompt_tokens"], "5");
        assert_eq!(record.total_cost, Some(0.5));
        assert!(plan.left_out.is_empty());
    }

    #[test]
    fn a_damaged_memory_owner_is_left_out_and_the_rest_is_planned() {
        let mut source = inventory();
        source.documents.push(LegacyBackupDocument {
            kind: LegacyBackupDocumentKind::MemoryEmbeddings,
            bytes: Zeroizing::new(
                serde_json::to_vec(&serde_json::json!([{
                    "session_id": "00000000-0000-4000-8000-000000000001",
                    "session_kind": "retired",
                    "memory_embeddings": "[]"
                }]))
                .expect("memory owners"),
            ),
        });
        assert!(plan_legacy_backup_compatibility(source.clone()).is_err());

        let plan = plan_legacy_backup_recovering(|| {
            Ok::<_, LegacyBackupCompatibilityError>(source.clone())
        })
        .expect("recovered plan");

        plan.verify_seal().expect("recovered plan stays sealed");
        assert!(plan.memory_embeddings().owners.is_empty());
        assert_eq!(
            plan.left_out
                .iter()
                .map(|skip| skip.source_key.as_str())
                .collect::<Vec<_>>(),
            ["memory_embeddings:0"]
        );
    }

    #[test]
    fn empty_optional_backup_has_complete_explicit_coverage() {
        let plan = plan_legacy_backup_compatibility(inventory()).expect("compatibility plan");

        assert_eq!(plan.coverage.documents.len(), DOCUMENT_KINDS.len());
        assert_eq!(plan.coverage.present_document_count, 0);
        assert_eq!(plan.coverage.absent_document_count, 26);
        assert_eq!(plan.coverage.media_object_count, 0);
        assert_eq!(plan.coverage.media_byte_count, 0);
        assert!(plan.coverage.documents.iter().all(|item| !item.present));
        assert!(plan.notices.iter().any(|notice| {
            notice.kind == crate::LegacyBackupConversionNoticeKind::Absent
                && notice.document == LegacyBackupDocumentKind::Meta
        }));
    }

    #[test]
    fn every_retained_media_object_changes_the_source_bound_fingerprint() {
        let empty = plan_legacy_backup_compatibility(inventory()).expect("empty plan");
        let mut with_media = inventory();
        with_media.media.push(LegacyBackupMedia::from_bytes(
            LegacyBackupMediaRoot::Attachments,
            vec!["session".into(), "file.bin".into()],
            Zeroizing::new(b"retained attachment".to_vec()),
        ));

        let plan = plan_legacy_backup_compatibility(with_media).expect("media plan");

        assert_ne!(plan.fingerprint, empty.fingerprint);
        assert_eq!(plan.coverage.media_object_count, 1);
        assert_eq!(plan.coverage.media_byte_count, 19);
        assert_eq!(plan.coverage.media[0].relative_segments.len(), 2);
    }

    #[test]
    fn decoded_data_url_images_keep_the_plan_sealed() {
        use base64::Engine as _;
        let mut png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
        png.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0]);
        let mut source = inventory();
        source.documents.push(LegacyBackupDocument {
            kind: LegacyBackupDocumentKind::Lorebooks,
            bytes: Zeroizing::new(
                serde_json::to_vec(&serde_json::json!([{
                    "id": uuid::Uuid::from_u128(1).to_string(),
                    "name": "World",
                    "avatar_path": format!(
                        "data:image/png;base64,{}",
                        base64::engine::general_purpose::STANDARD.encode(&png)
                    ),
                    "created_at": 1,
                    "updated_at": 1
                }]))
                .expect("lorebooks"),
            ),
        });

        let plan = plan_legacy_backup_compatibility(source).expect("compatibility plan");

        assert_eq!(plan.coverage.media_object_count, 0);
        assert_eq!(plan.legacy_import_plan().media.media.len(), 1);
        assert!(
            plan.media(&plan.legacy_import_plan().media.media[0].relative_path)
                .is_some()
        );
        plan.verify_seal()
            .expect("inline media stays outside the sealed coverage");
    }

    #[test]
    fn duplicate_document_and_media_identities_reject_before_planning() {
        let mut duplicate_document = inventory();
        duplicate_document.documents = vec![
            LegacyBackupDocument {
                kind: LegacyBackupDocumentKind::Meta,
                bytes: Zeroizing::new(b"{}".to_vec()),
            },
            LegacyBackupDocument {
                kind: LegacyBackupDocumentKind::Meta,
                bytes: Zeroizing::new(b"{}".to_vec()),
            },
        ];
        assert!(matches!(
            plan_legacy_backup_compatibility(duplicate_document),
            Err(LegacyBackupCompatibilityError::DuplicateInventory)
        ));

        let media = LegacyBackupMedia::from_bytes(
            LegacyBackupMediaRoot::Images,
            vec!["same.png".into()],
            Zeroizing::new(vec![1]),
        );
        let mut duplicate_media = inventory();
        duplicate_media.media = vec![media.clone(), media];
        assert!(matches!(
            plan_legacy_backup_compatibility(duplicate_media),
            Err(LegacyBackupCompatibilityError::DuplicateInventory)
        ));
    }

    #[test]
    fn ignored_archive_warnings_are_bound_to_the_seal() {
        let mut source = inventory();
        let warning = crate::LegacyBackupWarning::UnknownEntry {
            name: "future/data.json".into(),
        };
        source.warnings.push(warning.clone());
        let mut plan = plan_legacy_backup_compatibility(source).expect("plan");
        assert_eq!(plan.warnings(), &[warning]);
        plan.verify_seal().expect("sealed warnings");
        plan.notices
            .retain(|notice| notice.field != "archive:future/data.json");
        assert!(matches!(
            plan.verify_seal(),
            Err(LegacyBackupCompatibilityError::InvalidSeal)
        ));
    }

    #[test]
    fn metadata_is_validated_and_bound_without_becoming_live_state() {
        let mut source = inventory();
        source.documents.push(LegacyBackupDocument {
            kind: LegacyBackupDocumentKind::Meta,
            bytes: Zeroizing::new(br#"[{"key":"schema_version","value":"61"}]"#.to_vec()),
        });

        let plan = plan_legacy_backup_compatibility(source).expect("metadata plan");

        let meta = plan
            .coverage
            .documents
            .iter()
            .find(|item| item.kind == LegacyBackupDocumentKind::Meta)
            .expect("metadata coverage");
        assert!(meta.present);
        assert!(plan.notices.iter().any(|notice| {
            notice.kind == crate::LegacyBackupConversionNoticeKind::Unsupported
                && notice.document == LegacyBackupDocumentKind::Meta
        }));

        let mut duplicate = inventory();
        duplicate.documents.push(LegacyBackupDocument {
            kind: LegacyBackupDocumentKind::Meta,
            bytes: Zeroizing::new(
                br#"[{"key":"same","value":null},{"key":"same","value":"x"}]"#.to_vec(),
            ),
        });
        assert!(matches!(
            plan_legacy_backup_compatibility(duplicate),
            Err(LegacyBackupCompatibilityError::InvalidMeta { .. })
        ));
    }
}
