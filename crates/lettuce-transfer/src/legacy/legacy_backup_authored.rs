use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

use lettuce_characters::{
    CardStyle, CharacterPresentationV1, CharacterProfile, CharacterProvenance, ConversationStarter,
    Crop, GradientSource, GroupMember, GroupProfile, InteractionMode, LifecycleStatus,
    MemoryPolicy, SceneDocumentV1, ScenePart, Selection, SpeakerSelection, StarterMessage,
    StarterRole,
};
use lettuce_context::{LorebookBinding, PromptPurpose};
use lettuce_types::{
    CharacterId, ConversationStarterId, GroupId, LorebookId, ModelProfileId, PersonaId, Revision,
    SceneId, SceneVariantId, StarterMessageId, TimestampMillis,
};
use serde::Deserialize;
use serde_json::Value;

use super::legacy_timestamp::legacy_updated_at;
use crate::{
    BackupLorebookBindings, LegacyBackupConfigurationError, LegacyBackupConfigurationPlan,
    LegacyBackupConversionNotice, LegacyBackupConversionNoticeKind, LegacyBackupDocumentKind,
    LegacyCrop, LegacyImageRecommendation, LegacyKeywordMatchMode, LegacyLorebookCandidate,
    LegacyLorebookDetectionPolicy, LegacyLorebookEntryCandidate, LegacyLorebookPlan,
    LegacyMediaReference, LegacyPersonaCandidate, LegacyPersonaPlan,
};

#[derive(Debug)]
pub struct LegacyBackupAuthoredPlan {
    pub personas: LegacyPersonaPlan,
    pub lorebooks: LegacyLorebookPlan,
    pub characters: Vec<LegacyBackupCharacterCandidate>,
    pub character_lorebooks: Vec<BackupLorebookBindings<CharacterId>>,
    pub persona_lorebooks: Vec<BackupLorebookBindings<PersonaId>>,
    pub groups: Vec<LegacyBackupGroupCandidate>,
    pub group_lorebooks: Vec<BackupLorebookBindings<GroupId>>,
    pub skipped: Vec<crate::LegacyImportSkip>,
    pub notices: Vec<LegacyBackupConversionNotice>,
    pub configuration: LegacyBackupConfigurationPlan,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LegacyBackupCharacterCandidate {
    pub id: CharacterId,
    pub profile: CharacterProfile,
    pub provenance: CharacterProvenance,
    pub defaults: LegacyBackupCharacterDefaults,
    pub presentation: LegacyBackupCharacterPresentation,
    pub media: LegacyBackupCharacterMedia,
    pub image_recommendation: Option<LegacyImageRecommendation>,
    pub active_lorebook_ids: Vec<LorebookId>,
    pub scenes: Vec<LegacyBackupSceneCandidate>,
    pub starters: Vec<LegacyBackupStarterCandidate>,
    pub created_at: TimestampMillis,
    pub updated_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LegacyBackupCharacterDefaults {
    pub interaction_mode: InteractionMode,
    pub memory_policy: MemoryPolicy,
    pub model_profile_id: Option<ModelProfileId>,
    pub default_scene_id: Option<SceneId>,
    pub default_starter_source_id: Option<String>,
    pub direct_prompt_source_id: Option<String>,
    pub group_conversation_prompt_source_id: Option<String>,
    pub group_roleplay_prompt_source_id: Option<String>,
    pub system_prompt: Option<String>,
    pub companion_soul: Option<lettuce_companions::CompanionSoulConfig>,
    /// Legacy `memory.sharedAcrossSessions`; the import hands a sharing companion's chats its pool memory.
    pub companion_shares_memory: bool,
    pub companion_prompt_source_id: Option<String>,
    pub voice: Option<lettuce_characters::VoicePreference>,
    pub voice_autoplay: bool,
    pub time_awareness: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LegacyBackupCharacterPresentation {
    pub card_style: CardStyle,
    pub avatar_crop: Option<Crop>,
    pub banner_crop: Option<Crop>,
    pub disable_gradient: bool,
    pub gradient_source: GradientSource,
    pub custom_gradient_enabled: bool,
    pub custom_gradient_colors: Vec<String>,
    pub primary_text_color: Option<String>,
    pub secondary_text_color: Option<String>,
    pub chat_appearance: lettuce_characters::ChatAppearanceV1,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LegacyBackupCharacterMedia {
    pub banner: Option<LegacyMediaReference>,
    pub avatar: Option<LegacyMediaReference>,
    pub background: Option<LegacyMediaReference>,
    pub design_references: Vec<LegacyMediaReference>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyBackupSceneCandidate {
    pub id: SceneId,
    pub ordinal: u32,
    pub content: SceneDocumentV1,
    pub direction: Option<String>,
    pub background: Option<LegacyMediaReference>,
    pub selected_variant_id: Option<SceneVariantId>,
    pub variants: Vec<LegacyBackupSceneVariantCandidate>,
    pub created_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyBackupSceneVariantCandidate {
    pub id: SceneVariantId,
    pub ordinal: u32,
    pub content: SceneDocumentV1,
    pub direction: Option<String>,
    pub created_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyBackupStarterCandidate {
    pub id: ConversationStarterId,
    pub source_id: String,
    pub name: String,
    pub ordinal: u32,
    pub messages: Vec<StarterMessage>,
    pub scene_id: Option<SceneId>,
    pub prompt_source_id: Option<String>,
    pub lorebook_ids: Option<Vec<LorebookId>>,
    pub created_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LegacyBackupGroupCandidate {
    pub id: GroupId,
    pub status: LifecycleStatus,
    pub name: String,
    pub persona: Selection<PersonaId>,
    pub speaker_selection: SpeakerSelection,
    pub memory_policy: MemoryPolicy,
    pub disable_character_lorebooks: bool,
    pub group_conversation_prompt_source_id: Option<String>,
    pub group_roleplay_prompt_source_id: Option<String>,
    pub chat_appearance: lettuce_characters::ChatAppearanceV1,
    pub members: Vec<GroupMember>,
    pub starting_scene: Option<LegacyBackupSceneCandidate>,
    pub background: Option<LegacyMediaReference>,
    pub lorebook_ids: Vec<LorebookId>,
    pub created_at: TimestampMillis,
    pub updated_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LegacyBackupAuthoredError {
    #[error("legacy backup authored document is malformed")]
    Malformed {
        document: LegacyBackupDocumentKind,
        field: String,
    },
    #[error("legacy backup authored document exceeds its record limit")]
    LimitExceeded { document: LegacyBackupDocumentKind },
    #[error("legacy backup authored graph contains an orphaned ownership link")]
    Orphan {
        document: LegacyBackupDocumentKind,
        field: String,
    },
}

#[derive(Deserialize)]
struct PersonaRow {
    id: String,
    title: String,
    description: String,
    nickname: Option<String>,
    avatar_path: Option<String>,
    avatar_crop_x: Option<f64>,
    avatar_crop_y: Option<f64>,
    avatar_crop_scale: Option<f64>,
    design_description: Option<String>,
    design_reference_image_ids: Option<String>,
    lora_name: Option<String>,
    lora_strength: Option<f64>,
    #[serde(default = "empty_json_array")]
    active_lorebook_ids: String,
    #[serde(default, deserialize_with = "nullable_bool")]
    is_default: bool,
    created_at: i64,
    updated_at: i64,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
pub(crate) struct LorebookRow {
    id: String,
    name: String,
    avatar_path: Option<String>,
    #[serde(default = "default_detection_policy")]
    keyword_detection_mode: String,
    #[serde(default)]
    entries: Vec<LorebookEntryRow>,
    created_at: i64,
    updated_at: i64,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct LorebookEntryRow {
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default = "default_true", deserialize_with = "nullable_true")]
    enabled: bool,
    #[serde(default, deserialize_with = "nullable_bool")]
    always_active: bool,
    #[serde(default = "empty_json_array")]
    keywords: String,
    #[serde(default = "empty_json_array")]
    secondary_keywords: String,
    #[serde(default = "default_secondary_logic")]
    secondary_logic: String,
    #[serde(default, deserialize_with = "nullable_bool")]
    case_sensitive: bool,
    #[serde(default = "default_keyword_match")]
    keyword_match_mode: String,
    content: String,
    #[serde(default)]
    priority: i32,
    #[serde(default)]
    display_order: i32,
    created_at: i64,
    updated_at: i64,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
pub(crate) struct CharacterRow {
    id: String,
    name: String,
    avatar_path: Option<String>,
    avatar_crop_x: Option<f64>,
    avatar_crop_y: Option<f64>,
    avatar_crop_scale: Option<f64>,
    banner_crop_x: Option<f64>,
    banner_crop_y: Option<f64>,
    banner_crop_scale: Option<f64>,
    #[serde(default = "default_card_style")]
    card_type: String,
    design_description: Option<String>,
    design_reference_image_ids: Option<String>,
    lora_name: Option<String>,
    lora_strength: Option<f64>,
    background_image_path: Option<String>,
    description: Option<String>,
    definition: Option<String>,
    nickname: Option<String>,
    scenario: Option<String>,
    creator_notes: Option<String>,
    creator: Option<String>,
    creator_notes_multilingual: Option<String>,
    source: Option<String>,
    tags: Option<String>,
    default_scene_id: Option<String>,
    default_model_id: Option<String>,
    #[serde(default = "default_mode")]
    mode: String,
    companion: Option<Value>,
    #[serde(default = "default_memory")]
    memory_type: String,
    #[serde(default = "empty_json_array")]
    active_lorebook_ids: String,
    prompt_template_id: Option<String>,
    group_chat_prompt_template_id: Option<String>,
    group_chat_roleplay_prompt_template_id: Option<String>,
    system_prompt: Option<String>,
    voice_config: Option<String>,
    #[serde(default, deserialize_with = "bool_or_integer")]
    voice_autoplay: bool,
    #[serde(default, deserialize_with = "nullable_bool")]
    disable_avatar_gradient: bool,
    #[serde(default = "default_gradient_source")]
    avatar_gradient_source: String,
    #[serde(default, deserialize_with = "nullable_bool")]
    custom_gradient_enabled: bool,
    custom_gradient_colors: Option<String>,
    custom_text_color: Option<String>,
    custom_text_secondary: Option<String>,
    chat_appearance: Option<String>,
    default_chat_template_id: Option<String>,
    #[serde(default)]
    scenes: Vec<SceneRow>,
    created_at: i64,
    updated_at: i64,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct SceneRow {
    id: String,
    content: String,
    direction: Option<String>,
    background_image_path: Option<String>,
    created_at: i64,
    selected_variant_id: Option<String>,
    #[serde(default)]
    variants: Vec<SceneVariantRow>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct SceneVariantRow {
    id: String,
    content: String,
    direction: Option<String>,
    created_at: i64,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct CharacterLorebookRow {
    character_id: String,
    lorebook_id: String,
    #[serde(default = "default_true", deserialize_with = "nullable_true")]
    enabled: bool,
    #[serde(default)]
    display_order: i64,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct GroupRow {
    id: String,
    name: String,
    #[serde(default = "empty_json_array")]
    character_ids: String,
    #[serde(default = "empty_json_array")]
    muted_character_ids: String,
    persona_id: Option<String>,
    created_at: i64,
    updated_at: i64,
    #[serde(default, deserialize_with = "nullable_bool")]
    archived: bool,
    #[serde(default = "default_chat_type")]
    chat_type: String,
    starting_scene: Option<String>,
    background_image_path: Option<String>,
    #[serde(default = "empty_json_array")]
    lorebook_ids: String,
    #[serde(default, deserialize_with = "nullable_bool")]
    disable_character_lorebooks: bool,
    chat_appearance: Option<String>,
    #[serde(default = "default_speaker_selection")]
    speaker_selection_method: String,
    #[serde(default = "default_memory")]
    memory_type: String,
    character_model_overrides: Option<String>,
    group_chat_prompt_template_id: Option<String>,
    group_chat_roleplay_prompt_template_id: Option<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

/// A legacy group session saved before sessions linked a reusable group. The
/// legacy v42 migration created a group from such a session under the session
/// id and linked it; a backup or database that skipped that migration gets the
/// same group here.
#[derive(Deserialize)]
struct UnlinkedGroupSessionRow {
    id: String,
    group_character_id: Option<String>,
    name: String,
    #[serde(default = "empty_json_array")]
    character_ids: String,
    #[serde(default = "empty_json_array")]
    muted_character_ids: String,
    persona_id: Option<String>,
    created_at: i64,
    updated_at: i64,
    #[serde(default, deserialize_with = "nullable_bool")]
    archived: bool,
    #[serde(default = "default_chat_type")]
    chat_type: String,
    starting_scene: Option<String>,
    background_image_path: Option<String>,
    #[serde(default = "empty_json_array")]
    lorebook_ids: String,
    #[serde(default, deserialize_with = "nullable_bool")]
    disable_character_lorebooks: bool,
    speaker_selection_method: Option<String>,
    memory_type: Option<String>,
    character_model_overrides: Option<String>,
    group_chat_prompt_template_id: Option<String>,
    group_chat_roleplay_prompt_template_id: Option<String>,
}

impl UnlinkedGroupSessionRow {
    fn into_group_row(self) -> GroupRow {
        GroupRow {
            id: self.group_character_id.unwrap_or(self.id),
            name: self.name,
            character_ids: self.character_ids,
            muted_character_ids: self.muted_character_ids,
            persona_id: self.persona_id,
            created_at: self.created_at,
            updated_at: self.updated_at,
            archived: self.archived,
            chat_type: self.chat_type,
            starting_scene: self.starting_scene,
            background_image_path: self.background_image_path,
            lorebook_ids: self.lorebook_ids,
            disable_character_lorebooks: self.disable_character_lorebooks,
            chat_appearance: None,
            speaker_selection_method: self
                .speaker_selection_method
                .unwrap_or_else(default_speaker_selection),
            memory_type: self.memory_type.unwrap_or_else(default_memory),
            character_model_overrides: self.character_model_overrides,
            group_chat_prompt_template_id: self.group_chat_prompt_template_id,
            group_chat_roleplay_prompt_template_id: self.group_chat_roleplay_prompt_template_id,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Deserialize)]
struct GroupStartingSceneRow {
    id: String,
    content: String,
    direction: Option<String>,
    #[serde(alias = "backgroundImagePath")]
    background_image_path: Option<String>,
    #[serde(alias = "createdAt")]
    created_at: i64,
    #[serde(alias = "selectedVariantId")]
    selected_variant_id: Option<String>,
    #[serde(default)]
    variants: Vec<GroupSceneVariantRow>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct GroupSceneVariantRow {
    id: String,
    content: String,
    direction: Option<String>,
    #[serde(alias = "createdAt")]
    created_at: i64,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

pub fn plan_legacy_backup_authored(
    mut configuration: LegacyBackupConfigurationPlan,
) -> Result<LegacyBackupAuthoredPlan, LegacyBackupAuthoredError> {
    let persona_rows: Vec<PersonaRow> =
        document_rows(&configuration, LegacyBackupDocumentKind::Personas)?;
    let lorebook_rows: Vec<LorebookRow> =
        document_rows(&configuration, LegacyBackupDocumentKind::Lorebooks)?;
    let character_rows: Vec<CharacterRow> =
        document_rows(&configuration, LegacyBackupDocumentKind::Characters)?;
    let mut group_rows: Vec<GroupRow> =
        document_rows(&configuration, LegacyBackupDocumentKind::GroupCharacters)?;
    let unlinked_sessions: Vec<UnlinkedGroupSessionRow> =
        document_rows(&configuration, LegacyBackupDocumentKind::GroupSessions)?;
    let mut known_groups = group_rows
        .iter()
        .map(|row| row.id.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    group_rows.extend(
        unlinked_sessions
            .into_iter()
            .map(UnlinkedGroupSessionRow::into_group_row)
            .filter(|group| known_groups.insert(group.id.to_ascii_lowercase())),
    );
    let explicit_binding_rows: Option<Vec<CharacterLorebookRow>> =
        optional_rows(&configuration, LegacyBackupDocumentKind::CharacterLorebooks)?;
    for kind in [
        LegacyBackupDocumentKind::Personas,
        LegacyBackupDocumentKind::Lorebooks,
        LegacyBackupDocumentKind::Characters,
        LegacyBackupDocumentKind::GroupCharacters,
    ] {
        if !configuration
            .source
            .documents
            .iter()
            .any(|document| document.kind == kind)
        {
            configuration
                .notices
                .push(notice(LegacyBackupConversionNoticeKind::Absent, kind, "$"));
        }
    }

    let mut personas = map_personas(persona_rows, &mut configuration.notices)?;
    let mut lorebooks = map_lorebooks(lorebook_rows, &mut configuration.notices)?;
    crate::reconcile_legacy_lorebook_keywords(&mut lorebooks);
    let lorebook_ids = lorebooks
        .lorebooks
        .iter()
        .map(|book| book.id)
        .collect::<BTreeSet<_>>();
    crate::reconcile_legacy_persona_lorebooks(&mut personas, &lorebooks);
    let persona_lorebooks = map_persona_bindings(&personas);
    let mut skipped = Vec::new();
    let json_context = crate::legacy::legacy_backup_json_values::LegacyJsonContext::new(
        &configuration,
        &mut skipped,
    );
    let characters = map_characters(
        &configuration.provider_models,
        &configuration.prompts,
        &configuration.chat_templates,
        character_rows,
        &lorebook_ids,
        &json_context,
        &mut skipped,
        &mut configuration.notices,
    )?;
    let character_lorebooks = map_character_bindings(
        &characters,
        &lorebook_ids,
        explicit_binding_rows,
        &mut skipped,
        &mut configuration.notices,
    )?;
    validate_starter_owners(&characters, &configuration.chat_templates)?;
    let (groups, group_skips) = map_groups(
        &characters,
        &personas,
        &lorebook_ids,
        &configuration.provider_models,
        &configuration.prompts,
        group_rows,
        &json_context,
        &mut configuration.notices,
    )?;
    skipped.extend(group_skips);
    let group_lorebooks = map_group_bindings(&groups);
    configuration.notices.sort();
    configuration.notices.dedup();
    skipped.sort();
    skipped.dedup();
    Ok(LegacyBackupAuthoredPlan {
        personas,
        lorebooks,
        characters,
        character_lorebooks,
        persona_lorebooks,
        groups,
        group_lorebooks,
        skipped,
        notices: configuration.notices.clone(),
        configuration,
    })
}

fn map_personas(
    rows: Vec<PersonaRow>,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) -> Result<LegacyPersonaPlan, LegacyBackupAuthoredError> {
    let mut skipped = Vec::new();
    let mut personas = Vec::with_capacity(rows.len());
    let mut ids = BTreeSet::new();
    let default_source_id = rows
        .iter()
        .filter(|row| row.is_default)
        .min_by_key(|row| (row.created_at, &row.id))
        .map(|row| row.id.clone());
    let mut default_persona_id = None;
    for mut row in rows {
        report_extra(LegacyBackupDocumentKind::Personas, &row.extra, notices);
        let id: PersonaId = parse_id(&row.id, LegacyBackupDocumentKind::Personas, "id")?;
        require_unique(&mut ids, id, LegacyBackupDocumentKind::Personas, "id")?;
        require_nonblank(&row.title, LegacyBackupDocumentKind::Personas, "title")?;
        if crate::shorten_label(&mut row.title) {
            skipped.push(crate::legacy_value_skip(
                "personas.title",
                &row.id,
                crate::LegacyImportSkipReason::MalformedLegacyValue,
            ));
        }
        if row.nickname.as_mut().is_some_and(crate::shorten_label) {
            skipped.push(crate::legacy_value_skip(
                "personas.nickname",
                &row.id,
                crate::LegacyImportSkipReason::MalformedLegacyValue,
            ));
        }
        row.updated_at = legacy_updated_at(
            row.created_at,
            row.updated_at,
            LegacyBackupDocumentKind::Personas,
            notices,
        );
        if row.is_default && default_source_id.as_ref() != Some(&row.id) {
            skipped.push(crate::legacy_value_skip(
                "personas.is_default",
                &row.id,
                crate::LegacyImportSkipReason::MalformedLegacyValue,
            ));
        } else if row.is_default {
            default_persona_id = Some(id);
        }
        let persona_key = id.to_string();
        let design_references = if row
            .design_reference_image_ids
            .as_deref()
            .is_some_and(|value| serde_json::from_str::<Vec<String>>(value).is_err())
        {
            skipped.push(crate::legacy_value_skip(
                "personas.design_reference_image_ids",
                &persona_key,
                crate::LegacyImportSkipReason::MalformedLegacyValue,
            ));
            Vec::new()
        } else {
            media_list(
                row.design_reference_image_ids,
                LegacyBackupDocumentKind::Personas,
                "design_reference_image_ids",
            )?
        };
        let active_lorebook_ids =
            match serde_json::from_str::<Vec<String>>(&row.active_lorebook_ids) {
                Ok(values) => values
                    .into_iter()
                    .filter_map(|value| match LorebookId::from_str(&value) {
                        Ok(lorebook_id) => Some(lorebook_id),
                        Err(_) => {
                            skipped.push(crate::LegacyImportSkip {
                                kind: crate::LegacyImportSkipKind::PersonaLorebookBinding,
                                source_key: format!("{persona_key}:{value}"),
                                reason: crate::LegacyImportSkipReason::MissingLorebook,
                            });
                            None
                        }
                    })
                    .collect(),
                Err(_) => {
                    skipped.push(crate::legacy_value_skip(
                        "personas.active_lorebook_ids",
                        &persona_key,
                        crate::LegacyImportSkipReason::MalformedLegacyValue,
                    ));
                    Vec::new()
                }
            };
        personas.push(LegacyPersonaCandidate {
            id,
            title: row.title,
            description: row.description,
            nickname: normalize(row.nickname),
            avatar: media(
                row.avatar_path,
                LegacyBackupDocumentKind::Personas,
                "avatar_path",
            )?,
            avatar_crop: legacy_crop(
                row.avatar_crop_x,
                row.avatar_crop_y,
                row.avatar_crop_scale,
                LegacyBackupDocumentKind::Personas,
            )?,
            design_description: normalize(row.design_description),
            design_references,
            image_recommendation: recommendation(
                row.lora_name,
                row.lora_strength,
                LegacyBackupDocumentKind::Personas,
            )?,
            active_lorebook_ids,
            created_at: TimestampMillis::new(row.created_at),
            updated_at: TimestampMillis::new(row.updated_at),
        });
    }
    skipped.sort();
    skipped.dedup();
    Ok(LegacyPersonaPlan {
        skipped,
        personas,
        default_persona_id,
    })
}

pub(crate) fn map_lorebooks(
    rows: Vec<LorebookRow>,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) -> Result<LegacyLorebookPlan, LegacyBackupAuthoredError> {
    let mut skipped = Vec::new();
    let mut books = Vec::with_capacity(rows.len());
    let mut book_ids = BTreeSet::new();
    for mut row in rows {
        report_extra(LegacyBackupDocumentKind::Lorebooks, &row.extra, notices);
        let id: LorebookId = parse_id(&row.id, LegacyBackupDocumentKind::Lorebooks, "id")?;
        require_unique(&mut book_ids, id, LegacyBackupDocumentKind::Lorebooks, "id")?;
        require_nonblank(&row.name, LegacyBackupDocumentKind::Lorebooks, "name")?;
        if crate::shorten_label(&mut row.name) {
            skipped.push(crate::legacy_value_skip(
                "lorebooks.name",
                &row.id,
                crate::LegacyImportSkipReason::MalformedLegacyValue,
            ));
        }
        row.updated_at = legacy_updated_at(
            row.created_at,
            row.updated_at,
            LegacyBackupDocumentKind::Lorebooks,
            notices,
        );
        let detection_policy = match row.keyword_detection_mode.as_str() {
            "recent_message_window" => LegacyLorebookDetectionPolicy::RecentMessageWindow,
            "latest_user_message" => LegacyLorebookDetectionPolicy::LatestUserMessage,
            _ => {
                skipped.push(crate::legacy_value_skip(
                    "lorebooks.keyword_detection_mode",
                    &id.to_string(),
                    crate::LegacyImportSkipReason::UnknownLegacyValue,
                ));
                LegacyLorebookDetectionPolicy::RecentMessageWindow
            }
        };
        let mut entry_ids = BTreeSet::new();
        let mut entries = Vec::with_capacity(row.entries.len());
        for mut entry in row.entries {
            report_extra(LegacyBackupDocumentKind::Lorebooks, &entry.extra, notices);
            let entry_id: lettuce_types::LorebookEntryId =
                parse_id(&entry.id, LegacyBackupDocumentKind::Lorebooks, "entries.id")?;
            require_unique(
                &mut entry_ids,
                entry_id,
                LegacyBackupDocumentKind::Lorebooks,
                "entries.id",
            )?;
            entry.updated_at = legacy_updated_at(
                entry.created_at,
                entry.updated_at,
                LegacyBackupDocumentKind::Lorebooks,
                notices,
            );
            let keywords =
                serde_json::from_str::<Vec<String>>(&entry.keywords).unwrap_or_else(|_| {
                    skipped.push(crate::legacy_value_skip(
                        "lorebook_entries.keywords",
                        &entry_id.to_string(),
                        crate::LegacyImportSkipReason::MalformedLegacyValue,
                    ));
                    Vec::new()
                });
            let secondary_keywords = serde_json::from_str::<Vec<String>>(&entry.secondary_keywords)
                .unwrap_or_else(|_| {
                    skipped.push(crate::legacy_value_skip(
                        "lorebook_entries.secondary_keywords",
                        &entry_id.to_string(),
                        crate::LegacyImportSkipReason::MalformedLegacyValue,
                    ));
                    Vec::new()
                });
            let secondary_logic = match entry.secondary_logic.as_str() {
                "and_any" => lettuce_context::SecondaryKeywordLogic::AndAny,
                "not_all" => lettuce_context::SecondaryKeywordLogic::NotAll,
                "not_any" => lettuce_context::SecondaryKeywordLogic::NotAny,
                "and_all" => lettuce_context::SecondaryKeywordLogic::AndAll,
                _ => {
                    skipped.push(crate::legacy_value_skip(
                        "lorebook_entries.secondary_logic",
                        &entry_id.to_string(),
                        crate::LegacyImportSkipReason::UnknownLegacyValue,
                    ));
                    lettuce_context::SecondaryKeywordLogic::AndAny
                }
            };
            let match_mode = match entry.keyword_match_mode.as_str() {
                "literal" => LegacyKeywordMatchMode::Literal,
                "regex" => LegacyKeywordMatchMode::Regex,
                _ => {
                    skipped.push(crate::legacy_value_skip(
                        "lorebook_entries.keyword_match_mode",
                        &entry_id.to_string(),
                        crate::LegacyImportSkipReason::UnknownLegacyValue,
                    ));
                    LegacyKeywordMatchMode::Literal
                }
            };
            entries.push(LegacyLorebookEntryCandidate {
                id: entry_id,
                title: entry.title,
                enabled: entry.enabled,
                always_active: entry.always_active,
                keywords,
                secondary_keywords,
                secondary_logic,
                case_sensitive: entry.case_sensitive,
                match_mode,
                content: entry.content,
                priority: entry.priority,
                display_order: entry.display_order,
                created_at: TimestampMillis::new(entry.created_at),
                updated_at: TimestampMillis::new(entry.updated_at),
            });
        }
        entries.sort_by_key(|entry| (entry.display_order, entry.created_at, entry.id));
        books.push(LegacyLorebookCandidate {
            id,
            name: row.name,
            avatar: media(
                row.avatar_path,
                LegacyBackupDocumentKind::Lorebooks,
                "avatar_path",
            )?,
            detection_policy,
            entries,
            created_at: TimestampMillis::new(row.created_at),
            updated_at: TimestampMillis::new(row.updated_at),
        });
    }
    skipped.sort();
    Ok(LegacyLorebookPlan {
        lorebooks: books,
        skipped,
    })
}

#[allow(clippy::too_many_arguments)]
fn map_characters(
    provider_models: &crate::LegacyProviderModelPlan,
    prompts: &crate::LegacyPromptPlan,
    chat_templates: &[crate::LegacyBackupChatTemplateCandidate],
    rows: Vec<CharacterRow>,
    lorebook_ids: &BTreeSet<LorebookId>,
    json_context: &crate::legacy::legacy_backup_json_values::LegacyJsonContext,
    skipped: &mut Vec<crate::LegacyImportSkip>,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) -> Result<Vec<LegacyBackupCharacterCandidate>, LegacyBackupAuthoredError> {
    let references = CharacterRowReferences {
        model_ids: provider_models
            .model_profiles
            .iter()
            .map(|model| model.id)
            .collect(),
        chat_model_ids: chat_model_ids(provider_models),
        prompt_purposes: prompt_purposes(prompts),
        chat_templates,
        lorebook_ids,
        json_context,
    };
    let mut ids = BTreeSet::new();
    let mut characters = Vec::with_capacity(rows.len());
    for row in rows {
        characters.push(map_character_row(
            row,
            &references,
            &mut ids,
            skipped,
            notices,
        )?);
    }
    Ok(characters)
}

/// What a character row's references resolve against.
pub(crate) struct CharacterRowReferences<'a> {
    pub(crate) model_ids: BTreeSet<ModelProfileId>,
    pub(crate) chat_model_ids: BTreeSet<ModelProfileId>,
    pub(crate) prompt_purposes: BTreeMap<&'a str, PromptPurpose>,
    pub(crate) chat_templates: &'a [crate::LegacyBackupChatTemplateCandidate],
    pub(crate) lorebook_ids: &'a BTreeSet<LorebookId>,
    pub(crate) json_context: &'a crate::legacy::legacy_backup_json_values::LegacyJsonContext,
}

pub(crate) fn map_character_row(
    mut row: CharacterRow,
    references: &CharacterRowReferences<'_>,
    ids: &mut BTreeSet<CharacterId>,
    skipped: &mut Vec<crate::LegacyImportSkip>,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) -> Result<LegacyBackupCharacterCandidate, LegacyBackupAuthoredError> {
    let CharacterRowReferences {
        model_ids,
        chat_model_ids,
        prompt_purposes,
        chat_templates,
        lorebook_ids,
        json_context,
    } = references;
    report_extra(LegacyBackupDocumentKind::Characters, &row.extra, notices);
    let id: CharacterId = parse_id(&row.id, LegacyBackupDocumentKind::Characters, "id")?;
    require_unique(ids, id, LegacyBackupDocumentKind::Characters, "id")?;
    require_nonblank(&row.name, LegacyBackupDocumentKind::Characters, "name")?;
    if crate::shorten_label(&mut row.name) {
        skipped.push(crate::legacy_value_skip(
            "characters.name",
            &row.id,
            crate::LegacyImportSkipReason::MalformedLegacyValue,
        ));
    }
    if row.nickname.as_mut().is_some_and(crate::shorten_label) {
        skipped.push(crate::legacy_value_skip(
            "characters.nickname",
            &row.id,
            crate::LegacyImportSkipReason::MalformedLegacyValue,
        ));
    }
    row.updated_at = legacy_updated_at(
        row.created_at,
        row.updated_at,
        LegacyBackupDocumentKind::Characters,
        notices,
    );
    let profile = CharacterProfile {
        name: row.name,
        nickname: normalize(row.nickname),
        description: normalize(row.description.clone()),
        definition: normalize(row.definition.or(row.description)),
        design_description: normalize(row.design_description),
        scenario: normalize(row.scenario),
    };
    profile
        .validate()
        .map_err(|_| malformed(LegacyBackupDocumentKind::Characters, "profile"))?;
    let provenance = CharacterProvenance {
        creator: normalize(row.creator),
        creator_notes: normalize(row.creator_notes),
        localized_creator_notes: parse_string_map(
            row.creator_notes_multilingual,
            "creator_notes_multilingual",
        )?,
        sources: parse_string_vec(row.source, "source")?,
        tags: parse_string_vec(row.tags, "tags")?,
    };
    provenance
        .validate()
        .map_err(|_| malformed(LegacyBackupDocumentKind::Characters, "provenance"))?;
    let character_key = id.to_string();
    let reference = |kind, field: &str, reason| crate::LegacyImportSkip {
        kind,
        source_key: format!("characters.{field}:{character_key}"),
        reason,
    };
    let scenes = map_scenes(row.scenes, skipped, notices)?;
    let scene_ids = scenes.iter().map(|scene| scene.id).collect::<BTreeSet<_>>();
    let mut default_scene_id = optional_id(
        row.default_scene_id,
        LegacyBackupDocumentKind::Characters,
        "default_scene_id",
    )?;
    if default_scene_id
        .take_if(|scene| !scene_ids.contains(scene))
        .is_some()
    {
        skipped.push(reference(
            crate::LegacyImportSkipKind::SceneReference,
            "default_scene_id",
            crate::LegacyImportSkipReason::MissingScene,
        ));
    }
    let mut model_profile_id = normalize(row.default_model_id).map(|source_id| {
        crate::legacy::legacy_backup_configuration::canonical_model_id(
            &source_id,
            notices,
            "characters.default_model_id",
        )
    });
    if model_profile_id
        .take_if(|model| !model_ids.contains(model))
        .is_some()
    {
        skipped.push(reference(
            crate::LegacyImportSkipKind::ModelReference,
            "default_model_id",
            crate::LegacyImportSkipReason::MissingModelProfile,
        ));
    }
    if model_profile_id
        .take_if(|model| !chat_model_ids.contains(model))
        .is_some()
    {
        skipped.push(reference(
            crate::LegacyImportSkipKind::ModelReference,
            "default_model_id",
            crate::LegacyImportSkipReason::IncompatibleReference,
        ));
    }
    let mut direct_prompt_source_id = normalize(row.prompt_template_id);
    let mut group_conversation_prompt_source_id = normalize(row.group_chat_prompt_template_id);
    let mut group_roleplay_prompt_source_id = normalize(row.group_chat_roleplay_prompt_template_id);
    for (field, prompt, purpose) in [
        (
            "prompt_template_id",
            &mut direct_prompt_source_id,
            PromptPurpose::DirectChat,
        ),
        (
            "group_chat_prompt_template_id",
            &mut group_conversation_prompt_source_id,
            PromptPurpose::GroupChatRoleplay,
        ),
        (
            "group_chat_roleplay_prompt_template_id",
            &mut group_roleplay_prompt_source_id,
            PromptPurpose::GroupChatRoleplay,
        ),
    ] {
        if let Some(reason) = prompt_reference_issue(prompt, purpose, prompt_purposes) {
            skipped.push(reference(
                crate::LegacyImportSkipKind::PromptReference,
                field,
                reason,
            ));
        }
    }
    let active_lorebooks = match serde_json::from_str::<Vec<String>>(&row.active_lorebook_ids) {
        Ok(values) => {
            let mut seen = BTreeSet::new();
            values
                .into_iter()
                .filter_map(|value| {
                    match LorebookId::from_str(&value)
                        .ok()
                        .filter(|lorebook| lorebook_ids.contains(lorebook))
                    {
                        Some(lorebook) => seen.insert(lorebook).then_some(lorebook),
                        None => {
                            skipped.push(crate::LegacyImportSkip {
                                kind: crate::LegacyImportSkipKind::LorebookReference,
                                source_key: format!(
                                    "characters.active_lorebook_ids:{character_key}:{value}"
                                ),
                                reason: crate::LegacyImportSkipReason::MissingLorebook,
                            });
                            None
                        }
                    }
                })
                .collect::<Vec<_>>()
        }
        Err(_) => {
            skipped.push(crate::legacy_value_skip(
                "characters.active_lorebook_ids",
                &character_key,
                crate::LegacyImportSkipReason::MalformedLegacyValue,
            ));
            Vec::new()
        }
    };
    let mut starters = map_starters(chat_templates, id, &scene_ids, lorebook_ids)?;
    let mut default_starter_source_id = normalize(row.default_chat_template_id);
    if default_starter_source_id
        .take_if(|default| !starters.iter().any(|starter| &starter.source_id == default))
        .is_some()
    {
        skipped.push(reference(
            crate::LegacyImportSkipKind::ChatTemplateReference,
            "default_chat_template_id",
            crate::LegacyImportSkipReason::MissingChatTemplate,
        ));
    }
    let companion = crate::legacy::legacy_backup_json_values::legacy_companion(
        row.companion,
        &character_key,
        row.mode == "companion",
        TimestampMillis::new(row.created_at),
        skipped,
    );
    let mut companion_prompt_source_id = companion.prompt_source_id;
    if let Some(reason) = prompt_reference_issue(
        &mut companion_prompt_source_id,
        PromptPurpose::CompanionChat,
        prompt_purposes,
    ) {
        skipped.push(reference(
            crate::LegacyImportSkipKind::PromptReference,
            "companion.prompting.promptTemplateId",
            reason,
        ));
    }
    let starter_purpose = if companion.soul.is_some() {
        PromptPurpose::CompanionChat
    } else {
        PromptPurpose::DirectChat
    };
    for starter in &mut starters {
        if prompt_reference_issue(
            &mut starter.prompt_source_id,
            starter_purpose,
            prompt_purposes,
        ) == Some(crate::LegacyImportSkipReason::IncompatibleReference)
        {
            skipped.push(crate::LegacyImportSkip {
                kind: crate::LegacyImportSkipKind::PromptReference,
                source_key: format!("chat_templates.prompt_template_id:{}", starter.source_id),
                reason: crate::LegacyImportSkipReason::IncompatibleReference,
            });
        }
    }
    let defaults = LegacyBackupCharacterDefaults {
        interaction_mode: match row.mode.as_str() {
            "roleplay" => InteractionMode::Roleplay,
            "companion" => InteractionMode::Companion,
            _ => return Err(malformed(LegacyBackupDocumentKind::Characters, "mode")),
        },
        memory_policy: match row.memory_type.as_str() {
            "manual" => MemoryPolicy::Manual,
            "dynamic" => MemoryPolicy::Dynamic,
            _ => {
                return Err(malformed(
                    LegacyBackupDocumentKind::Characters,
                    "memory_type",
                ));
            }
        },
        model_profile_id,
        default_scene_id,
        default_starter_source_id,
        direct_prompt_source_id,
        group_conversation_prompt_source_id,
        group_roleplay_prompt_source_id,
        system_prompt: normalize(row.system_prompt),
        companion_soul: companion.soul,
        companion_shares_memory: companion.shares_memory,
        time_awareness: companion.time_awareness,
        companion_prompt_source_id,
        voice: crate::legacy::legacy_backup_json_values::legacy_voice(
            row.voice_config,
            &character_key,
            json_context,
            skipped,
        ),
        voice_autoplay: row.voice_autoplay,
    };
    let presentation = LegacyBackupCharacterPresentation {
        card_style: match row.card_type.as_str() {
            "circle" => CardStyle::Circle,
            "banner" => CardStyle::Banner,
            _ => return Err(malformed(LegacyBackupDocumentKind::Characters, "card_type")),
        },
        avatar_crop: crop(row.avatar_crop_x, row.avatar_crop_y, row.avatar_crop_scale)?,
        banner_crop: crop(row.banner_crop_x, row.banner_crop_y, row.banner_crop_scale)?,
        disable_gradient: row.disable_avatar_gradient,
        gradient_source: match row.avatar_gradient_source.as_str() {
            "base" => GradientSource::Base,
            "round" => GradientSource::Round,
            _ => {
                return Err(malformed(
                    LegacyBackupDocumentKind::Characters,
                    "avatar_gradient_source",
                ));
            }
        },
        custom_gradient_enabled: row.custom_gradient_enabled,
        custom_gradient_colors: parse_string_vec(
            row.custom_gradient_colors,
            "custom_gradient_colors",
        )?,
        primary_text_color: normalize(row.custom_text_color),
        secondary_text_color: normalize(row.custom_text_secondary),
        chat_appearance: crate::legacy::legacy_backup_json_values::legacy_chat_appearance(
            row.chat_appearance.as_deref(),
            "characters.chat_appearance",
            &character_key,
            json_context,
            skipped,
        ),
    };
    validate_presentation(&presentation)?;
    let background = media(
        row.background_image_path,
        LegacyBackupDocumentKind::Characters,
        "background_image_path",
    )?;
    let mut design_references = media_list(
        row.design_reference_image_ids,
        LegacyBackupDocumentKind::Characters,
        "design_reference_image_ids",
    )?;
    let listed_design_references = design_references.len();
    let mut seen_design_references = BTreeSet::new();
    design_references.retain(|reference| {
        background
            .as_ref()
            .is_none_or(|background| background.locator != reference.locator)
            && seen_design_references.insert(reference.locator.clone())
    });
    if design_references.len() != listed_design_references {
        skipped.push(crate::legacy_value_skip(
            "characters.design_reference_image_ids",
            &character_key,
            crate::LegacyImportSkipReason::MalformedLegacyValue,
        ));
    }
    Ok(LegacyBackupCharacterCandidate {
        id,
        profile,
        provenance,
        defaults,
        presentation,
        media: LegacyBackupCharacterMedia {
            banner: None,
            avatar: media(
                row.avatar_path,
                LegacyBackupDocumentKind::Characters,
                "avatar_path",
            )?,
            background,
            design_references,
        },
        image_recommendation: recommendation(
            row.lora_name,
            row.lora_strength,
            LegacyBackupDocumentKind::Characters,
        )?,
        active_lorebook_ids: active_lorebooks,
        scenes,
        starters,
        created_at: TimestampMillis::new(row.created_at),
        updated_at: TimestampMillis::new(row.updated_at),
    })
}

fn map_scenes(
    rows: Vec<SceneRow>,
    skipped: &mut Vec<crate::LegacyImportSkip>,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) -> Result<Vec<LegacyBackupSceneCandidate>, LegacyBackupAuthoredError> {
    let mut ids = BTreeSet::new();
    let mut scenes = Vec::with_capacity(rows.len());
    for (ordinal, row) in rows.into_iter().enumerate() {
        report_extra(LegacyBackupDocumentKind::Characters, &row.extra, notices);
        let id: SceneId = parse_id(&row.id, LegacyBackupDocumentKind::Characters, "scenes.id")?;
        require_unique(
            &mut ids,
            id,
            LegacyBackupDocumentKind::Characters,
            "scenes.id",
        )?;
        let mut selected_variant_id: Option<SceneVariantId> = optional_id(
            row.selected_variant_id,
            LegacyBackupDocumentKind::Characters,
            "scenes.selected_variant_id",
        )?;
        let mut variant_ids = BTreeSet::new();
        let variants = row
            .variants
            .into_iter()
            .enumerate()
            .map(|(variant_ordinal, variant)| {
                report_extra(
                    LegacyBackupDocumentKind::Characters,
                    &variant.extra,
                    notices,
                );
                let id = parse_id(
                    &variant.id,
                    LegacyBackupDocumentKind::Characters,
                    "scenes.variants.id",
                )?;
                require_unique(
                    &mut variant_ids,
                    id,
                    LegacyBackupDocumentKind::Characters,
                    "scenes.variants.id",
                )?;
                Ok::<_, LegacyBackupAuthoredError>(LegacyBackupSceneVariantCandidate {
                    id,
                    ordinal: u32::try_from(variant_ordinal)
                        .map_err(|_| limit(LegacyBackupDocumentKind::Characters))?,
                    content: text_document(variant.content)?,
                    direction: normalize(variant.direction),
                    created_at: TimestampMillis::new(variant.created_at),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if selected_variant_id
            .take_if(|selected| !variant_ids.contains(selected))
            .is_some()
        {
            skipped.push(crate::LegacyImportSkip {
                kind: crate::LegacyImportSkipKind::SceneReference,
                source_key: format!("characters.scenes.selected_variant_id:{id}"),
                reason: crate::LegacyImportSkipReason::MissingSceneVariant,
            });
        }
        scenes.push(LegacyBackupSceneCandidate {
            id,
            ordinal: u32::try_from(ordinal)
                .map_err(|_| limit(LegacyBackupDocumentKind::Characters))?,
            content: text_document(row.content)?,
            direction: normalize(row.direction),
            background: media(
                row.background_image_path,
                LegacyBackupDocumentKind::Characters,
                "scenes.background_image_path",
            )?,
            selected_variant_id,
            variants,
            created_at: TimestampMillis::new(row.created_at),
        });
    }
    Ok(scenes)
}

fn map_starters(
    chat_templates: &[crate::LegacyBackupChatTemplateCandidate],
    character_id: CharacterId,
    scene_ids: &BTreeSet<SceneId>,
    lorebook_ids: &BTreeSet<LorebookId>,
) -> Result<Vec<LegacyBackupStarterCandidate>, LegacyBackupAuthoredError> {
    let owned = chat_templates
        .iter()
        .map(|starter| {
            let owner = parse_id::<CharacterId>(
                &starter.character_source_id,
                LegacyBackupDocumentKind::ChatTemplates,
                "character_id",
            )?;
            Ok((owner, starter))
        })
        .collect::<Result<Vec<_>, LegacyBackupAuthoredError>>()?;
    owned
        .into_iter()
        .filter(|(owner, _)| *owner == character_id)
        .map(|(_, starter)| starter)
        .enumerate()
        .map(|(ordinal, starter)| {
            let scene_id = optional_id(
                starter.scene_source_id.clone(),
                LegacyBackupDocumentKind::ChatTemplates,
                "scene_id",
            )?;
            if scene_id.is_some_and(|scene| !scene_ids.contains(&scene)) {
                return Err(orphan(LegacyBackupDocumentKind::ChatTemplates, "scene_id"));
            }
            let parsed_lorebooks = starter
                .lorebook_source_ids
                .iter()
                .map(|id| {
                    parse_id(
                        id,
                        LegacyBackupDocumentKind::ChatTemplates,
                        "lorebook_ids_override",
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            validate_ids(
                &parsed_lorebooks,
                lorebook_ids,
                LegacyBackupDocumentKind::ChatTemplates,
                "lorebook_ids_override",
            )?;
            let messages = starter
                .messages
                .iter()
                .map(|message| {
                    Ok(StarterMessage {
                        id: stable_id::<StarterMessageId>("starter-message", &message.source_id)?,
                        role: match message.role.as_str() {
                            "user" => StarterRole::User,
                            "assistant" => StarterRole::Assistant,
                            _ => {
                                return Err(malformed(
                                    LegacyBackupDocumentKind::ChatTemplates,
                                    "messages.role",
                                ));
                            }
                        },
                        content: message.content.clone(),
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let starter_id = stable_id::<ConversationStarterId>("starter", &starter.source_id)?;
            ConversationStarter::new(
                starter_id,
                character_id,
                starter.name.clone(),
                u32::try_from(ordinal)
                    .map_err(|_| limit(LegacyBackupDocumentKind::ChatTemplates))?,
                messages.clone(),
                starter.created_at,
            )
            .map_err(|_| malformed(LegacyBackupDocumentKind::ChatTemplates, "starter"))?;
            Ok(LegacyBackupStarterCandidate {
                id: starter_id,
                source_id: starter.source_id.clone(),
                name: starter.name.clone(),
                ordinal: u32::try_from(ordinal)
                    .map_err(|_| limit(LegacyBackupDocumentKind::ChatTemplates))?,
                messages,
                scene_id,
                prompt_source_id: starter.prompt_source_id.clone(),
                lorebook_ids: starter.has_lorebook_override.then_some(parsed_lorebooks),
                created_at: starter.created_at,
            })
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn map_groups(
    characters: &[LegacyBackupCharacterCandidate],
    personas: &LegacyPersonaPlan,
    lorebook_ids: &BTreeSet<LorebookId>,
    provider_models: &crate::LegacyProviderModelPlan,
    prompts: &crate::LegacyPromptPlan,
    rows: Vec<GroupRow>,
    json_context: &crate::legacy::legacy_backup_json_values::LegacyJsonContext,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) -> Result<
    (
        Vec<LegacyBackupGroupCandidate>,
        Vec<crate::LegacyImportSkip>,
    ),
    LegacyBackupAuthoredError,
> {
    let mut skipped = Vec::new();
    let character_ids = characters
        .iter()
        .map(|character| character.id)
        .collect::<BTreeSet<_>>();
    let persona_ids = personas
        .personas
        .iter()
        .map(|persona| persona.id)
        .collect::<BTreeSet<_>>();
    let model_ids = provider_models
        .model_profiles
        .iter()
        .map(|model| model.id)
        .collect::<BTreeSet<_>>();
    let chat_model_ids = chat_model_ids(provider_models);
    let prompt_purposes = prompt_purposes(prompts);
    let mut group_ids = BTreeSet::new();
    let mut result = Vec::with_capacity(rows.len());
    for mut row in rows {
        report_extra(
            LegacyBackupDocumentKind::GroupCharacters,
            &row.extra,
            notices,
        );
        let id: GroupId = parse_id(&row.id, LegacyBackupDocumentKind::GroupCharacters, "id")?;
        require_unique(
            &mut group_ids,
            id,
            LegacyBackupDocumentKind::GroupCharacters,
            "id",
        )?;
        require_nonblank(&row.name, LegacyBackupDocumentKind::GroupCharacters, "name")?;
        if crate::shorten_label(&mut row.name) {
            skipped.push(crate::legacy_value_skip(
                "group_characters.name",
                &row.id,
                crate::LegacyImportSkipReason::MalformedLegacyValue,
            ));
        }
        row.updated_at = legacy_updated_at(
            row.created_at,
            row.updated_at,
            LegacyBackupDocumentKind::GroupCharacters,
            notices,
        );
        let group_key = id.to_string();
        let mut member_ids = id_list::<CharacterId>(
            &row.character_ids,
            LegacyBackupDocumentKind::GroupCharacters,
            "character_ids",
        )?;
        member_ids.retain(|member| {
            let present = character_ids.contains(member);
            if !present {
                skipped.push(reference_skip(
                    crate::LegacyImportSkipKind::CharacterReference,
                    format!("group_characters.character_ids:{group_key}:{member}"),
                    crate::LegacyImportSkipReason::MissingCharacter,
                ));
            }
            present
        });
        let mut muted_ids = id_list::<CharacterId>(
            &row.muted_character_ids,
            LegacyBackupDocumentKind::GroupCharacters,
            "muted_character_ids",
        )?;
        muted_ids.retain(|muted| {
            let member = member_ids.contains(muted);
            if !member {
                skipped.push(reference_skip(
                    crate::LegacyImportSkipKind::CharacterReference,
                    format!("group_characters.muted_character_ids:{group_key}:{muted}"),
                    crate::LegacyImportSkipReason::MissingCharacter,
                ));
            }
            member
        });
        let raw_overrides = row
            .character_model_overrides
            .map(|value| {
                serde_json::from_str::<BTreeMap<String, String>>(&value).map_err(|_| {
                    malformed(
                        LegacyBackupDocumentKind::GroupCharacters,
                        "character_model_overrides",
                    )
                })
            })
            .transpose()?
            .unwrap_or_default();
        let mut overrides = BTreeMap::new();
        for (member_source, model_source) in raw_overrides {
            let member = parse_id::<CharacterId>(
                &member_source,
                LegacyBackupDocumentKind::GroupCharacters,
                "character_model_overrides.character_id",
            )?;
            let key = format!("group_characters.character_model_overrides:{group_key}:{member}");
            if !member_ids.contains(&member) {
                skipped.push(reference_skip(
                    crate::LegacyImportSkipKind::CharacterReference,
                    key,
                    crate::LegacyImportSkipReason::MissingCharacter,
                ));
                continue;
            }
            let model = crate::legacy::legacy_backup_configuration::canonical_model_id(
                &model_source,
                notices,
                "group_characters.character_model_overrides",
            );
            if !model_ids.contains(&model) {
                skipped.push(reference_skip(
                    crate::LegacyImportSkipKind::ModelReference,
                    key,
                    crate::LegacyImportSkipReason::MissingModelProfile,
                ));
                continue;
            }
            if !chat_model_ids.contains(&model) {
                skipped.push(reference_skip(
                    crate::LegacyImportSkipKind::ModelReference,
                    key,
                    crate::LegacyImportSkipReason::IncompatibleReference,
                ));
                continue;
            }
            overrides.insert(member, model);
        }
        let members = member_ids
            .iter()
            .copied()
            .enumerate()
            .map(|(ordinal, character_id)| GroupMember {
                character_id,
                ordinal: ordinal as u32,
                muted: muted_ids.contains(&character_id),
                model_profile_override: overrides.get(&character_id).copied(),
            })
            .collect::<Vec<_>>();
        let mut persona = optional_id::<PersonaId>(
            row.persona_id,
            LegacyBackupDocumentKind::GroupCharacters,
            "persona_id",
        )?
        .map(Selection::Explicit)
        .unwrap_or(Selection::Disabled);
        if let Selection::Explicit(persona_id) = persona
            && !persona_ids.contains(&persona_id)
        {
            skipped.push(reference_skip(
                crate::LegacyImportSkipKind::PersonaReference,
                format!("group_characters.persona_id:{group_key}"),
                crate::LegacyImportSkipReason::MissingPersona,
            ));
            persona = Selection::Disabled;
        }
        match row.chat_type.as_str() {
            "conversation" | "roleplay" => {}
            _ => {
                return Err(malformed(
                    LegacyBackupDocumentKind::GroupCharacters,
                    "chat_type",
                ));
            }
        };
        let speaker_selection = match row.speaker_selection_method.as_str() {
            "llm" => SpeakerSelection::Llm,
            "heuristic" => SpeakerSelection::Heuristic,
            "round_robin" => SpeakerSelection::RoundRobin,
            "director" => SpeakerSelection::Director,
            "director_action" => SpeakerSelection::DirectorAction,
            _ => {
                return Err(malformed(
                    LegacyBackupDocumentKind::GroupCharacters,
                    "speaker_selection_method",
                ));
            }
        };
        let memory_policy = match row.memory_type.as_str() {
            "manual" => MemoryPolicy::Manual,
            "dynamic" => MemoryPolicy::Dynamic,
            _ => {
                return Err(malformed(
                    LegacyBackupDocumentKind::GroupCharacters,
                    "memory_type",
                ));
            }
        };
        let mut group_conversation_prompt_source_id = normalize(row.group_chat_prompt_template_id);
        let mut group_roleplay_prompt_source_id =
            normalize(row.group_chat_roleplay_prompt_template_id);
        for (field, prompt, purpose) in [
            (
                "group_chat_prompt_template_id",
                &mut group_conversation_prompt_source_id,
                PromptPurpose::GroupChatRoleplay,
            ),
            (
                "group_chat_roleplay_prompt_template_id",
                &mut group_roleplay_prompt_source_id,
                PromptPurpose::GroupChatRoleplay,
            ),
        ] {
            if let Some(reason) = prompt_reference_issue(prompt, purpose, &prompt_purposes) {
                skipped.push(reference_skip(
                    crate::LegacyImportSkipKind::PromptReference,
                    format!("group_characters.{field}:{group_key}"),
                    reason,
                ));
            }
        }
        let mut bound_lorebooks = id_list::<LorebookId>(
            &row.lorebook_ids,
            LegacyBackupDocumentKind::GroupCharacters,
            "lorebook_ids",
        )?;
        bound_lorebooks.retain(|lorebook| {
            let present = lorebook_ids.contains(lorebook);
            if !present {
                skipped.push(reference_skip(
                    crate::LegacyImportSkipKind::LorebookReference,
                    format!("group_characters.lorebook_ids:{group_key}:{lorebook}"),
                    crate::LegacyImportSkipReason::MissingLorebook,
                ));
            }
            present
        });
        let starting_scene =
            map_group_starting_scene(row.starting_scene, &group_key, &mut skipped, notices)?;
        let status = if row.archived {
            LifecycleStatus::Archived
        } else {
            LifecycleStatus::Active
        };
        let validation = GroupProfile {
            id,
            status,
            name: row.name.clone(),
            persona: persona.clone(),
            speaker_selection,
            memory_policy,
            disable_character_lorebooks: row.disable_character_lorebooks,
            time_awareness: false,
            disable_character_notes: false,
            companion_mode: false,
            group_roleplay_prompt_id: None,
            presentation: lettuce_characters::ChatAppearanceV1::default(),
            presentation_overrides: None,
            members: members.clone(),
            starting_scene_id: starting_scene.as_ref().map(|scene| scene.id),
            background_asset_id: None,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(row.created_at),
            updated_at: TimestampMillis::new(row.updated_at),
        };
        // Import stored groups, including ones reduced by character deletion.
        // Requiring new-group membership here would discard their chat history.
        if validation.validate().is_err() {
            return Err(malformed(
                LegacyBackupDocumentKind::GroupCharacters,
                "group_profile",
            ));
        }
        result.push(LegacyBackupGroupCandidate {
            id,
            status,
            name: row.name,
            persona,
            speaker_selection,
            memory_policy,
            disable_character_lorebooks: row.disable_character_lorebooks,
            group_conversation_prompt_source_id,
            group_roleplay_prompt_source_id,
            chat_appearance: crate::legacy::legacy_backup_json_values::legacy_chat_appearance(
                row.chat_appearance.as_deref(),
                "group_characters.chat_appearance",
                &group_key,
                json_context,
                &mut skipped,
            ),
            members,
            starting_scene,
            background: media(
                row.background_image_path,
                LegacyBackupDocumentKind::GroupCharacters,
                "background_image_path",
            )?,
            lorebook_ids: bound_lorebooks,
            created_at: TimestampMillis::new(row.created_at),
            updated_at: TimestampMillis::new(row.updated_at),
        });
    }
    Ok((result, skipped))
}

fn chat_model_ids(provider_models: &crate::LegacyProviderModelPlan) -> BTreeSet<ModelProfileId> {
    provider_models
        .model_profiles
        .iter()
        .filter(|model| model.kind == lettuce_models::ModelKind::Chat)
        .map(|model| model.id)
        .collect()
}

fn prompt_purposes(prompts: &crate::LegacyPromptPlan) -> BTreeMap<&str, PromptPurpose> {
    prompts
        .prompts
        .iter()
        .map(|prompt| (prompt.source_id.as_str(), prompt.purpose))
        .collect()
}

/// A missing prompt stays referenced and resolves to the app default; a
/// prompt of another purpose is cleared because a launch would refuse it.
fn prompt_reference_issue(
    prompt: &mut Option<String>,
    purpose: PromptPurpose,
    purposes: &BTreeMap<&str, PromptPurpose>,
) -> Option<crate::LegacyImportSkipReason> {
    let actual = purposes.get(prompt.as_deref()?).copied();
    match actual {
        None => Some(crate::LegacyImportSkipReason::MissingPrompt),
        Some(actual) if actual != purpose => {
            *prompt = None;
            Some(crate::LegacyImportSkipReason::IncompatibleReference)
        }
        Some(_) => None,
    }
}

fn reference_skip(
    kind: crate::LegacyImportSkipKind,
    source_key: String,
    reason: crate::LegacyImportSkipReason,
) -> crate::LegacyImportSkip {
    crate::LegacyImportSkip {
        kind,
        source_key,
        reason,
    }
}

pub(crate) fn map_group_starting_scene(
    value: Option<String>,
    group_key: &str,
    skipped: &mut Vec<crate::LegacyImportSkip>,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) -> Result<Option<LegacyBackupSceneCandidate>, LegacyBackupAuthoredError> {
    let Some(value) = normalize(value) else {
        return Ok(None);
    };
    let row = serde_json::from_str::<GroupStartingSceneRow>(&value)
        .map_err(|_| malformed(LegacyBackupDocumentKind::GroupCharacters, "starting_scene"))?;
    report_extra(
        LegacyBackupDocumentKind::GroupCharacters,
        &row.extra,
        notices,
    );
    let id = parse_id(
        &row.id,
        LegacyBackupDocumentKind::GroupCharacters,
        "starting_scene.id",
    )?;
    let mut selected_variant_id: Option<SceneVariantId> = optional_id(
        row.selected_variant_id,
        LegacyBackupDocumentKind::GroupCharacters,
        "starting_scene.selected_variant_id",
    )?;
    let mut variant_ids = BTreeSet::new();
    let variants = row
        .variants
        .into_iter()
        .enumerate()
        .map(|(ordinal, variant)| {
            report_extra(
                LegacyBackupDocumentKind::GroupCharacters,
                &variant.extra,
                notices,
            );
            let id = parse_id(
                &variant.id,
                LegacyBackupDocumentKind::GroupCharacters,
                "starting_scene.variants.id",
            )?;
            require_unique(
                &mut variant_ids,
                id,
                LegacyBackupDocumentKind::GroupCharacters,
                "starting_scene.variants.id",
            )?;
            Ok::<_, LegacyBackupAuthoredError>(LegacyBackupSceneVariantCandidate {
                id,
                ordinal: u32::try_from(ordinal)
                    .map_err(|_| limit(LegacyBackupDocumentKind::GroupCharacters))?,
                content: text_document_for(
                    variant.content,
                    LegacyBackupDocumentKind::GroupCharacters,
                )?,
                direction: normalize(variant.direction),
                created_at: TimestampMillis::new(variant.created_at),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if selected_variant_id
        .take_if(|selected| !variant_ids.contains(selected))
        .is_some()
    {
        skipped.push(reference_skip(
            crate::LegacyImportSkipKind::SceneReference,
            format!("group_characters.starting_scene.selected_variant_id:{group_key}"),
            crate::LegacyImportSkipReason::MissingSceneVariant,
        ));
    }
    Ok(Some(LegacyBackupSceneCandidate {
        id,
        ordinal: 0,
        content: text_document_for(row.content, LegacyBackupDocumentKind::GroupCharacters)?,
        direction: normalize(row.direction),
        background: media(
            row.background_image_path,
            LegacyBackupDocumentKind::GroupCharacters,
            "starting_scene.background_image_path",
        )?,
        selected_variant_id,
        variants,
        created_at: TimestampMillis::new(row.created_at),
    }))
}

fn map_group_bindings(
    groups: &[LegacyBackupGroupCandidate],
) -> Vec<BackupLorebookBindings<GroupId>> {
    groups
        .iter()
        .map(|group| BackupLorebookBindings {
            owner_id: group.id,
            bindings: group
                .lorebook_ids
                .iter()
                .copied()
                .enumerate()
                .map(|(ordinal, lorebook_id)| LorebookBinding {
                    lorebook_id,
                    enabled: true,
                    ordinal: ordinal as u32,
                    revision: Revision::INITIAL,
                    created_at: group.created_at,
                    updated_at: group.updated_at,
                })
                .collect(),
        })
        .collect()
}

fn map_character_bindings(
    characters: &[LegacyBackupCharacterCandidate],
    lorebook_ids: &BTreeSet<LorebookId>,
    explicit: Option<Vec<CharacterLorebookRow>>,
    skipped: &mut Vec<crate::LegacyImportSkip>,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) -> Result<Vec<BackupLorebookBindings<CharacterId>>, LegacyBackupAuthoredError> {
    let character_ids = characters
        .iter()
        .map(|character| character.id)
        .collect::<BTreeSet<_>>();
    let mut grouped = BTreeMap::<CharacterId, Vec<(i64, usize, LorebookId, bool)>>::new();
    if let Some(rows) = explicit {
        for (source_index, row) in rows.into_iter().enumerate() {
            report_extra(
                LegacyBackupDocumentKind::CharacterLorebooks,
                &row.extra,
                notices,
            );
            if !row.enabled {
                continue;
            }
            let character_id = parse_id(
                &row.character_id,
                LegacyBackupDocumentKind::CharacterLorebooks,
                "character_id",
            )?;
            let lorebook_id = parse_id(
                &row.lorebook_id,
                LegacyBackupDocumentKind::CharacterLorebooks,
                "lorebook_id",
            )?;
            let key = format!("character_lorebooks:{character_id}:{lorebook_id}");
            if !character_ids.contains(&character_id) {
                skipped.push(reference_skip(
                    crate::LegacyImportSkipKind::CharacterReference,
                    key,
                    crate::LegacyImportSkipReason::MissingCharacter,
                ));
                continue;
            }
            if !lorebook_ids.contains(&lorebook_id) {
                skipped.push(reference_skip(
                    crate::LegacyImportSkipKind::LorebookReference,
                    key,
                    crate::LegacyImportSkipReason::MissingLorebook,
                ));
                continue;
            }
            grouped.entry(character_id).or_default().push((
                row.display_order,
                source_index,
                lorebook_id,
                true,
            ));
        }
    } else {
        notices.push(notice(
            LegacyBackupConversionNoticeKind::Absent,
            LegacyBackupDocumentKind::CharacterLorebooks,
            "$",
        ));
    }
    for character in characters {
        grouped.entry(character.id).or_insert_with(|| {
            character
                .active_lorebook_ids
                .iter()
                .copied()
                .enumerate()
                .map(|(index, id)| (index as i64, index, id, true))
                .collect()
        });
    }
    let mut result = Vec::new();
    for character in characters {
        let mut rows = grouped.remove(&character.id).unwrap_or_default();
        rows.sort_by_key(|(order, source_index, _, _)| (*order, *source_index));
        let mut seen = BTreeSet::new();
        let bindings = rows
            .into_iter()
            .enumerate()
            .map(
                |(ordinal, (display_order, _, lorebook_id, enabled))| -> Result<_, LegacyBackupAuthoredError> {
                    if display_order != ordinal as i64 {
                        notices.push(notice(
                            LegacyBackupConversionNoticeKind::Lossy,
                            LegacyBackupDocumentKind::CharacterLorebooks,
                            "display_order",
                        ));
                    }
                    require_unique(
                        &mut seen,
                        lorebook_id,
                        LegacyBackupDocumentKind::CharacterLorebooks,
                        "lorebook_id",
                    )?;
                    Ok(LorebookBinding {
                        lorebook_id,
                        enabled,
                        ordinal: u32::try_from(ordinal)
                            .map_err(|_| limit(LegacyBackupDocumentKind::CharacterLorebooks))?,
                        revision: Revision::INITIAL,
                        created_at: character.created_at,
                        updated_at: character.updated_at,
                    })
                },
            )
            .collect::<Result<Vec<_>, _>>()?;
        result.push(BackupLorebookBindings {
            owner_id: character.id,
            bindings,
        });
    }
    Ok(result)
}

fn map_persona_bindings(personas: &LegacyPersonaPlan) -> Vec<BackupLorebookBindings<PersonaId>> {
    personas
        .personas
        .iter()
        .map(|persona| BackupLorebookBindings {
            owner_id: persona.id,
            bindings: persona
                .active_lorebook_ids
                .iter()
                .copied()
                .enumerate()
                .map(|(ordinal, lorebook_id)| LorebookBinding {
                    lorebook_id,
                    enabled: true,
                    ordinal: ordinal as u32,
                    revision: Revision::INITIAL,
                    created_at: persona.created_at,
                    updated_at: persona.updated_at,
                })
                .collect(),
        })
        .collect()
}

fn validate_starter_owners(
    characters: &[LegacyBackupCharacterCandidate],
    starters: &[crate::LegacyBackupChatTemplateCandidate],
) -> Result<(), LegacyBackupAuthoredError> {
    let character_ids = characters
        .iter()
        .map(|character| character.id)
        .collect::<BTreeSet<_>>();
    for starter in starters {
        let owner = parse_id::<CharacterId>(
            &starter.character_source_id,
            LegacyBackupDocumentKind::ChatTemplates,
            "character_id",
        )?;
        if !character_ids.contains(&owner) {
            return Err(orphan(
                LegacyBackupDocumentKind::ChatTemplates,
                "character_id",
            ));
        }
    }
    Ok(())
}

fn document_rows<T: for<'de> Deserialize<'de>>(
    configuration: &LegacyBackupConfigurationPlan,
    kind: LegacyBackupDocumentKind,
) -> Result<Vec<T>, LegacyBackupAuthoredError> {
    Ok(optional_rows(configuration, kind)?.unwrap_or_default())
}

fn optional_rows<T: for<'de> Deserialize<'de>>(
    configuration: &LegacyBackupConfigurationPlan,
    kind: LegacyBackupDocumentKind,
) -> Result<Option<Vec<T>>, LegacyBackupAuthoredError> {
    let Some(document) = configuration
        .source
        .documents
        .iter()
        .find(|document| document.kind == kind)
    else {
        return Ok(None);
    };
    let rows =
        serde_json::from_slice::<Vec<T>>(&document.bytes).map_err(|_| malformed(kind, "$"))?;
    Ok(Some(rows))
}

fn media(
    value: Option<String>,
    document: LegacyBackupDocumentKind,
    field: &str,
) -> Result<Option<LegacyMediaReference>, LegacyBackupAuthoredError> {
    normalize(value)
        .map(|locator| {
            require_nonblank(&locator, document, field)?;
            Ok(LegacyMediaReference { locator })
        })
        .transpose()
}

fn media_list(
    value: Option<String>,
    document: LegacyBackupDocumentKind,
    field: &str,
) -> Result<Vec<LegacyMediaReference>, LegacyBackupAuthoredError> {
    parse_string_vec(value, field)?
        .into_iter()
        .map(|locator| {
            require_nonblank(&locator, document, field)?;
            Ok(LegacyMediaReference { locator })
        })
        .collect()
}

fn recommendation(
    name: Option<String>,
    strength: Option<f64>,
    document: LegacyBackupDocumentKind,
) -> Result<Option<LegacyImageRecommendation>, LegacyBackupAuthoredError> {
    match (normalize(name), strength) {
        (None, None) => Ok(None),
        (Some(model_name), Some(strength))
            if strength.is_finite() && (0.0..=2.0).contains(&strength) =>
        {
            Ok(Some(LegacyImageRecommendation {
                model_name,
                strength,
            }))
        }
        _ => Err(malformed(document, "lora")),
    }
}

fn legacy_crop(
    x: Option<f64>,
    y: Option<f64>,
    scale: Option<f64>,
    document: LegacyBackupDocumentKind,
) -> Result<Option<LegacyCrop>, LegacyBackupAuthoredError> {
    match (x, y, scale) {
        (None, None, None) => Ok(None),
        (Some(x), Some(y), Some(scale))
            if scale > 0.0 && Crop::new(x as f32, y as f32, scale as f32).is_ok() =>
        {
            Ok(Some(LegacyCrop { x, y, scale }))
        }
        _ => Err(malformed(document, "crop")),
    }
}

fn crop(
    x: Option<f64>,
    y: Option<f64>,
    scale: Option<f64>,
) -> Result<Option<Crop>, LegacyBackupAuthoredError> {
    let Some(value) = legacy_crop(x, y, scale, LegacyBackupDocumentKind::Characters)? else {
        return Ok(None);
    };
    Crop::new(value.x as f32, value.y as f32, value.scale as f32)
        .map(Some)
        .map_err(|_| malformed(LegacyBackupDocumentKind::Characters, "crop"))
}

fn text_document(text: String) -> Result<SceneDocumentV1, LegacyBackupAuthoredError> {
    text_document_for(text, LegacyBackupDocumentKind::Characters)
}

fn text_document_for(
    text: String,
    document: LegacyBackupDocumentKind,
) -> Result<SceneDocumentV1, LegacyBackupAuthoredError> {
    SceneDocumentV1::new(vec![ScenePart::Text { text }])
        .map_err(|_| malformed(document, "scenes.content"))
}

fn validate_presentation(
    value: &LegacyBackupCharacterPresentation,
) -> Result<(), LegacyBackupAuthoredError> {
    CharacterPresentationV1 {
        format_version: 1,
        card_style: value.card_style,
        avatar_crop: value.avatar_crop,
        banner_crop: value.banner_crop,
        banner_source_asset_id: None,
        disable_gradient: value.disable_gradient,
        gradient_source: value.gradient_source,
        custom_gradient_enabled: value.custom_gradient_enabled,
        custom_gradient_colors: value.custom_gradient_colors.clone(),
        primary_text_color: value.primary_text_color.clone(),
        secondary_text_color: value.secondary_text_color.clone(),
        chat_appearance: value.chat_appearance.clone(),
        chat_appearance_overrides: None,
    }
    .validate()
    .map_err(|_| malformed(LegacyBackupDocumentKind::Characters, "presentation"))
}

fn parse_string_map(
    value: Option<String>,
    field: &str,
) -> Result<BTreeMap<String, String>, LegacyBackupAuthoredError> {
    value
        .map(|value| {
            serde_json::from_str(&value)
                .map_err(|_| malformed(LegacyBackupDocumentKind::Characters, field))
        })
        .transpose()
        .map(Option::unwrap_or_default)
}

fn parse_string_vec(
    value: Option<String>,
    field: &str,
) -> Result<Vec<String>, LegacyBackupAuthoredError> {
    value
        .map(|value| {
            serde_json::from_str(&value)
                .map_err(|_| malformed(LegacyBackupDocumentKind::Characters, field))
        })
        .transpose()
        .map(Option::unwrap_or_default)
}

fn id_list<T: FromStr + Ord + Copy>(
    value: &str,
    document: LegacyBackupDocumentKind,
    field: &str,
) -> Result<Vec<T>, LegacyBackupAuthoredError> {
    let values =
        serde_json::from_str::<Vec<String>>(value).map_err(|_| malformed(document, field))?;
    let mut seen = BTreeSet::new();
    let mut ids = Vec::new();
    for value in values {
        let id = parse_id(&value, document, field)?;
        if seen.insert(id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

fn validate_ids<T: Ord>(
    ids: &[T],
    known: &BTreeSet<T>,
    document: LegacyBackupDocumentKind,
    field: &str,
) -> Result<(), LegacyBackupAuthoredError> {
    if ids.iter().any(|id| !known.contains(id)) {
        Err(orphan(document, field))
    } else {
        Ok(())
    }
}

fn optional_id<T: FromStr>(
    value: Option<String>,
    document: LegacyBackupDocumentKind,
    field: &str,
) -> Result<Option<T>, LegacyBackupAuthoredError> {
    normalize(value)
        .map(|value| parse_id(&value, document, field))
        .transpose()
}

fn parse_id<T: FromStr>(
    value: &str,
    document: LegacyBackupDocumentKind,
    field: &str,
) -> Result<T, LegacyBackupAuthoredError> {
    value.parse().map_err(|_| malformed(document, field))
}

fn stable_id<T: FromStr>(kind: &str, source: &str) -> Result<T, LegacyBackupAuthoredError> {
    let value = uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_OID,
        format!("lettuce-backup-v1:{kind}:{source}").as_bytes(),
    );
    parse_id(
        &value.to_string(),
        LegacyBackupDocumentKind::ChatTemplates,
        "messages.id",
    )
}

fn require_unique<T: Ord + Copy>(
    set: &mut BTreeSet<T>,
    value: T,
    document: LegacyBackupDocumentKind,
    field: &str,
) -> Result<(), LegacyBackupAuthoredError> {
    if set.insert(value) {
        Ok(())
    } else {
        Err(malformed(document, field))
    }
}

fn require_nonblank(
    value: &str,
    document: LegacyBackupDocumentKind,
    field: &str,
) -> Result<(), LegacyBackupAuthoredError> {
    if value.trim().is_empty() {
        Err(malformed(document, field))
    } else {
        Ok(())
    }
}

fn normalize(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn report_extra(
    document: LegacyBackupDocumentKind,
    extra: &BTreeMap<String, Value>,
    notices: &mut Vec<LegacyBackupConversionNotice>,
) {
    notices.extend(extra.keys().map(|field| {
        notice(
            LegacyBackupConversionNoticeKind::Unsupported,
            document,
            field.clone(),
        )
    }));
}

fn notice(
    kind: LegacyBackupConversionNoticeKind,
    document: LegacyBackupDocumentKind,
    field: impl Into<String>,
) -> LegacyBackupConversionNotice {
    LegacyBackupConversionNotice {
        kind,
        document,
        field: field.into(),
    }
}
fn malformed(
    document: LegacyBackupDocumentKind,
    field: impl Into<String>,
) -> LegacyBackupAuthoredError {
    LegacyBackupAuthoredError::Malformed {
        document,
        field: field.into(),
    }
}
fn orphan(
    document: LegacyBackupDocumentKind,
    field: impl Into<String>,
) -> LegacyBackupAuthoredError {
    LegacyBackupAuthoredError::Orphan {
        document,
        field: field.into(),
    }
}
fn limit(document: LegacyBackupDocumentKind) -> LegacyBackupAuthoredError {
    LegacyBackupAuthoredError::LimitExceeded { document }
}
pub(super) fn empty_json_array() -> String {
    "[]".to_owned()
}
fn default_true() -> bool {
    true
}
fn default_detection_policy() -> String {
    "recent_message_window".to_owned()
}
fn default_secondary_logic() -> String {
    "and_any".to_owned()
}
fn default_keyword_match() -> String {
    "literal".to_owned()
}
fn default_card_style() -> String {
    "circle".to_owned()
}
pub(super) fn default_mode() -> String {
    "roleplay".to_owned()
}
fn default_memory() -> String {
    "manual".to_owned()
}
fn default_gradient_source() -> String {
    "base".to_owned()
}
pub(super) fn default_chat_type() -> String {
    "conversation".to_owned()
}
fn default_speaker_selection() -> String {
    "llm".to_owned()
}

fn bool_or_integer<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    let value = Value::deserialize(deserializer)?;
    match value {
        Value::Null => Ok(false),
        Value::Bool(value) => Ok(value),
        Value::Number(value) => value
            .as_i64()
            .map(|value| value != 0)
            .ok_or_else(|| serde::de::Error::custom("expected integer")),
        _ => Err(serde::de::Error::custom("expected boolean or integer")),
    }
}

pub(super) fn nullable_bool<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<bool, D::Error> {
    Option::<bool>::deserialize(deserializer).map(Option::unwrap_or_default)
}

fn nullable_true<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Option::<bool>::deserialize(deserializer).map(|value| value.unwrap_or(true))
}

impl From<LegacyBackupConfigurationError> for LegacyBackupAuthoredError {
    fn from(value: LegacyBackupConfigurationError) -> Self {
        match value {
            LegacyBackupConfigurationError::Malformed { document, field } => {
                Self::Malformed { document, field }
            }
            LegacyBackupConfigurationError::LimitExceeded { document } => {
                Self::LimitExceeded { document }
            }
            LegacyBackupConfigurationError::Orphan { document, field } => {
                Self::Orphan { document, field }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use lettuce_types::ContentHash;
    use serde_json::{Value, json};
    use zeroize::Zeroizing;

    use super::*;
    use crate::{LegacyBackupDocument, LegacyBackupInventory, plan_legacy_backup_configuration};

    fn id(value: u128) -> String {
        uuid::Uuid::from_u128(value).to_string()
    }

    fn document(kind: LegacyBackupDocumentKind, value: Value) -> LegacyBackupDocument {
        LegacyBackupDocument {
            kind,
            bytes: Zeroizing::new(serde_json::to_vec(&value).expect("fixture should encode")),
        }
    }

    fn inventory(documents: Vec<LegacyBackupDocument>) -> crate::LegacyBackupInventory {
        LegacyBackupInventory {
            warnings: Vec::new(),
            version: 1,
            created_at: 1,
            app_version: "legacy".into(),
            source_hash: ContentHash::parse("22".repeat(32)).expect("source hash"),
            documents,
            media: Vec::new(),
        }
    }

    fn plan(
        documents: Vec<LegacyBackupDocument>,
    ) -> Result<LegacyBackupAuthoredPlan, LegacyBackupAuthoredError> {
        let configuration = plan_legacy_backup_configuration(inventory(documents))
            .expect("configuration should plan");
        plan_legacy_backup_authored(configuration)
    }

    #[test]
    fn authored_plan_preserves_profiles_children_media_and_ignores_disabled_binding_rows() {
        let persona_id = id(1);
        let character_id = id(2);
        let lorebook_id = id(3);
        let entry_id = id(4);
        let scene_id = id(5);
        let variant_id = id(6);
        let documents = vec![
            document(
                LegacyBackupDocumentKind::Personas,
                json!([{
                    "id": persona_id,
                    "title": "Writer",
                    "description": "Writes the user role",
                    "avatar_path": "avatars/persona.png",
                    "design_reference_image_ids": "[\"images/persona-ref.png\"]",
                    "active_lorebook_ids": format!("[\"{lorebook_id}\"]"),
                    "is_default": true,
                    "created_at": 10,
                    "updated_at": 11
                }]),
            ),
            document(
                LegacyBackupDocumentKind::Lorebooks,
                json!([{
                    "id": lorebook_id,
                    "name": "World",
                    "avatar_path": "avatars/world.png",
                    "keyword_detection_mode": "latest_user_message",
                    "created_at": 7,
                    "updated_at": 8,
                    "entries": [{
                        "id": entry_id,
                        "title": "Harbor",
                        "keywords": "[\"harbor\"]",
                        "content": "A sheltered harbor",
                        "display_order": 4,
                        "created_at": 7,
                        "updated_at": 8
                    }]
                }]),
            ),
            document(
                LegacyBackupDocumentKind::Characters,
                json!([{
                    "id": character_id,
                    "name": "Mira",
                    "avatar_path": "avatars/mira.png",
                    "background_image_path": "images/mira-bg.png",
                    "design_reference_image_ids": "[\"images/mira-ref.png\"]",
                    "description": "Navigator",
                    "scenario": "At the harbor",
                    "creator": "Author",
                    "creator_notes_multilingual": "{\"de\":\"Localized note\"}",
                    "source": "[\"card\"]",
                    "tags": "[\"adventure\"]",
                    "default_scene_id": scene_id,
                    "mode": "companion",
                    "companion": "{\"legacyMood\": \"calm\"}",
                    "memory_type": "dynamic",
                    "active_lorebook_ids": format!("[\"{lorebook_id}\"]"),
                    "system_prompt": "Keep watch",
                    "voice_config": "{\"provider\":\"legacy\",\"voice\":\"mira\"}",
                    "voice_autoplay": 1,
                    "custom_gradient_colors": "[\"#112233\"]",
                    "chat_appearance": "{\"fontSize\":\"medium\"}",
                    "default_chat_template_id": "starter-1",
                    "rules": ["Stay in character"],
                    "scenes": [{
                        "id": scene_id,
                        "content": "The harbor at dawn",
                        "background_image_path": "images/harbor.png",
                        "created_at": 12,
                        "selected_variant_id": variant_id,
                        "variants": [{
                            "id": variant_id,
                            "content": "The harbor at night",
                            "created_at": 13
                        }]
                    }],
                    "created_at": 10,
                    "updated_at": 14
                }]),
            ),
            document(
                LegacyBackupDocumentKind::ChatTemplates,
                json!([{
                    "id": "starter-1",
                    "character_id": character_id,
                    "name": "Arrival",
                    "scene_id": scene_id,
                    "lorebook_ids_override": "[]",
                    "created_at": 15,
                    "messages": [{
                        "id": "message-1",
                        "idx": 0,
                        "role": "assistant",
                        "content": "Welcome aboard"
                    }]
                }]),
            ),
            document(
                LegacyBackupDocumentKind::CharacterLorebooks,
                json!([{
                    "character_id": character_id,
                    "lorebook_id": lorebook_id,
                    "enabled": false,
                    "display_order": 9
                }]),
            ),
        ];

        let plan = plan(documents).expect("authored graph should plan");
        assert_eq!(
            plan.personas.default_persona_id,
            Some(
                parse_id(&persona_id, LegacyBackupDocumentKind::Personas, "id")
                    .expect("fixture persona id"),
            )
        );
        assert_eq!(
            plan.personas.personas[0].design_references[0].locator,
            "images/persona-ref.png"
        );
        assert_eq!(plan.lorebooks.lorebooks[0].entries[0].display_order, 4);
        let character = &plan.characters[0];
        assert_eq!(character.profile.definition.as_deref(), Some("Navigator"));
        assert_eq!(character.profile.scenario.as_deref(), Some("At the harbor"));
        assert_eq!(
            character
                .media
                .background
                .as_ref()
                .map(|value| value.locator.as_str()),
            Some("images/mira-bg.png")
        );
        assert_eq!(character.scenes[0].variants[0].id.to_string(), variant_id);
        assert_eq!(character.starters[0].lorebook_ids, Some(Vec::new()));
        assert!(character.defaults.voice_autoplay);
        assert_eq!(plan.character_lorebooks[0].bindings.len(), 1);
        assert!(plan.character_lorebooks[0].bindings[0].enabled);
        assert_eq!(plan.persona_lorebooks[0].bindings.len(), 1);
        assert!(plan.persona_lorebooks[0].bindings[0].enabled);
    }

    #[test]
    fn multiple_defaults_keep_all_personas_and_select_the_oldest_like_legacy() {
        let plan = plan(vec![document(LegacyBackupDocumentKind::Personas, json!([
            {"id": id(12), "title": "Reader", "description": "First", "is_default": true, "created_at": 2, "updated_at": 2},
            {"id": id(11), "title": "Author", "description": "Second", "is_default": true, "created_at": 1, "updated_at": 1}
        ]))]).expect("personas");
        assert_eq!(plan.personas.personas.len(), 2);
        assert_eq!(
            plan.personas
                .default_persona_id
                .expect("default")
                .to_string(),
            id(11)
        );
        assert_eq!(
            plan.personas.skipped[0].source_key,
            format!("personas.is_default:{}", id(12))
        );
    }

    #[test]
    fn malformed_persona_and_lorebook_values_fall_back_like_legacy() {
        let persona_id = id(40);
        let lorebook_id = id(41);
        let missing_lorebook = id(42);
        let malformed_keywords = id(43);
        let regex_entry = id(44);
        let unknown_mode = id(45);
        let entry = |entry_id: &str, keywords: &str, mode: &str| {
            json!({
                "id": entry_id,
                "keywords": keywords,
                "keyword_match_mode": mode,
                "content": "Lore",
                "created_at": 1,
                "updated_at": 1
            })
        };
        let plan = plan(vec![
            document(
                LegacyBackupDocumentKind::Personas,
                json!([{
                    "id": persona_id,
                    "title": "Reader",
                    "description": "Reads stories",
                    "design_reference_image_ids": "not-json",
                    "active_lorebook_ids": format!(
                        "[\"{lorebook_id}\",\"{lorebook_id}\",\"not-a-uuid\",\"{missing_lorebook}\"]"
                    ),
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
            document(
                LegacyBackupDocumentKind::Lorebooks,
                json!([{
                    "id": lorebook_id,
                    "name": "World",
                    "keyword_detection_mode": "sometimes",
                    "created_at": 1,
                    "updated_at": 1,
                    "entries": [
                        entry(&malformed_keywords, "bad", "literal"),
                        entry(&regex_entry, "[\"(\",\"ok\"]", "regex"),
                        entry(&unknown_mode, "[\"harbor\"]", "fuzzy")
                    ]
                }]),
            ),
        ])
        .expect("malformed values fall back");
        let persona = &plan.personas.personas[0];
        assert!(persona.design_references.is_empty());
        assert_eq!(
            persona
                .active_lorebook_ids
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            vec![lorebook_id.clone()]
        );
        let book = &plan.lorebooks.lorebooks[0];
        assert_eq!(
            book.detection_policy,
            LegacyLorebookDetectionPolicy::RecentMessageWindow
        );
        let keywords = |entry_id: &str| {
            book.entries
                .iter()
                .find(|entry| entry.id.to_string() == entry_id)
                .map(|entry| (entry.keywords.clone(), entry.match_mode))
                .expect("entry")
        };
        assert_eq!(
            keywords(&malformed_keywords),
            (Vec::new(), LegacyKeywordMatchMode::Literal)
        );
        assert_eq!(
            keywords(&regex_entry),
            (vec!["ok".to_owned()], LegacyKeywordMatchMode::Regex)
        );
        assert_eq!(
            keywords(&unknown_mode),
            (vec!["harbor".to_owned()], LegacyKeywordMatchMode::Literal)
        );
        let binding = |value: &str| crate::LegacyImportSkip {
            kind: crate::LegacyImportSkipKind::PersonaLorebookBinding,
            source_key: format!("{persona_id}:{value}"),
            reason: crate::LegacyImportSkipReason::MissingLorebook,
        };
        let mut persona_skips = vec![
            binding("not-a-uuid"),
            binding(&missing_lorebook),
            crate::legacy_value_skip(
                "personas.design_reference_image_ids",
                &persona_id,
                crate::LegacyImportSkipReason::MalformedLegacyValue,
            ),
        ];
        persona_skips.sort();
        assert_eq!(plan.personas.skipped, persona_skips);
        let mut lorebook_skips = vec![
            crate::legacy_value_skip(
                "lorebooks.keyword_detection_mode",
                &lorebook_id,
                crate::LegacyImportSkipReason::UnknownLegacyValue,
            ),
            crate::legacy_value_skip(
                "lorebook_entries.keywords",
                &malformed_keywords,
                crate::LegacyImportSkipReason::MalformedLegacyValue,
            ),
            crate::legacy_value_skip(
                "lorebook_entries.keyword_match_mode",
                &unknown_mode,
                crate::LegacyImportSkipReason::UnknownLegacyValue,
            ),
            crate::LegacyImportSkip {
                kind: crate::LegacyImportSkipKind::LorebookEntryKeyword,
                source_key: format!("{regex_entry}:0"),
                reason: crate::LegacyImportSkipReason::InvalidRegex,
            },
        ];
        lorebook_skips.sort();
        assert_eq!(plan.lorebooks.skipped, lorebook_skips);
    }

    #[test]
    fn missing_character_binding_document_uses_the_embedded_order() {
        let character_id = id(30);
        let first_lorebook = id(31);
        let second_lorebook = id(32);
        let plan = plan(vec![
            document(
                LegacyBackupDocumentKind::Lorebooks,
                json!([
                    {"id": first_lorebook, "name": "First", "created_at": 1, "updated_at": 1},
                    {"id": second_lorebook, "name": "Second", "created_at": 1, "updated_at": 1}
                ]),
            ),
            document(
                LegacyBackupDocumentKind::Characters,
                json!([{
                    "id": character_id,
                    "name": "Mira",
                    "active_lorebook_ids": format!("[\"{second_lorebook}\",\"{first_lorebook}\"]"),
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
        ])
        .expect("embedded bindings should plan");
        let bindings = &plan.character_lorebooks[0].bindings;
        assert_eq!(bindings[0].lorebook_id.to_string(), second_lorebook);
        assert_eq!(bindings[1].lorebook_id.to_string(), first_lorebook);
        assert_eq!(bindings[0].ordinal, 0);
        assert_eq!(bindings[1].ordinal, 1);
    }

    #[test]
    fn group_profiles_preserve_director_policy_members_scene_and_media() {
        let first_character = id(40);
        let second_character = id(41);
        let persona_id = id(42);
        let lorebook_id = id(43);
        let group_id = id(44);
        let scene_id = id(45);
        let variant_id = id(46);
        let starting_scene = serde_json::to_string(&json!({
            "id": scene_id,
            "content": "The crew meets",
            "direction": "At dusk",
            "backgroundImagePath": "images/group-scene.png",
            "createdAt": 8,
            "selectedVariantId": variant_id,
            "variants": [{
                "id": variant_id,
                "content": "The crew meets at dawn",
                "createdAt": 9
            }]
        }))
        .expect("starting scene fixture");
        let plan = plan(vec![
            document(
                LegacyBackupDocumentKind::Personas,
                json!([{
                    "id": persona_id,
                    "title": "Director",
                    "description": "Represents the user",
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
            document(
                LegacyBackupDocumentKind::Lorebooks,
                json!([{
                    "id": lorebook_id,
                    "name": "World",
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
            document(
                LegacyBackupDocumentKind::Characters,
                json!([
                    {"id": first_character, "name": "Mira", "created_at": 1, "updated_at": 1},
                    {"id": second_character, "name": "Sol", "created_at": 1, "updated_at": 1}
                ]),
            ),
            document(
                LegacyBackupDocumentKind::GroupCharacters,
                json!([{
                    "id": group_id,
                    "name": "Crew",
                    "character_ids": format!("[\"{first_character}\",\"{second_character}\"]"),
                    "muted_character_ids": format!("[\"{second_character}\"]"),
                    "persona_id": persona_id,
                    "created_at": 5,
                    "updated_at": 10,
                    "archived": true,
                    "chat_type": "roleplay",
                    "starting_scene": starting_scene,
                    "background_image_path": "images/group.png",
                    "lorebook_ids": format!("[\"{lorebook_id}\"]"),
                    "disable_character_lorebooks": true,
                    "chat_appearance": "{\"fontSize\":\"large\"}",
                    "speaker_selection_method": "director",
                    "memory_type": "dynamic"
                }]),
            ),
        ])
        .expect("group profile should plan");

        let group = &plan.groups[0];
        assert_eq!(group.status, LifecycleStatus::Archived);
        assert_eq!(group.speaker_selection, SpeakerSelection::Director);
        assert_eq!(
            group.persona,
            Selection::Explicit(
                parse_id(&persona_id, LegacyBackupDocumentKind::Personas, "id")
                    .expect("persona id")
            )
        );
        assert_eq!(group.members.len(), 2);
        assert!(!group.members[0].muted);
        assert!(group.members[1].muted);
        assert_eq!(
            group
                .starting_scene
                .as_ref()
                .map(|scene| scene.id.to_string()),
            Some(scene_id)
        );
        assert_eq!(
            group
                .background
                .as_ref()
                .map(|media| media.locator.as_str()),
            Some("images/group.png")
        );
        assert_eq!(
            plan.group_lorebooks[0].bindings[0].lorebook_id.to_string(),
            lorebook_id
        );
    }

    #[test]
    fn missing_authored_documents_are_explicit_and_keep_the_source_plan() {
        let plan = plan(Vec::new()).expect("optional authored documents may be absent");
        assert!(plan.characters.is_empty());
        assert_eq!(plan.configuration.source.version, 1);
        for kind in [
            LegacyBackupDocumentKind::Personas,
            LegacyBackupDocumentKind::Lorebooks,
            LegacyBackupDocumentKind::Characters,
            LegacyBackupDocumentKind::GroupCharacters,
        ] {
            assert!(plan.notices.iter().any(|notice| notice.kind
                == LegacyBackupConversionNoticeKind::Absent
                && notice.document == kind));
        }
    }

    #[test]
    fn references_the_rewrite_cannot_launch_are_cleared_and_recorded() {
        let provider_id = id(40);
        let chat_model = id(41);
        let image_model = id(42);
        let first = id(43);
        let second = id(44);
        let group_id = id(45);
        let lorebook_id = id(46);
        let missing_lorebook = id(47);
        let plan = plan(vec![
            document(
                LegacyBackupDocumentKind::ProviderCredentials,
                json!([{
                    "id": provider_id,
                    "provider_id": "openai",
                    "label": "OpenAI",
                    "api_key": "sk-test",
                    "config": "{}"
                }]),
            ),
            document(
                LegacyBackupDocumentKind::Models,
                json!([
                    {
                        "id": chat_model,
                        "name": "gpt-4o",
                        "provider_id": "openai",
                        "provider_credential_id": provider_id,
                        "provider_label": "OpenAI",
                        "display_name": "GPT-4o",
                        "created_at": 1,
                        "model_type": "chat",
                        "input_scopes": "[\"text\"]",
                        "output_scopes": "[\"text\"]"
                    },
                    {
                        "id": image_model,
                        "name": "gpt-image-1",
                        "provider_id": "openai",
                        "provider_credential_id": provider_id,
                        "provider_label": "OpenAI",
                        "display_name": "GPT Image",
                        "created_at": 1,
                        "model_type": "imagegeneration",
                        "input_scopes": "[\"text\"]",
                        "output_scopes": "[\"image\"]"
                    }
                ]),
            ),
            document(
                LegacyBackupDocumentKind::PromptTemplates,
                json!([
                    {
                        "id": "direct",
                        "name": "Direct",
                        "prompt_type": "directChat",
                        "content": "Stay in character",
                        "entries": [],
                        "condense_prompt_entries": false,
                        "created_at": 1,
                        "updated_at": 1
                    },
                    {
                        "id": "group-rp",
                        "name": "Group roleplay",
                        "prompt_type": "groupChatRoleplay",
                        "content": "Share the scene",
                        "entries": [],
                        "condense_prompt_entries": false,
                        "created_at": 1,
                        "updated_at": 1
                    }
                ]),
            ),
            document(
                LegacyBackupDocumentKind::Lorebooks,
                json!([{
                    "id": lorebook_id,
                    "name": "World",
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
            document(
                LegacyBackupDocumentKind::Characters,
                json!([
                    {
                        "id": first,
                        "name": "Mira",
                        "default_model_id": image_model,
                        "prompt_template_id": "group-rp",
                        "group_chat_roleplay_prompt_template_id": "direct",
                        "background_image_path": "shared",
                        "design_reference_image_ids": "[\"shared\",\"other\",\"other\"]",
                        "created_at": 1,
                        "updated_at": 1
                    },
                    {
                        "id": second,
                        "name": "Sol",
                        "active_lorebook_ids": format!("[\"{lorebook_id}\"]"),
                        "created_at": 1,
                        "updated_at": 1
                    }
                ]),
            ),
            document(
                LegacyBackupDocumentKind::ChatTemplates,
                json!([{
                    "id": "starter-b",
                    "character_id": first,
                    "name": "Arrival",
                    "prompt_template_id": "group-rp",
                    "created_at": 2,
                    "messages": [{
                        "id": "message-b",
                        "idx": 0,
                        "role": "assistant",
                        "content": "Welcome"
                    }]
                }]),
            ),
            document(
                LegacyBackupDocumentKind::CharacterLorebooks,
                json!([
                    {
                        "character_id": first,
                        "lorebook_id": lorebook_id,
                        "enabled": true,
                        "display_order": 1
                    },
                    {
                        "character_id": first,
                        "lorebook_id": missing_lorebook,
                        "enabled": true,
                        "display_order": 0
                    },
                    {
                        "character_id": second,
                        "lorebook_id": missing_lorebook,
                        "enabled": false,
                        "display_order": 0
                    }
                ]),
            ),
            document(
                LegacyBackupDocumentKind::GroupCharacters,
                json!([{
                    "id": group_id,
                    "name": "Crew",
                    "character_ids": format!("[\"{first}\",\"{second}\"]"),
                    "muted_character_ids": "[]",
                    "character_model_overrides": format!("{{\"{first}\":\"{image_model}\"}}"),
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
        ])
        .expect("incompatible references are cleared");

        let character = &plan.characters[0];
        assert_eq!(character.defaults.model_profile_id, None);
        assert_eq!(character.defaults.direct_prompt_source_id, None);
        assert_eq!(character.defaults.group_roleplay_prompt_source_id, None);
        assert_eq!(character.starters[0].prompt_source_id, None);
        assert_eq!(
            character
                .media
                .design_references
                .iter()
                .map(|reference| reference.locator.as_str())
                .collect::<Vec<_>>(),
            ["other"]
        );
        assert_eq!(plan.groups[0].members[0].model_profile_override, None);
        let bound = |index: usize| {
            plan.character_lorebooks[index]
                .bindings
                .iter()
                .map(|binding| binding.lorebook_id.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(bound(0), vec![lorebook_id.clone()]);
        assert_eq!(bound(1), vec![lorebook_id.clone()]);
        let skip = |kind, source_key: String, reason| crate::LegacyImportSkip {
            kind,
            source_key,
            reason,
        };
        for expected in [
            skip(
                crate::LegacyImportSkipKind::ModelReference,
                format!("characters.default_model_id:{first}"),
                crate::LegacyImportSkipReason::IncompatibleReference,
            ),
            skip(
                crate::LegacyImportSkipKind::PromptReference,
                format!("characters.prompt_template_id:{first}"),
                crate::LegacyImportSkipReason::IncompatibleReference,
            ),
            skip(
                crate::LegacyImportSkipKind::PromptReference,
                format!("characters.group_chat_roleplay_prompt_template_id:{first}"),
                crate::LegacyImportSkipReason::IncompatibleReference,
            ),
            skip(
                crate::LegacyImportSkipKind::PromptReference,
                "chat_templates.prompt_template_id:starter-b".to_owned(),
                crate::LegacyImportSkipReason::IncompatibleReference,
            ),
            skip(
                crate::LegacyImportSkipKind::ModelReference,
                format!("group_characters.character_model_overrides:{group_id}:{first}"),
                crate::LegacyImportSkipReason::IncompatibleReference,
            ),
            skip(
                crate::LegacyImportSkipKind::LorebookReference,
                format!("character_lorebooks:{first}:{missing_lorebook}"),
                crate::LegacyImportSkipReason::MissingLorebook,
            ),
            crate::legacy_value_skip(
                "characters.design_reference_image_ids",
                &first,
                crate::LegacyImportSkipReason::MalformedLegacyValue,
            ),
        ] {
            assert!(plan.skipped.contains(&expected), "missing {expected:?}");
        }
    }

    #[test]
    fn stale_character_and_starter_references_are_cleared_and_recorded() {
        let character_id = id(20);
        let scene_id = id(21);
        let missing_variant_id = id(22);
        let lorebook_id = id(23);
        let missing_lorebook = id(24);
        let missing_scene = id(25);
        let missing_model = id(26);
        let plan = plan(vec![
            document(
                LegacyBackupDocumentKind::Lorebooks,
                json!([{
                    "id": lorebook_id,
                    "name": "World",
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
            document(
                LegacyBackupDocumentKind::Characters,
                json!([{
                    "id": character_id,
                    "name": "Mira",
                    "default_scene_id": missing_scene,
                    "default_model_id": missing_model,
                    "prompt_template_id": "deleted-prompt",
                    "default_chat_template_id": "deleted-starter",
                    "active_lorebook_ids": format!(
                        "[\"{lorebook_id}\",\"{lorebook_id}\",\"{missing_lorebook}\",\"not-a-uuid\"]"
                    ),
                    "scenes": [{
                        "id": scene_id,
                        "content": "Scene",
                        "created_at": 1,
                        "selected_variant_id": missing_variant_id
                    }],
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
            document(
                LegacyBackupDocumentKind::ChatTemplates,
                json!([{
                    "id": "starter-a",
                    "character_id": character_id,
                    "name": "Arrival",
                    "scene_id": missing_scene,
                    "prompt_template_id": "deleted-starter-prompt",
                    "lorebook_ids_override": format!("[\"{missing_lorebook}\"]"),
                    "created_at": 2,
                    "messages": [{
                        "id": "message-a",
                        "idx": 0,
                        "role": "assistant",
                        "content": "Welcome"
                    }]
                }]),
            ),
        ])
        .expect("stale references are cleared");
        let character = &plan.characters[0];
        assert_eq!(character.defaults.default_scene_id, None);
        assert_eq!(character.defaults.model_profile_id, None);
        assert_eq!(
            character.defaults.direct_prompt_source_id.as_deref(),
            Some("deleted-prompt")
        );
        assert_eq!(character.defaults.default_starter_source_id, None);
        assert_eq!(
            character
                .active_lorebook_ids
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            vec![lorebook_id.clone()]
        );
        assert_eq!(character.scenes[0].selected_variant_id, None);
        assert_eq!(character.starters[0].scene_id, None);
        assert_eq!(
            character.starters[0].prompt_source_id.as_deref(),
            Some("deleted-starter-prompt")
        );
        assert_eq!(character.starters[0].lorebook_ids, Some(Vec::new()));
        let skip = |kind, source_key: String, reason| crate::LegacyImportSkip {
            kind,
            source_key,
            reason,
        };
        let mut starter_skips = vec![
            skip(
                crate::LegacyImportSkipKind::SceneReference,
                "chat_templates.scene_id:starter-a".to_owned(),
                crate::LegacyImportSkipReason::MissingScene,
            ),
            skip(
                crate::LegacyImportSkipKind::PromptReference,
                "chat_templates.prompt_template_id:starter-a".to_owned(),
                crate::LegacyImportSkipReason::MissingPrompt,
            ),
            skip(
                crate::LegacyImportSkipKind::LorebookReference,
                format!("chat_templates.lorebook_ids_override:starter-a:{missing_lorebook}"),
                crate::LegacyImportSkipReason::MissingLorebook,
            ),
        ];
        starter_skips.sort();
        assert_eq!(plan.configuration.skipped, starter_skips);
        let mut character_skips = vec![
            skip(
                crate::LegacyImportSkipKind::SceneReference,
                format!("characters.default_scene_id:{character_id}"),
                crate::LegacyImportSkipReason::MissingScene,
            ),
            skip(
                crate::LegacyImportSkipKind::ModelReference,
                format!("characters.default_model_id:{character_id}"),
                crate::LegacyImportSkipReason::MissingModelProfile,
            ),
            skip(
                crate::LegacyImportSkipKind::PromptReference,
                format!("characters.prompt_template_id:{character_id}"),
                crate::LegacyImportSkipReason::MissingPrompt,
            ),
            skip(
                crate::LegacyImportSkipKind::ChatTemplateReference,
                format!("characters.default_chat_template_id:{character_id}"),
                crate::LegacyImportSkipReason::MissingChatTemplate,
            ),
            skip(
                crate::LegacyImportSkipKind::LorebookReference,
                format!("characters.active_lorebook_ids:{character_id}:{missing_lorebook}"),
                crate::LegacyImportSkipReason::MissingLorebook,
            ),
            skip(
                crate::LegacyImportSkipKind::LorebookReference,
                format!("characters.active_lorebook_ids:{character_id}:not-a-uuid"),
                crate::LegacyImportSkipReason::MissingLorebook,
            ),
            skip(
                crate::LegacyImportSkipKind::SceneReference,
                format!("characters.scenes.selected_variant_id:{scene_id}"),
                crate::LegacyImportSkipReason::MissingSceneVariant,
            ),
        ];
        character_skips.sort();
        assert_eq!(plan.skipped, character_skips);
    }

    #[test]
    fn stale_group_references_are_pruned_and_recorded() {
        let first = id(60);
        let second = id(61);
        let missing_member = id(62);
        let group_id = id(63);
        let missing_persona = id(64);
        let missing_lorebook = id(65);
        let missing_model = id(66);
        let scene_id = id(67);
        let missing_variant = id(68);
        let character = |character_id: &str| json!({"id": character_id, "name": "Member", "created_at": 1, "updated_at": 1});
        let starting_scene = json!({
            "id": scene_id,
            "content": "The harbor",
            "created_at": 1,
            "selected_variant_id": missing_variant
        })
        .to_string();
        let plan = plan(vec![
            document(
                LegacyBackupDocumentKind::Characters,
                json!([character(&first), character(&second)]),
            ),
            document(
                LegacyBackupDocumentKind::GroupCharacters,
                json!([{
                    "id": group_id,
                    "name": "Crew",
                    "character_ids": format!("[\"{first}\",\"{second}\",\"{missing_member}\"]"),
                    "muted_character_ids": format!("[\"{missing_member}\"]"),
                    "persona_id": missing_persona,
                    "chat_type": "roleplay",
                    "starting_scene": starting_scene,
                    "lorebook_ids": format!("[\"{missing_lorebook}\"]"),
                    "character_model_overrides": format!(
                        "{{\"{first}\":\"{missing_model}\",\"{missing_member}\":\"{missing_model}\"}}"
                    ),
                    "group_chat_prompt_template_id": "deleted-group-prompt",
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
        ])
        .expect("stale group references are pruned");
        let group = &plan.groups[0];
        assert_eq!(
            group
                .members
                .iter()
                .map(|member| (
                    member.character_id.to_string(),
                    member.muted,
                    member.model_profile_override
                ))
                .collect::<Vec<_>>(),
            vec![(first.clone(), false, None), (second.clone(), false, None)]
        );
        assert!(matches!(group.persona, Selection::Disabled));
        assert_eq!(
            group.group_conversation_prompt_source_id.as_deref(),
            Some("deleted-group-prompt")
        );
        assert!(group.lorebook_ids.is_empty());
        assert_eq!(
            group
                .starting_scene
                .as_ref()
                .map(|scene| scene.selected_variant_id),
            Some(None)
        );
        let skip = |kind, source_key: String, reason| crate::LegacyImportSkip {
            kind,
            source_key,
            reason,
        };
        let mut expected = vec![
            skip(
                crate::LegacyImportSkipKind::CharacterReference,
                format!("group_characters.character_ids:{group_id}:{missing_member}"),
                crate::LegacyImportSkipReason::MissingCharacter,
            ),
            skip(
                crate::LegacyImportSkipKind::CharacterReference,
                format!("group_characters.muted_character_ids:{group_id}:{missing_member}"),
                crate::LegacyImportSkipReason::MissingCharacter,
            ),
            skip(
                crate::LegacyImportSkipKind::CharacterReference,
                format!("group_characters.character_model_overrides:{group_id}:{missing_member}"),
                crate::LegacyImportSkipReason::MissingCharacter,
            ),
            skip(
                crate::LegacyImportSkipKind::ModelReference,
                format!("group_characters.character_model_overrides:{group_id}:{first}"),
                crate::LegacyImportSkipReason::MissingModelProfile,
            ),
            skip(
                crate::LegacyImportSkipKind::PersonaReference,
                format!("group_characters.persona_id:{group_id}"),
                crate::LegacyImportSkipReason::MissingPersona,
            ),
            skip(
                crate::LegacyImportSkipKind::PromptReference,
                format!("group_characters.group_chat_prompt_template_id:{group_id}"),
                crate::LegacyImportSkipReason::MissingPrompt,
            ),
            skip(
                crate::LegacyImportSkipKind::LorebookReference,
                format!("group_characters.lorebook_ids:{group_id}:{missing_lorebook}"),
                crate::LegacyImportSkipReason::MissingLorebook,
            ),
            skip(
                crate::LegacyImportSkipKind::SceneReference,
                format!("group_characters.starting_scene.selected_variant_id:{group_id}"),
                crate::LegacyImportSkipReason::MissingSceneVariant,
            ),
        ];
        expected.sort();
        assert_eq!(plan.skipped, expected);
    }

    #[test]
    fn groups_left_undersized_by_pruning_keep_their_history_source() {
        let member = id(80);
        let deleted = id(81);
        let group_id = id(82);
        let plan = plan(vec![
            document(
                LegacyBackupDocumentKind::Characters,
                json!([{"id": member, "name": "Member", "created_at": 1, "updated_at": 1}]),
            ),
            document(
                LegacyBackupDocumentKind::GroupCharacters,
                json!([{
                    "id": group_id,
                    "name": "Pair",
                    "character_ids": format!("[\"{member}\",\"{deleted}\"]"),
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
        ])
        .expect("an undersized stored group remains importable");
        assert_eq!(plan.groups.len(), 1);
        assert_eq!(plan.groups[0].members.len(), 1);
        assert_eq!(plan.groups[0].members[0].character_id.to_string(), member);
        assert!(plan.skipped.contains(&crate::LegacyImportSkip {
            kind: crate::LegacyImportSkipKind::CharacterReference,
            source_key: format!("group_characters.character_ids:{group_id}:{deleted}"),
            reason: crate::LegacyImportSkipReason::MissingCharacter,
        }));
    }

    #[test]
    fn missing_lorebooks_document_prunes_character_and_starter_links_alike() {
        let character_id = id(50);
        let lorebook_id = id(51);
        let plan = plan(vec![
            document(
                LegacyBackupDocumentKind::Characters,
                json!([{
                    "id": character_id,
                    "name": "Mira",
                    "active_lorebook_ids": format!("[\"{lorebook_id}\"]"),
                    "created_at": 1,
                    "updated_at": 1
                }]),
            ),
            document(
                LegacyBackupDocumentKind::ChatTemplates,
                json!([
                    {
                        "id": "starter-a",
                        "character_id": character_id,
                        "name": "Arrival",
                        "lorebook_ids_override": format!("[\"{lorebook_id}\"]"),
                        "created_at": 2,
                        "messages": [{"id": "message-a", "idx": 0, "role": "assistant", "content": "Hi"}]
                    },
                    {
                        "id": "starter-b",
                        "character_id": character_id,
                        "name": "Null override",
                        "lorebook_ids_override": "null",
                        "created_at": 3,
                        "messages": [{"id": "message-b", "idx": 0, "role": "assistant", "content": "Hi"}]
                    }
                ]),
            ),
        ])
        .expect("links to an absent lorebooks document are pruned");
        let character = &plan.characters[0];
        assert!(character.active_lorebook_ids.is_empty());
        let starter = |source_id: &str| {
            character
                .starters
                .iter()
                .find(|starter| starter.source_id == source_id)
                .expect("starter")
        };
        assert_eq!(starter("starter-a").lorebook_ids, Some(Vec::new()));
        assert_eq!(starter("starter-b").lorebook_ids, None);
        assert_eq!(
            plan.configuration.skipped,
            vec![crate::LegacyImportSkip {
                kind: crate::LegacyImportSkipKind::LorebookReference,
                source_key: format!("chat_templates.lorebook_ids_override:starter-a:{lorebook_id}"),
                reason: crate::LegacyImportSkipReason::MissingLorebook,
            }]
        );
        assert_eq!(
            plan.skipped,
            vec![crate::LegacyImportSkip {
                kind: crate::LegacyImportSkipKind::LorebookReference,
                source_key: format!("characters.active_lorebook_ids:{character_id}:{lorebook_id}"),
                reason: crate::LegacyImportSkipReason::MissingLorebook,
            }]
        );
    }
}
