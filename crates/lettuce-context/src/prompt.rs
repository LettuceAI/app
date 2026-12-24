//! Structured prompt programs and their pure renderer.

use lettuce_types::{
    CharacterId, ContentHash, ConversationStarterId, GroupId, Page, PageRequest, PromptDocumentId,
    PromptEntryId, Revision, TimestampMillis,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::lorebook::keyword_matches;

pub const MAX_LABEL_BYTES: usize = lettuce_types::limits::MAX_LABEL_BYTES;
pub const MAX_PROSE_BYTES: usize = lettuce_types::limits::MAX_TEXT_BYTES;
pub const MAX_AUTHORED_BYTES: usize = lettuce_types::limits::MAX_DOCUMENT_BYTES;
pub const MAX_CHILDREN: usize = 50_000;
pub const MAX_CONDITION_DEPTH: usize = 16;
pub const MAX_CONDITION_NODES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum LifecycleStatus {
    #[default]
    Active,
    Archived,
}

/// Restricts a library page to one lifecycle state. `All` means both states;
/// adapters must still apply the filter before taking the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum LifecycleFilter {
    #[default]
    All,
    Active,
    Archived,
}

impl LifecycleFilter {
    #[must_use]
    pub const fn matches(self, status: LifecycleStatus) -> bool {
        match self {
            Self::All => true,
            Self::Active => matches!(status, LifecycleStatus::Active),
            Self::Archived => matches!(status, LifecycleStatus::Archived),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum PromptBehaviorVersion {
    #[default]
    LegacyV1,
    DeterministicV2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum PromptPurpose {
    #[default]
    Undefined,
    DirectChat,
    CompanionChat,
    GroupChatRoleplay,
    DynamicMemorySummarizer,
    DynamicMemoryManager,
    ReplyHelperRoleplay,
    ReplyHelperConversational,
    LorebookEntryWriter,
    LorebookKeywordGenerator,
    LorebookGeneratorPlanner,
    LorebookGeneratorWriter,
    LorebookGeneratorRefine,
    LorebookGeneratorCoherence,
    AvatarGeneration,
    AvatarEditRequest,
    SceneGeneration,
    ScenePromptWriter,
    DesignReferenceWriter,
    CompanionSoulWriter,
    CompanionGrowthcycle,
    CompanionConsolidation,
    /// Catalog-owned fragments that the runtime injects by entry key.
    RuntimeText,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum PromptProvenance {
    BuiltIn {
        key: String,
        seed_version: u32,
        seed_digest: ContentHash,
        authored_digest: ContentHash,
        required: bool,
        protected: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seed_base: Option<PromptSeedBase>,
    },
    User,
    Derived {
        source: PromptDocumentId,
        source_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seed_base: Option<PromptSeedBase>,
    },
    Imported,
}

impl PromptProvenance {
    #[must_use]
    pub const fn seed_base(&self) -> Option<&PromptSeedBase> {
        match self {
            Self::BuiltIn { seed_base, .. } | Self::Derived { seed_base, .. } => seed_base.as_ref(),
            Self::User | Self::Imported => None,
        }
    }

    pub fn set_seed_base(&mut self, base: Option<PromptSeedBase>) {
        if let Self::BuiltIn { seed_base, .. } | Self::Derived { seed_base, .. } = self {
            *seed_base = base;
        }
    }
}

/// For each built-in entry key, the seed content a document last agreed
/// with. It is never read by rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptSeedBase {
    pub built_in_key: String,
    pub entries: Vec<PromptSeedBaseEntry>,
}

/// `entry_id` names the holder of the seed entry in a derived prompt, whose
/// entries carry no built-in keys; built-in prompts find it by key and leave
/// it `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptSeedBaseEntry {
    pub entry_key: String,
    pub entry_id: Option<PromptEntryId>,
    pub seed_entry_digest: ContentHash,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum PromptEntryRole {
    #[default]
    System,
    User,
    Assistant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum PromptEntryPosition {
    #[default]
    Relative,
    InChat,
    Conditional,
    Interval,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PromptEntryImageSlot {
    Character,
    Persona,
    ChatBackground,
    Avatar,
    References,
    Cast,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum PromptEntryPayload {
    ImageSlot { slot: PromptEntryImageSlot },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum PromptEntryChatMode {
    #[default]
    Direct,
    Group,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum PromptEntryInfoSource {
    #[default]
    Messages,
    Memory,
    Mixed,
}

/// The scene image protocol variant a chat asks for: protocol entries are
/// kept only when scene generation is on and resolved a model, and only the
/// variant of that model (local or remote).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SceneImageProtocolKind {
    Remote,
    Local,
}

/// The direct-chat prompt entries with these ids are kept only when scene
/// generation is on and resolved a model of the same variant; imported
/// copies carry that rule as a condition. Other purposes never run the
/// filter.
#[must_use]
pub fn legacy_scene_protocol_conditions(
    purpose: PromptPurpose,
    legacy_entry_id: &str,
    conditions: Option<PromptEntryCondition>,
) -> Option<PromptEntryCondition> {
    let value = match legacy_entry_id {
        _ if !matches!(
            purpose,
            PromptPurpose::DirectChat | PromptPurpose::CompanionChat
        ) =>
        {
            return conditions;
        }
        "entry_scene_image_protocol" => SceneImageProtocolKind::Remote,
        "entry_scene_image_protocol_local" => SceneImageProtocolKind::Local,
        _ => return conditions,
    };
    Some(PromptEntryCondition::All {
        conditions: conditions
            .into_iter()
            .chain([PromptEntryCondition::SceneImageProtocol { value }])
            .collect(),
    })
}

/// The closed condition vocabulary used by prompt entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum PromptEntryCondition {
    ChatMode { value: PromptEntryChatMode },
    InfoSource { value: PromptEntryInfoSource },
    SceneGenerationEnabled { value: bool },
    AvatarGenerationEnabled { value: bool },
    IsLocalImageGenerationModel { value: bool },
    IsSceneGenerationLocalImageModel { value: bool },
    SceneImageProtocol { value: SceneImageProtocolKind },
    HasScene { value: bool },
    HasSceneDirection { value: bool },
    HasPersona { value: bool },
    MessageCountAtLeast { value: u32 },
    ParticipantCountAtLeast { value: u32 },
    KeywordAny { values: Vec<String> },
    KeywordAll { values: Vec<String> },
    KeywordNone { values: Vec<String> },
    DynamicMemoryEnabled { value: bool },
    HasMemorySummary { value: bool },
    HasKeyMemories { value: bool },
    HasLorebookContent { value: bool },
    DoesAuthorNoteExists { value: bool },
    HasActiveScheduledNote { value: bool },
    HasSubjectDescription { value: bool },
    HasCurrentDescription { value: bool },
    HasCharacterReferenceImages { value: bool },
    HasChatBackground { value: bool },
    HasPersonaReferenceImages { value: bool },
    HasCharacterReferenceText { value: bool },
    HasPersonaReferenceText { value: bool },
    InputScopeAny { values: Vec<String> },
    OutputScopeAny { values: Vec<String> },
    ProviderIdAny { values: Vec<String> },
    ReasoningEnabled { value: bool },
    VisionEnabled { value: bool },
    IsTimeAwarenessEnabled { value: bool },
    IsCompanionMode { value: bool },
    All { conditions: Vec<Self> },
    Any { conditions: Vec<Self> },
    Not { condition: Box<Self> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptEntry {
    pub id: PromptEntryId,
    /// Stable identity for a catalog-owned built-in entry. User-authored
    /// entries are always `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built_in_entry_key: Option<String>,
    pub name: String,
    pub role: PromptEntryRole,
    pub content: String,
    pub enabled: bool,
    pub injection_position: PromptEntryPosition,
    pub depth: u32,
    pub conditional_min_messages: Option<u32>,
    pub interval_turns: Option<u32>,
    /// A system entry runs even when disabled.
    pub system_prompt: bool,
    pub conditions: Option<PromptEntryCondition>,
    pub payload: Option<PromptEntryPayload>,
}

impl Default for PromptEntry {
    fn default() -> Self {
        Self {
            id: PromptEntryId::new(),
            built_in_entry_key: None,
            name: String::new(),
            role: PromptEntryRole::System,
            content: String::new(),
            enabled: true,
            injection_position: PromptEntryPosition::Relative,
            depth: 0,
            conditional_min_messages: None,
            interval_turns: None,
            system_prompt: false,
            conditions: None,
            payload: None,
        }
    }
}

/// Authored entry data. Identity, parent ownership, ordinal, revision, and
/// timestamps are assigned by the context adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptEntryDraft {
    /// Set only by built-in seed definitions. Normal repository mutations must
    /// leave this unset; adapters retain an existing built-in key on update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built_in_entry_key: Option<String>,
    pub name: String,
    pub role: PromptEntryRole,
    pub content: String,
    pub enabled: bool,
    pub injection_position: PromptEntryPosition,
    pub depth: u32,
    pub conditional_min_messages: Option<u32>,
    pub interval_turns: Option<u32>,
    pub system_prompt: bool,
    pub conditions: Option<PromptEntryCondition>,
    pub payload: Option<PromptEntryPayload>,
}

/// One entry of a whole-document edit: an existing entry by id, or a new
/// one when `entry_id` is `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptEntryEdit {
    pub entry_id: Option<PromptEntryId>,
    pub draft: PromptEntryDraft,
}

impl PromptEntryDraft {
    pub fn validate(&self) -> Result<(), PromptValidationError> {
        PromptEntry {
            id: PromptEntryId::new(),
            built_in_entry_key: self.built_in_entry_key.clone(),
            name: self.name.clone(),
            role: self.role,
            content: self.content.clone(),
            enabled: self.enabled,
            injection_position: self.injection_position,
            depth: self.depth,
            conditional_min_messages: self.conditional_min_messages,
            interval_turns: self.interval_turns,
            system_prompt: self.system_prompt,
            conditions: self.conditions.clone(),
            payload: self.payload.clone(),
        }
        .validate()
    }
}

#[derive(Serialize)]
struct CanonicalAuthoredEntry<'a> {
    name: &'a str,
    role: PromptEntryRole,
    content: &'a str,
    enabled: bool,
    injection_position: PromptEntryPosition,
    depth: u32,
    conditional_min_messages: Option<u32>,
    interval_turns: Option<u32>,
    system_prompt: bool,
    conditions: &'a Option<PromptEntryCondition>,
    payload: &'a Option<PromptEntryPayload>,
}

impl PromptEntryDraft {
    /// Digest of the authored fields only: never the built-in key, identity
    /// or position.
    #[must_use]
    pub fn authored_digest(&self) -> ContentHash {
        let bytes = serde_json::to_vec(&CanonicalAuthoredEntry {
            name: &self.name,
            role: self.role,
            content: &self.content,
            enabled: self.enabled,
            injection_position: self.injection_position,
            depth: self.depth,
            conditional_min_messages: self.conditional_min_messages,
            interval_turns: self.interval_turns,
            system_prompt: self.system_prompt,
            conditions: &self.conditions,
            payload: &self.payload,
        })
        .expect("authored entry fields always serialize");
        ContentHash::parse(blake3::hash(&bytes).to_hex().to_string())
            .expect("blake3 always produces a 64-character hexadecimal digest")
    }
}

impl PromptEntryDraft {
    #[must_use]
    pub fn into_entry(self, id: PromptEntryId) -> PromptEntry {
        PromptEntry {
            id,
            built_in_entry_key: self.built_in_entry_key,
            name: self.name,
            role: self.role,
            content: self.content,
            enabled: self.enabled,
            injection_position: self.injection_position,
            depth: self.depth,
            conditional_min_messages: self.conditional_min_messages,
            interval_turns: self.interval_turns,
            system_prompt: self.system_prompt,
            conditions: self.conditions,
            payload: self.payload,
        }
    }
}

impl PromptEntry {
    #[must_use]
    pub fn authored_digest(&self) -> ContentHash {
        PromptEntryDraft::from(self.clone()).authored_digest()
    }
}

impl From<PromptEntry> for PromptEntryDraft {
    fn from(entry: PromptEntry) -> Self {
        Self {
            built_in_entry_key: entry.built_in_entry_key,
            name: entry.name,
            role: entry.role,
            content: entry.content,
            enabled: entry.enabled,
            injection_position: entry.injection_position,
            depth: entry.depth,
            conditional_min_messages: entry.conditional_min_messages,
            interval_turns: entry.interval_turns,
            system_prompt: entry.system_prompt,
            conditions: entry.conditions,
            payload: entry.payload,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum PromptEntryInsertionTarget {
    Append,
    At(usize),
}

/// Entry mutations are deliberately explicit. Add allocates a fresh typed ID;
/// update/remove/reorder require an existing ID; replace replaces the complete
/// ordered set and allocates identities for its drafts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum PromptEntryMutation {
    Add {
        draft: PromptEntryDraft,
        target: PromptEntryInsertionTarget,
    },
    Update {
        entry_id: PromptEntryId,
        draft: PromptEntryDraft,
    },
    Remove {
        entry_id: PromptEntryId,
    },
    Replace {
        drafts: Vec<PromptEntryDraft>,
    },
    Reorder {
        entry_id: PromptEntryId,
        target_index: usize,
    },
}

impl PromptEntryMutation {
    pub fn validate(&self) -> Result<(), PromptValidationError> {
        match self {
            Self::Add { draft, .. } => {
                draft.validate()?;
                if draft.built_in_entry_key.is_some() {
                    return Err(PromptValidationError::BuiltInEntryKeyNotAllowed);
                }
                Ok(())
            }
            Self::Update { draft, .. } => draft.validate(),
            Self::Replace { drafts } => {
                for draft in drafts {
                    draft.validate()?;
                    if draft.built_in_entry_key.is_some() {
                        return Err(PromptValidationError::BuiltInEntryKeyNotAllowed);
                    }
                }
                Ok(())
            }
            Self::Remove { .. } | Self::Reorder { .. } => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptDocument {
    pub id: PromptDocumentId,
    pub status: LifecycleStatus,
    pub name: String,
    pub purpose: PromptPurpose,
    /// The structured entries are the sole operational authority. Imported
    /// text is converted by transfer adapters and is not a second live field.
    pub entries: Vec<PromptEntry>,
    /// Consumer-specific condensation is performed by later conversation
    /// assembly. The generic renderer preserves this flag but never condenses.
    pub condense: bool,
    pub behavior_version: PromptBehaviorVersion,
    pub provenance: PromptProvenance,
    pub revision: Revision,
    pub created_at: TimestampMillis,
    pub updated_at: TimestampMillis,
}

/// Immutable prompt input carried by a conversation launch snapshot.
///
/// Unlike [`PromptDocument`], this type has no lifecycle, provenance, or live
/// timestamps. It is the complete snapshot-native input needed by the pure
/// renderer and therefore cannot imply a live prompt-library row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptSnapshot {
    pub id: PromptDocumentId,
    pub revision: Revision,
    pub purpose: PromptPurpose,
    pub behavior_version: PromptBehaviorVersion,
    pub condense: bool,
    pub entries: Vec<PromptEntry>,
}

impl PromptSnapshot {
    pub fn validate(&self) -> Result<(), PromptValidationError> {
        if self.revision.get() == 0 {
            return Err(PromptValidationError::ZeroRevision);
        }
        let mut ids = std::collections::HashSet::with_capacity(self.entries.len());
        let mut built_in_keys = std::collections::HashSet::with_capacity(self.entries.len());
        for entry in &self.entries {
            if !ids.insert(entry.id) {
                return Err(PromptValidationError::DuplicateEntry(entry.id));
            }
            if let Some(key) = &entry.built_in_entry_key
                && !built_in_keys.insert(key.clone())
            {
                return Err(PromptValidationError::DuplicateBuiltInEntryKey(key.clone()));
            }
            entry.validate()?;
        }
        let encoded =
            serde_json::to_vec(self).map_err(|error| PromptValidationError::Serialization {
                reason: error.to_string(),
            })?;
        if encoded.len() > MAX_AUTHORED_BYTES {
            return Err(PromptValidationError::AuthoredPayloadTooLarge);
        }
        Ok(())
    }
}

/// Adapter-owned fields are intentionally absent. A repository validates this
/// draft, allocates the document and entry identities, and stamps provenance,
/// ordering, revision, and timestamps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptMetadataDraft {
    pub name: String,
    pub purpose: PromptPurpose,
    pub condense: bool,
    pub behavior_version: PromptBehaviorVersion,
}

impl PromptMetadataDraft {
    pub fn validate(&self) -> Result<(), PromptValidationError> {
        validate_label(&self.name, "prompt name")?;
        if self.purpose == PromptPurpose::Undefined {
            return Err(PromptValidationError::UndefinedPurpose);
        }
        Ok(())
    }
}

/// Name used by context assembly plans for the structured operational form.
pub type PromptProgram = PromptDocument;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PromptValidationError {
    #[error("{field} must not be blank")]
    Blank { field: &'static str },
    #[error("{field} exceeds the 1 KiB encoded limit")]
    LabelTooLarge { field: &'static str },
    #[error("{field} exceeds the 1 MiB limit")]
    ProseTooLarge { field: &'static str },
    #[error("prompt contains duplicate entry id {0}")]
    DuplicateEntry(PromptEntryId),
    #[error("prompt authored payload exceeds 8 MiB")]
    AuthoredPayloadTooLarge,
    #[error("condition AST exceeds depth {0}")]
    ConditionTooDeep(usize),
    #[error("condition AST exceeds {0} nodes")]
    TooManyConditionNodes(usize),
    #[error("interval injection requires a non-zero interval")]
    InvalidInterval,
    #[error("condition values exceed the ordered collection limit")]
    TooManyConditionValues,
    #[error("condition value exceeds the 1 KiB limit")]
    ConditionValueTooLarge,
    #[error("built-in prompt provenance requires a non-blank key")]
    InvalidBuiltInKey,
    #[error("built-in prompt entry key is invalid")]
    InvalidBuiltInEntryKey,
    #[error("built-in prompt entry key cannot be supplied by a normal mutation")]
    BuiltInEntryKeyNotAllowed,
    #[error("prompt contains duplicate built-in entry key {0}")]
    DuplicateBuiltInEntryKey(String),
    #[error("built-in entry keys are only valid on built-in prompts")]
    BuiltInEntryKeyOnNonBuiltInPrompt,
    #[error("derived prompt provenance requires a source different from the document")]
    InvalidDerivedSource,
    #[error("built-in update choice is missing for entry {0}")]
    MissingBuiltInUpdateChoice(String),
    #[error("prompt revision must be at least one")]
    ZeroRevision,
    #[error("prompt purpose must be explicit")]
    UndefinedPurpose,
    #[error("prompt created_at must not be later than updated_at")]
    InvalidTimestampOrder,
    #[error("built-in prompt seed version must be non-zero")]
    ZeroSeedVersion,
    #[error("prompt could not be serialized for validation: {reason}")]
    Serialization { reason: String },
}

pub(crate) fn validate_label(
    value: &str,
    field: &'static str,
) -> Result<(), PromptValidationError> {
    if value.trim().is_empty() {
        return Err(PromptValidationError::Blank { field });
    }
    validate_optional_label(value, field)
}

pub(crate) fn validate_optional_label(
    value: &str,
    field: &'static str,
) -> Result<(), PromptValidationError> {
    if value.len() > MAX_LABEL_BYTES {
        return Err(PromptValidationError::LabelTooLarge { field });
    }
    Ok(())
}

pub(crate) fn validate_prose(
    value: &str,
    field: &'static str,
) -> Result<(), PromptValidationError> {
    if value.len() > MAX_PROSE_BYTES {
        Err(PromptValidationError::ProseTooLarge { field })
    } else {
        Ok(())
    }
}

fn validate_entry_key(value: &str) -> Result<(), PromptValidationError> {
    if value != value.trim() {
        return Err(PromptValidationError::InvalidBuiltInEntryKey);
    }
    validate_label(value, "built-in entry key")
        .map_err(|_| PromptValidationError::InvalidBuiltInEntryKey)
}

impl PromptEntryCondition {
    pub fn validate(&self) -> Result<(), PromptValidationError> {
        let (depth, nodes) = self.shape(1)?;
        if depth > MAX_CONDITION_DEPTH {
            return Err(PromptValidationError::ConditionTooDeep(MAX_CONDITION_DEPTH));
        }
        if nodes > MAX_CONDITION_NODES {
            return Err(PromptValidationError::TooManyConditionNodes(
                MAX_CONDITION_NODES,
            ));
        }
        Ok(())
    }

    fn shape(&self, depth: usize) -> Result<(usize, usize), PromptValidationError> {
        let list = |values: &[String]| -> Result<(), PromptValidationError> {
            if values.len() > MAX_CHILDREN {
                return Err(PromptValidationError::TooManyConditionValues);
            }
            if values.iter().any(|value| value.len() > MAX_LABEL_BYTES) {
                return Err(PromptValidationError::ConditionValueTooLarge);
            }
            Ok(())
        };
        let mut max_depth = depth;
        let mut nodes = 1;
        match self {
            Self::KeywordAny { values }
            | Self::KeywordAll { values }
            | Self::KeywordNone { values }
            | Self::InputScopeAny { values }
            | Self::OutputScopeAny { values }
            | Self::ProviderIdAny { values } => list(values)?,
            Self::All { conditions } | Self::Any { conditions } => {
                if conditions.len() > MAX_CHILDREN {
                    return Err(PromptValidationError::TooManyConditionValues);
                }
                for condition in conditions {
                    let (child_depth, child_nodes) = condition.shape(depth + 1)?;
                    max_depth = max_depth.max(child_depth);
                    nodes += child_nodes;
                }
            }
            Self::Not { condition } => {
                let (child_depth, child_nodes) = condition.shape(depth + 1)?;
                max_depth = max_depth.max(child_depth);
                nodes += child_nodes;
            }
            _ => {}
        }
        Ok((max_depth, nodes))
    }
}

impl PromptEntry {
    pub fn validate(&self) -> Result<(), PromptValidationError> {
        validate_label(&self.name, "entry name")?;
        validate_prose(&self.content, "entry content")?;
        if let Some(key) = &self.built_in_entry_key {
            validate_entry_key(key)?;
        }
        if self.injection_position == PromptEntryPosition::Interval
            && self.interval_turns.unwrap_or_default() == 0
        {
            return Err(PromptValidationError::InvalidInterval);
        }
        if let Some(condition) = &self.conditions {
            condition.validate()?;
        }
        Ok(())
    }
}

impl PromptDocument {
    pub fn validate(&self) -> Result<(), PromptValidationError> {
        validate_label(&self.name, "prompt name")?;
        if self.revision.get() == 0 {
            return Err(PromptValidationError::ZeroRevision);
        }
        if self.created_at > self.updated_at {
            return Err(PromptValidationError::InvalidTimestampOrder);
        }
        let mut ids = std::collections::HashSet::with_capacity(self.entries.len());
        let mut built_in_keys = std::collections::HashSet::with_capacity(self.entries.len());
        for entry in &self.entries {
            if !ids.insert(entry.id) {
                return Err(PromptValidationError::DuplicateEntry(entry.id));
            }
            if let Some(key) = &entry.built_in_entry_key
                && !built_in_keys.insert(key.clone())
            {
                return Err(PromptValidationError::DuplicateBuiltInEntryKey(key.clone()));
            }
            entry.validate()?;
        }
        match &self.provenance {
            PromptProvenance::BuiltIn {
                key, seed_version, ..
            } => {
                if key.trim().is_empty() {
                    return Err(PromptValidationError::InvalidBuiltInKey);
                }
                if *seed_version == 0 {
                    return Err(PromptValidationError::ZeroSeedVersion);
                }
            }
            _ if !built_in_keys.is_empty() => {
                return Err(PromptValidationError::BuiltInEntryKeyOnNonBuiltInPrompt);
            }
            PromptProvenance::Derived {
                source,
                source_name,
                ..
            } if *source == self.id || source_name.trim().is_empty() => {
                return Err(PromptValidationError::InvalidDerivedSource);
            }
            _ => {}
        }
        let encoded =
            serde_json::to_vec(self).map_err(|error| PromptValidationError::Serialization {
                reason: error.to_string(),
            })?;
        if encoded.len() > MAX_AUTHORED_BYTES {
            return Err(PromptValidationError::AuthoredPayloadTooLarge);
        }
        Ok(())
    }
}

/// One entry-level difference between a prompt and the current built-in seed
/// it was based on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptBuiltInChange {
    /// New in the built-in, or changed in it after the user removed the entry.
    Added {
        entry_key: String,
        new: PromptEntryDraft,
    },
    /// The built-in changed and the user did not touch the entry.
    Updated {
        entry_key: String,
        current: PromptEntry,
        new: PromptEntryDraft,
    },
    /// The built-in changed and the user's entry differs from what it was.
    Conflict {
        entry_key: String,
        current: PromptEntry,
        new: PromptEntryDraft,
    },
    /// The built-in no longer has the entry.
    Removed {
        entry_key: String,
        current: PromptEntry,
    },
}

impl PromptBuiltInChange {
    #[must_use]
    pub fn entry_key(&self) -> &str {
        match self {
            Self::Added { entry_key, .. }
            | Self::Updated { entry_key, .. }
            | Self::Conflict { entry_key, .. }
            | Self::Removed { entry_key, .. } => entry_key,
        }
    }
}

impl PromptDocument {
    /// The entry that holds a built-in entry key: by its built-in key in a
    /// built-in prompt, by the id recorded in the seed base in a derived one.
    #[must_use]
    pub fn entry_for_seed_key(&self, key: &str) -> Option<&PromptEntry> {
        match &self.provenance {
            PromptProvenance::BuiltIn { .. } => self
                .entries
                .iter()
                .find(|entry| entry.built_in_entry_key.as_deref() == Some(key)),
            PromptProvenance::Derived {
                seed_base: Some(base),
                ..
            } => {
                let id = base
                    .entries
                    .iter()
                    .find(|entry| entry.entry_key == key)?
                    .entry_id?;
                self.entries.iter().find(|entry| entry.id == id)
            }
            _ => None,
        }
    }
}

/// What the seed changed since the document last agreed with it. Empty when
/// the document has no seed base for this seed.
#[must_use]
pub fn built_in_update(
    document: &PromptDocument,
    seed: &BuiltInPromptSeed,
) -> Vec<PromptBuiltInChange> {
    let Some(base) = document
        .provenance
        .seed_base()
        .filter(|base| seed.is_named(&base.built_in_key))
    else {
        return Vec::new();
    };
    let find_base = |key: &str| base.entries.iter().find(|entry| entry.entry_key == key);
    let mut changes = Vec::new();
    for new in &seed.entries {
        let Some(key) = new.built_in_entry_key.as_deref() else {
            continue;
        };
        let new_digest = new.authored_digest();
        let base_entry = find_base(key);
        let current = document.entry_for_seed_key(key);
        let current_digest = current.map(PromptEntry::authored_digest);
        if current_digest.as_ref() == Some(&new_digest)
            || base_entry.is_some_and(|entry| entry.seed_entry_digest == new_digest)
        {
            continue;
        }
        let entry_key = key.to_owned();
        let new = new.clone();
        changes.push(match current {
            None => PromptBuiltInChange::Added { entry_key, new },
            Some(current)
                if base_entry.is_some_and(|entry| {
                    Some(&entry.seed_entry_digest) == current_digest.as_ref()
                }) =>
            {
                PromptBuiltInChange::Updated {
                    entry_key,
                    current: current.clone(),
                    new,
                }
            }
            Some(current) => PromptBuiltInChange::Conflict {
                entry_key,
                current: current.clone(),
                new,
            },
        });
    }
    for entry in &base.entries {
        let in_seed = seed
            .entries
            .iter()
            .any(|new| new.built_in_entry_key.as_deref() == Some(entry.entry_key.as_str()));
        if !in_seed && let Some(current) = document.entry_for_seed_key(&entry.entry_key) {
            changes.push(PromptBuiltInChange::Removed {
                entry_key: entry.entry_key.clone(),
                current: current.clone(),
            });
        }
    }
    changes
}

/// Immutable facts used to evaluate all condition variants, including the
/// scheduled-note rule and the lorebook keyword matcher.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PromptConditionContext {
    pub chat_mode: PromptEntryChatMode,
    pub info_source: PromptEntryInfoSource,
    pub scene_generation_enabled: bool,
    pub avatar_generation_enabled: bool,
    pub is_local_image_generation_model: bool,
    pub is_scene_generation_local_image_model: bool,
    pub scene_image_protocol: Option<SceneImageProtocolKind>,
    pub has_scene: bool,
    pub has_scene_direction: bool,
    pub has_persona: bool,
    pub message_count: usize,
    pub participant_count: usize,
    pub recent_text: String,
    pub dynamic_memory_enabled: bool,
    pub has_memory_summary: bool,
    pub has_key_memories: bool,
    pub has_lorebook_content: bool,
    pub does_author_note_exists: bool,
    pub has_active_scheduled_note: bool,
    pub has_subject_description: bool,
    pub has_current_description: bool,
    pub has_character_reference_images: bool,
    pub has_chat_background: bool,
    pub has_persona_reference_images: bool,
    pub has_character_reference_text: bool,
    pub has_persona_reference_text: bool,
    pub input_scopes: Vec<String>,
    pub output_scopes: Vec<String>,
    pub provider_id: Option<String>,
    pub reasoning_enabled: bool,
    pub vision_enabled: bool,
    pub time_awareness_enabled: bool,
    pub companion_mode_enabled: bool,
}

pub fn matches_condition(
    condition: &PromptEntryCondition,
    context: &PromptConditionContext,
) -> bool {
    match condition {
        PromptEntryCondition::ChatMode { value } => *value == context.chat_mode,
        PromptEntryCondition::InfoSource { value } => *value == context.info_source,
        PromptEntryCondition::SceneGenerationEnabled { value } => {
            *value == context.scene_generation_enabled
        }
        PromptEntryCondition::AvatarGenerationEnabled { value } => {
            *value == context.avatar_generation_enabled
        }
        PromptEntryCondition::IsLocalImageGenerationModel { value } => {
            *value == context.is_local_image_generation_model
        }
        PromptEntryCondition::IsSceneGenerationLocalImageModel { value } => {
            *value == context.is_scene_generation_local_image_model
        }
        PromptEntryCondition::SceneImageProtocol { value } => {
            context.scene_image_protocol == Some(*value)
        }
        PromptEntryCondition::HasScene { value } => *value == context.has_scene,
        PromptEntryCondition::HasSceneDirection { value } => *value == context.has_scene_direction,
        PromptEntryCondition::HasPersona { value } => *value == context.has_persona,
        PromptEntryCondition::MessageCountAtLeast { value } => {
            context.message_count >= *value as usize
        }
        PromptEntryCondition::ParticipantCountAtLeast { value } => {
            context.participant_count >= *value as usize
        }
        PromptEntryCondition::KeywordAny { values } => values
            .iter()
            .any(|value| keyword_matches(value, &context.recent_text, false).unwrap_or(false)),
        PromptEntryCondition::KeywordAll { values } => {
            let values = values
                .iter()
                .map(String::as_str)
                .filter(|v| !v.trim().is_empty());
            let collected: Vec<_> = values.collect();
            !collected.is_empty()
                && collected.iter().all(|value| {
                    keyword_matches(value, &context.recent_text, false).unwrap_or(false)
                })
        }
        PromptEntryCondition::KeywordNone { values } => !values
            .iter()
            .any(|value| keyword_matches(value, &context.recent_text, false).unwrap_or(false)),
        PromptEntryCondition::DynamicMemoryEnabled { value } => {
            *value == context.dynamic_memory_enabled
        }
        PromptEntryCondition::HasMemorySummary { value } => *value == context.has_memory_summary,
        PromptEntryCondition::HasKeyMemories { value } => *value == context.has_key_memories,
        PromptEntryCondition::HasLorebookContent { value } => {
            *value == context.has_lorebook_content
        }
        PromptEntryCondition::DoesAuthorNoteExists { value } => {
            *value == context.does_author_note_exists
        }
        PromptEntryCondition::HasActiveScheduledNote { value } => {
            (context.companion_mode_enabled || context.has_active_scheduled_note)
                && *value == context.has_active_scheduled_note
        }
        PromptEntryCondition::HasSubjectDescription { value } => {
            *value == context.has_subject_description
        }
        PromptEntryCondition::HasCurrentDescription { value } => {
            *value == context.has_current_description
        }
        PromptEntryCondition::HasCharacterReferenceImages { value } => {
            *value == context.has_character_reference_images
        }
        PromptEntryCondition::HasChatBackground { value } => *value == context.has_chat_background,
        PromptEntryCondition::HasPersonaReferenceImages { value } => {
            *value == context.has_persona_reference_images
        }
        PromptEntryCondition::HasCharacterReferenceText { value } => {
            *value == context.has_character_reference_text
        }
        PromptEntryCondition::HasPersonaReferenceText { value } => {
            *value == context.has_persona_reference_text
        }
        PromptEntryCondition::InputScopeAny { values } => {
            scope_matches(values, &context.input_scopes)
        }
        PromptEntryCondition::OutputScopeAny { values } => {
            scope_matches(values, &context.output_scopes)
        }
        PromptEntryCondition::ProviderIdAny { values } => {
            context.provider_id.as_ref().is_some_and(|id| {
                values
                    .iter()
                    .any(|value| !value.trim().is_empty() && value.eq_ignore_ascii_case(id.trim()))
            })
        }
        PromptEntryCondition::ReasoningEnabled { value } => *value == context.reasoning_enabled,
        PromptEntryCondition::VisionEnabled { value } => *value == context.vision_enabled,
        PromptEntryCondition::IsTimeAwarenessEnabled { value } => {
            *value == context.time_awareness_enabled
        }
        PromptEntryCondition::IsCompanionMode { value } => *value == context.companion_mode_enabled,
        PromptEntryCondition::All { conditions } => conditions
            .iter()
            .all(|item| matches_condition(item, context)),
        PromptEntryCondition::Any { conditions } => {
            !conditions.is_empty()
                && conditions
                    .iter()
                    .any(|item| matches_condition(item, context))
        }
        PromptEntryCondition::Not { condition } => !matches_condition(condition, context),
    }
}

fn scope_matches(values: &[String], scopes: &[String]) -> bool {
    values.iter().any(|value| {
        let wanted = value.trim();
        !wanted.is_empty()
            && scopes
                .iter()
                .any(|scope| scope.trim().eq_ignore_ascii_case(wanted))
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PromptRenderValues {
    pub character_name: String,
    pub character_description: String,
    pub persona_name: String,
    pub persona_description: String,
    pub scene: String,
    pub scene_direction: String,
    pub lorebook: String,
    pub author_note: String,
    pub context_summary: String,
    pub key_memories: String,
    pub content_rules: String,
    pub user_name: String,
    pub user_description: String,
    pub ai_name: String,
    pub ai_description: String,
    /// Purpose-specific values use a closed vocabulary; callers cannot inject
    /// arbitrary placeholder names into the renderer.
    pub purpose_values: BTreeMap<PromptVariable, String>,
}

/// The complete placeholder vocabulary accepted by this renderer.
/// Values unavailable for a particular purpose deliberately render empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PromptVariable {
    CompanionState,
    CompanionMemberRelationships,
    CompanionPerspectiveMemories,
    CompanionPrivateMemories,
    RecalledSummaries,
    ScheduledNotes,
    GroupCharacters,
    GroupCompanionMembers,
    GroupCompanionHeard,
    PreviousSummary,
    Character,
    MaxEntries,
    CurrentMemoryTokens,
    HotTokenBudget,
    CurrentDraft,
    LorebookName,
    CharacterName,
    SessionTitle,
    SelectedMessages,
    MemorySummary,
    SelectedMemories,
    DirectionPrompt,
    ExistingEntries,
    EntryTitle,
    EntryContent,
    ExistingKeywords,
    Brief,
    TargetCount,
    SourceExcerpts,
    Outline,
    EntryCategory,
    EntryProposedKeys,
    EntryRationale,
    RelevantExcerpts,
    EntryKeywords,
    EntryAlwaysActive,
    UserFeedback,
    DraftedEntries,
    AvatarSubjectName,
    AvatarSubjectDescription,
    AvatarRequest,
    CurrentAvatarPrompt,
    EditRequest,
    RecentMessages,
    SceneRequest,
    SubjectName,
    SubjectDescription,
    SubjectRole,
    CurrentDescription,
    CharacterDefinition,
    CharacterDescription,
    OpeningContext,
    CurrentSoul,
    UserNotes,
    CompanionName,
    ChangeableCategories,
    CurrentGrowth,
    NewMemories,
    AuthoredCore,
    CurrentCore,
    AccumulatedGrowth,
    Date,
    DateFull,
    Weekday,
    TimeHour,
    TimeMinute,
    TimeSecond,
    TimeFull,
    Time12HourFormat,
    TimeTimezone,
    TimeTimezoneName,
    DatetimeIso,
    CharacterReferenceText,
    PersonaReferenceText,
    ChatBackgroundReferenceText,
    CharacterImage,
    PersonaImage,
    ChatBackgroundImage,
    AvatarImage,
    ReferenceImages,
    CharacterLoraKeywords,
    PersonaLoraKeywords,
    SceneCast,
    SceneCastLoraKeywords,
    CastImage,
    ImageModelInstructions,
    RegenerateGuidance,
    SelectionParticipants,
    SelectionRecentMessages,
    SelectionUserMessage,
    MutedParticipants,
    ParticipantName,
    ParticipantId,
    ParticipantDefinition,
    ParticipantSummary,
    ParticipantMessages,
    ParticipantShare,
    ParticipantTurnsAgo,
    SpeakerName,
    MessageText,
    ItemNumber,
    MessageRole,
    MemoryText,
    EntryIndex,
    ExcerptSourceId,
    ExcerptLabel,
    ExcerptContent,
    InteractionCount,
    CompanionMemberName,
    ClosenessBand,
    TrustBand,
    AffectionBand,
    TensionBand,
    ClosenessScore,
    TrustScore,
    AffectionScore,
    TensionScore,
    EmotionList,
    EmotionLabel,
    EmotionStrength,
    EmotionDrivers,
    // Kept for entries an edited copy of an older catalog still holds; nothing fills it.
    EmotionPercent,
    ContinuityEpisode,
    SoulValue,
    // Kept like EmotionPercent.
    ActiveSignals,
    NoteText,
    SoulLabel,
    SoulCategory,
    FactId,
    FactPolicy,
    FactSlot,
    FactConfidence,
    FactWeight,
    FactLocked,
    MemoryObserved,
    ObservedTime,
    ObservedRelative,
    ElapsedCount,
    ElapsedUnit,
    TargetLabel,
    DraftState,
    DraftName,
    TextChars,
    TextQuote,
    TextPreview,
    DraftItemId,
    ToolName,
    ToolError,
    ToolDescription,
    ToolArguments,
    ToolSchemaSummary,
    MemoryCategories,
    MemoryId,
    MemoryCategory,
    DuplicateCosine,
    DuplicateThreshold,
    RangeEnd,
    ReferenceRange,
    ReferenceSource,
    OtherSubjectName,
    SpeechLanguage,
    SpeechHints,
    SpeechInstructions,
    SpeechText,
}

impl PromptVariable {
    const fn placeholder(self) -> &'static str {
        match self {
            Self::CompanionState => "{{companion_state}}",
            Self::CompanionMemberRelationships => "{{companion_member_relationships}}",
            Self::CompanionPerspectiveMemories => "{{companion_perspective_memories}}",
            Self::CompanionPrivateMemories => "{{companion_private_memories}}",
            Self::RecalledSummaries => "{{recalled_summaries}}",
            Self::ScheduledNotes => "{{scheduled_notes}}",
            Self::GroupCharacters => "{{group_characters}}",
            Self::GroupCompanionMembers => "{{group_companion_members}}",
            Self::GroupCompanionHeard => "{{group_companion_heard}}",
            Self::PreviousSummary => "{{prev_summary}}",
            Self::Character => "{{character}}",
            Self::MaxEntries => "{{max_entries}}",
            Self::CurrentMemoryTokens => "{{current_memory_tokens}}",
            Self::HotTokenBudget => "{{hot_token_budget}}",
            Self::CurrentDraft => "{{current_draft}}",
            Self::LorebookName => "{{lorebook_name}}",
            Self::CharacterName => "{{character_name}}",
            Self::SessionTitle => "{{session_title}}",
            Self::SelectedMessages => "{{selected_messages}}",
            Self::MemorySummary => "{{memory_summary}}",
            Self::SelectedMemories => "{{selected_memories}}",
            Self::DirectionPrompt => "{{direction_prompt}}",
            Self::ExistingEntries => "{{existing_entries}}",
            Self::EntryTitle => "{{entry_title}}",
            Self::EntryContent => "{{entry_content}}",
            Self::ExistingKeywords => "{{existing_keywords}}",
            Self::Brief => "{{brief}}",
            Self::TargetCount => "{{target_count}}",
            Self::SourceExcerpts => "{{source_excerpts}}",
            Self::Outline => "{{outline}}",
            Self::EntryCategory => "{{entry_category}}",
            Self::EntryProposedKeys => "{{entry_proposed_keys}}",
            Self::EntryRationale => "{{entry_rationale}}",
            Self::RelevantExcerpts => "{{relevant_excerpts}}",
            Self::EntryKeywords => "{{entry_keywords}}",
            Self::EntryAlwaysActive => "{{entry_always_active}}",
            Self::UserFeedback => "{{user_feedback}}",
            Self::DraftedEntries => "{{drafted_entries}}",
            Self::AvatarSubjectName => "{{avatar_subject_name}}",
            Self::AvatarSubjectDescription => "{{avatar_subject_description}}",
            Self::AvatarRequest => "{{avatar_request}}",
            Self::CurrentAvatarPrompt => "{{current_avatar_prompt}}",
            Self::EditRequest => "{{edit_request}}",
            Self::RecentMessages => "{{recent_messages}}",
            Self::SceneRequest => "{{scene_request}}",
            Self::SubjectName => "{{subject_name}}",
            Self::SubjectDescription => "{{subject_description}}",
            Self::SubjectRole => "{{subject_role}}",
            Self::CurrentDescription => "{{current_description}}",
            Self::CharacterDefinition => "{{char.definition}}",
            Self::CharacterDescription => "{{char.description}}",
            Self::OpeningContext => "{{opening_context}}",
            Self::CurrentSoul => "{{current_soul}}",
            Self::UserNotes => "{{user_notes}}",
            Self::CompanionName => "{{companion.name}}",
            Self::ChangeableCategories => "{{changeable_categories}}",
            Self::CurrentGrowth => "{{current_growth}}",
            Self::NewMemories => "{{new_memories}}",
            Self::AuthoredCore => "{{authored_core}}",
            Self::CurrentCore => "{{current_core}}",
            Self::AccumulatedGrowth => "{{accumulated_growth}}",
            Self::Date => "{{date}}",
            Self::DateFull => "{{date_full}}",
            Self::Weekday => "{{weekday}}",
            Self::TimeHour => "{{time_hour}}",
            Self::TimeMinute => "{{time_minute}}",
            Self::TimeSecond => "{{time_second}}",
            Self::TimeFull => "{{time_full}}",
            Self::Time12HourFormat => "{{time_12hour_format}}",
            Self::TimeTimezone => "{{time_timezone}}",
            Self::TimeTimezoneName => "{{time_timezone_name}}",
            Self::DatetimeIso => "{{datetime_iso}}",
            Self::CharacterReferenceText => "{{reference[character]}}",
            Self::PersonaReferenceText => "{{reference[persona]}}",
            Self::ChatBackgroundReferenceText => "{{reference[chatBackground]}}",
            Self::CharacterImage => "{{image[character]}}",
            Self::PersonaImage => "{{image[persona]}}",
            Self::ChatBackgroundImage => "{{image[chatBackground]}}",
            Self::AvatarImage => "{{image[avatar]}}",
            Self::ReferenceImages => "{{image[references]}}",
            Self::CharacterLoraKeywords => "{{lora_keywords[character]}}",
            Self::PersonaLoraKeywords => "{{lora_keywords[persona]}}",
            Self::SceneCast => "{{scene_cast}}",
            Self::SceneCastLoraKeywords => "{{scene_cast_lora}}",
            Self::CastImage => "{{image[cast]}}",
            Self::ImageModelInstructions => "{{image_model_instructions}}",
            Self::RegenerateGuidance => "{{regenerate_guidance}}",
            Self::SelectionParticipants => "{{selection_participants}}",
            Self::SelectionRecentMessages => "{{selection_recent_messages}}",
            Self::SelectionUserMessage => "{{selection_user_message}}",
            Self::MutedParticipants => "{{muted_participants}}",
            Self::ParticipantName => "{{participant_name}}",
            Self::ParticipantId => "{{participant_id}}",
            Self::ParticipantDefinition => "{{participant_definition}}",
            Self::ParticipantSummary => "{{participant_summary}}",
            Self::ParticipantMessages => "{{participant_messages}}",
            Self::ParticipantShare => "{{participant_share}}",
            Self::ParticipantTurnsAgo => "{{participant_turns_ago}}",
            Self::SpeakerName => "{{speaker_name}}",
            Self::MessageText => "{{message_text}}",
            Self::ItemNumber => "{{item_number}}",
            Self::MessageRole => "{{message_role}}",
            Self::MemoryText => "{{memory_text}}",
            Self::EntryIndex => "{{entry_index}}",
            Self::ExcerptSourceId => "{{excerpt_source_id}}",
            Self::ExcerptLabel => "{{excerpt_label}}",
            Self::ExcerptContent => "{{excerpt_content}}",
            Self::InteractionCount => "{{interaction_count}}",
            Self::CompanionMemberName => "{{companion_member_name}}",
            Self::ClosenessBand => "{{closeness_band}}",
            Self::TrustBand => "{{trust_band}}",
            Self::AffectionBand => "{{affection_band}}",
            Self::TensionBand => "{{tension_band}}",
            Self::ClosenessScore => "{{closeness_score}}",
            Self::TrustScore => "{{trust_score}}",
            Self::AffectionScore => "{{affection_score}}",
            Self::TensionScore => "{{tension_score}}",
            Self::EmotionList => "{{emotion_list}}",
            Self::EmotionLabel => "{{emotion_label}}",
            Self::EmotionStrength => "{{emotion_strength}}",
            Self::EmotionDrivers => "{{emotion_drivers}}",
            Self::EmotionPercent => "{{emotion_percent}}",
            Self::ContinuityEpisode => "{{continuity_episode}}",
            Self::SoulValue => "{{soul_value}}",
            Self::ActiveSignals => "{{active_signals}}",
            Self::NoteText => "{{note_text}}",
            Self::SoulLabel => "{{soul_label}}",
            Self::SoulCategory => "{{soul_category}}",
            Self::FactId => "{{fact_id}}",
            Self::FactPolicy => "{{fact_policy}}",
            Self::FactSlot => "{{fact_slot}}",
            Self::FactConfidence => "{{fact_confidence}}",
            Self::FactWeight => "{{fact_weight}}",
            Self::FactLocked => "{{fact_locked}}",
            Self::MemoryObserved => "{{memory_observed}}",
            Self::ObservedTime => "{{observed_time}}",
            Self::ObservedRelative => "{{observed_relative}}",
            Self::ElapsedCount => "{{elapsed_count}}",
            Self::ElapsedUnit => "{{elapsed_unit}}",
            Self::TargetLabel => "{{target_label}}",
            Self::DraftState => "{{draft_state}}",
            Self::DraftName => "{{draft_name}}",
            Self::TextChars => "{{text_chars}}",
            Self::TextQuote => "{{text_quote}}",
            Self::TextPreview => "{{text_preview}}",
            Self::DraftItemId => "{{draft_item_id}}",
            Self::ToolName => "{{tool_name}}",
            Self::ToolError => "{{tool_error}}",
            Self::ToolDescription => "{{tool_description}}",
            Self::ToolArguments => "{{tool_arguments}}",
            Self::ToolSchemaSummary => "{{tool_schema_summary}}",
            Self::MemoryCategories => "{{memory_categories}}",
            Self::MemoryId => "{{memory_id}}",
            Self::MemoryCategory => "{{memory_category}}",
            Self::DuplicateCosine => "{{duplicate_cosine}}",
            Self::DuplicateThreshold => "{{duplicate_threshold}}",
            Self::RangeEnd => "{{range_end}}",
            Self::ReferenceRange => "{{reference_range}}",
            Self::ReferenceSource => "{{reference_source}}",
            Self::OtherSubjectName => "{{other_subject_name}}",
            Self::SpeechLanguage => "{{speech_language}}",
            Self::SpeechHints => "{{speech_hints}}",
            Self::SpeechInstructions => "{{speech_instructions}}",
            Self::SpeechText => "{{speech_text}}",
        }
    }

    const ALL: &[Self] = &[
        Self::CompanionState,
        Self::CompanionMemberRelationships,
        Self::CompanionPerspectiveMemories,
        Self::CompanionPrivateMemories,
        Self::RecalledSummaries,
        Self::ScheduledNotes,
        Self::GroupCharacters,
        Self::GroupCompanionMembers,
        Self::GroupCompanionHeard,
        Self::PreviousSummary,
        Self::Character,
        Self::MaxEntries,
        Self::CurrentMemoryTokens,
        Self::HotTokenBudget,
        Self::CurrentDraft,
        Self::LorebookName,
        Self::CharacterName,
        Self::SessionTitle,
        Self::SelectedMessages,
        Self::MemorySummary,
        Self::SelectedMemories,
        Self::DirectionPrompt,
        Self::ExistingEntries,
        Self::EntryTitle,
        Self::EntryContent,
        Self::ExistingKeywords,
        Self::Brief,
        Self::TargetCount,
        Self::SourceExcerpts,
        Self::Outline,
        Self::EntryCategory,
        Self::EntryProposedKeys,
        Self::EntryRationale,
        Self::RelevantExcerpts,
        Self::EntryKeywords,
        Self::EntryAlwaysActive,
        Self::UserFeedback,
        Self::DraftedEntries,
        Self::AvatarSubjectName,
        Self::AvatarSubjectDescription,
        Self::AvatarRequest,
        Self::CurrentAvatarPrompt,
        Self::EditRequest,
        Self::RecentMessages,
        Self::SceneRequest,
        Self::SubjectName,
        Self::SubjectDescription,
        Self::SubjectRole,
        Self::CurrentDescription,
        Self::CharacterDefinition,
        Self::CharacterDescription,
        Self::OpeningContext,
        Self::CurrentSoul,
        Self::UserNotes,
        Self::CompanionName,
        Self::ChangeableCategories,
        Self::CurrentGrowth,
        Self::NewMemories,
        Self::AuthoredCore,
        Self::CurrentCore,
        Self::AccumulatedGrowth,
        Self::Date,
        Self::DateFull,
        Self::Weekday,
        Self::TimeHour,
        Self::TimeMinute,
        Self::TimeSecond,
        Self::TimeFull,
        Self::Time12HourFormat,
        Self::TimeTimezone,
        Self::TimeTimezoneName,
        Self::DatetimeIso,
        Self::CharacterReferenceText,
        Self::PersonaReferenceText,
        Self::ChatBackgroundReferenceText,
        Self::CharacterImage,
        Self::PersonaImage,
        Self::ChatBackgroundImage,
        Self::AvatarImage,
        Self::ReferenceImages,
        Self::CharacterLoraKeywords,
        Self::PersonaLoraKeywords,
        Self::SceneCast,
        Self::SceneCastLoraKeywords,
        Self::CastImage,
        Self::ImageModelInstructions,
        Self::RegenerateGuidance,
        Self::SelectionParticipants,
        Self::SelectionRecentMessages,
        Self::SelectionUserMessage,
        Self::MutedParticipants,
        Self::ParticipantName,
        Self::ParticipantId,
        Self::ParticipantDefinition,
        Self::ParticipantSummary,
        Self::ParticipantMessages,
        Self::ParticipantShare,
        Self::ParticipantTurnsAgo,
        Self::SpeakerName,
        Self::MessageText,
        Self::ItemNumber,
        Self::MessageRole,
        Self::MemoryText,
        Self::EntryIndex,
        Self::ExcerptSourceId,
        Self::ExcerptLabel,
        Self::ExcerptContent,
        Self::InteractionCount,
        Self::CompanionMemberName,
        Self::ClosenessBand,
        Self::TrustBand,
        Self::AffectionBand,
        Self::TensionBand,
        Self::ClosenessScore,
        Self::TrustScore,
        Self::AffectionScore,
        Self::TensionScore,
        Self::EmotionList,
        Self::EmotionLabel,
        Self::EmotionStrength,
        Self::EmotionDrivers,
        Self::EmotionPercent,
        Self::ContinuityEpisode,
        Self::SoulValue,
        Self::ActiveSignals,
        Self::NoteText,
        Self::SoulLabel,
        Self::SoulCategory,
        Self::FactId,
        Self::FactPolicy,
        Self::FactSlot,
        Self::FactConfidence,
        Self::FactWeight,
        Self::FactLocked,
        Self::MemoryObserved,
        Self::ObservedTime,
        Self::ObservedRelative,
        Self::ElapsedCount,
        Self::ElapsedUnit,
        Self::TargetLabel,
        Self::DraftState,
        Self::DraftName,
        Self::TextChars,
        Self::TextQuote,
        Self::TextPreview,
        Self::DraftItemId,
        Self::ToolName,
        Self::ToolError,
        Self::ToolDescription,
        Self::ToolArguments,
        Self::ToolSchemaSummary,
        Self::MemoryCategories,
        Self::MemoryId,
        Self::MemoryCategory,
        Self::DuplicateCosine,
        Self::DuplicateThreshold,
        Self::RangeEnd,
        Self::ReferenceRange,
        Self::ReferenceSource,
        Self::OtherSubjectName,
        Self::SpeechLanguage,
        Self::SpeechHints,
        Self::SpeechInstructions,
        Self::SpeechText,
    ];

    /// The prompt editor's allowed-variable contract.
    #[must_use]
    pub const fn is_allowed_for(self, purpose: PromptPurpose) -> bool {
        use PromptPurpose as Purpose;
        use PromptVariable as Variable;
        if matches!(purpose, Purpose::Undefined | Purpose::RuntimeText)
            || matches!(
                self,
                Variable::Date
                    | Variable::DateFull
                    | Variable::Weekday
                    | Variable::TimeHour
                    | Variable::TimeMinute
                    | Variable::TimeSecond
                    | Variable::TimeFull
                    | Variable::Time12HourFormat
                    | Variable::TimeTimezone
                    | Variable::TimeTimezoneName
                    | Variable::DatetimeIso
            )
        {
            return true;
        }
        match purpose {
            Purpose::DirectChat | Purpose::CompanionChat => {
                matches!(
                    self,
                    Variable::CompanionState
                        | Variable::RecalledSummaries
                        | Variable::ScheduledNotes
                        | Variable::CharacterLoraKeywords
                        | Variable::PersonaLoraKeywords
                        | Variable::SceneCastLoraKeywords
                )
            }
            Purpose::GroupChatRoleplay => matches!(
                self,
                Variable::GroupCharacters
                    | Variable::SceneCastLoraKeywords
                    | Variable::CompanionState
                    | Variable::CompanionMemberRelationships
                    | Variable::CompanionPerspectiveMemories
                    | Variable::CompanionPrivateMemories
                    | Variable::RecalledSummaries
                    | Variable::ScheduledNotes
            ),
            Purpose::DynamicMemorySummarizer => {
                matches!(self, Variable::PreviousSummary | Variable::Character)
            }
            Purpose::DynamicMemoryManager => matches!(
                self,
                Variable::MaxEntries
                    | Variable::CurrentMemoryTokens
                    | Variable::HotTokenBudget
                    | Variable::GroupCompanionMembers
                    | Variable::GroupCompanionHeard
            ),
            Purpose::ReplyHelperRoleplay | Purpose::ReplyHelperConversational => {
                matches!(self, Variable::CurrentDraft)
            }
            Purpose::LorebookEntryWriter => matches!(
                self,
                Variable::LorebookName
                    | Variable::CharacterName
                    | Variable::SessionTitle
                    | Variable::SelectedMessages
                    | Variable::MemorySummary
                    | Variable::SelectedMemories
                    | Variable::DirectionPrompt
                    | Variable::ExistingEntries
            ),
            Purpose::LorebookKeywordGenerator => matches!(
                self,
                Variable::EntryTitle
                    | Variable::EntryContent
                    | Variable::ExistingKeywords
                    | Variable::DirectionPrompt
            ),
            Purpose::LorebookGeneratorPlanner => matches!(
                self,
                Variable::Brief | Variable::TargetCount | Variable::SourceExcerpts
            ),
            Purpose::LorebookGeneratorWriter => matches!(
                self,
                Variable::Brief
                    | Variable::Outline
                    | Variable::EntryTitle
                    | Variable::EntryCategory
                    | Variable::EntryProposedKeys
                    | Variable::EntryRationale
                    | Variable::RelevantExcerpts
            ),
            Purpose::LorebookGeneratorRefine => matches!(
                self,
                Variable::Brief
                    | Variable::Outline
                    | Variable::EntryTitle
                    | Variable::EntryKeywords
                    | Variable::EntryAlwaysActive
                    | Variable::EntryContent
                    | Variable::UserFeedback
                    | Variable::RelevantExcerpts
            ),
            Purpose::LorebookGeneratorCoherence => matches!(self, Variable::DraftedEntries),
            Purpose::AvatarGeneration => matches!(
                self,
                Variable::AvatarSubjectName
                    | Variable::AvatarSubjectDescription
                    | Variable::AvatarRequest
            ),
            Purpose::AvatarEditRequest => matches!(
                self,
                Variable::AvatarSubjectName
                    | Variable::AvatarSubjectDescription
                    | Variable::CurrentAvatarPrompt
                    | Variable::EditRequest
            ),
            Purpose::SceneGeneration | Purpose::ScenePromptWriter => matches!(
                self,
                Variable::CharacterReferenceText
                    | Variable::PersonaReferenceText
                    | Variable::ChatBackgroundReferenceText
                    | Variable::CharacterImage
                    | Variable::PersonaImage
                    | Variable::ChatBackgroundImage
                    | Variable::RecentMessages
                    | Variable::SceneRequest
                    | Variable::CharacterLoraKeywords
                    | Variable::PersonaLoraKeywords
                    | Variable::SceneCast
                    | Variable::SceneCastLoraKeywords
                    | Variable::CastImage
                    | Variable::ImageModelInstructions
            ),
            Purpose::DesignReferenceWriter => matches!(
                self,
                Variable::SubjectName
                    | Variable::SubjectDescription
                    | Variable::CurrentDescription
                    | Variable::AvatarImage
                    | Variable::ReferenceImages
            ),
            Purpose::CompanionSoulWriter => matches!(
                self,
                Variable::CharacterDefinition
                    | Variable::CharacterDescription
                    | Variable::OpeningContext
                    | Variable::CurrentSoul
                    | Variable::UserNotes
            ),
            Purpose::CompanionGrowthcycle => matches!(
                self,
                Variable::CompanionName
                    | Variable::ChangeableCategories
                    | Variable::CurrentGrowth
                    | Variable::NewMemories
            ),
            Purpose::CompanionConsolidation => matches!(
                self,
                Variable::CompanionName
                    | Variable::AuthoredCore
                    | Variable::CurrentCore
                    | Variable::AccumulatedGrowth
            ),
            Purpose::Undefined | Purpose::RuntimeText => true,
        }
    }
}

#[derive(Clone, Copy)]
enum IdentityValue {
    CharacterName,
    CharacterDescription,
    PersonaName,
    PersonaDescription,
}

fn identity_patterns() -> &'static [(regex::Regex, IdentityValue)] {
    static PATTERNS: std::sync::OnceLock<Vec<(regex::Regex, IdentityValue)>> =
        std::sync::OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            (r"char\.name", IdentityValue::CharacterName),
            (r"char\.desc", IdentityValue::CharacterDescription),
            (r"ai_name", IdentityValue::CharacterName),
            (r"ai_description", IdentityValue::CharacterDescription),
            (r"persona\.name", IdentityValue::PersonaName),
            (r"persona\.desc", IdentityValue::PersonaDescription),
            (r"persona_name", IdentityValue::PersonaName),
            (r"persona_description", IdentityValue::PersonaDescription),
            (r"user\.name", IdentityValue::PersonaName),
            (r"user\.desc", IdentityValue::PersonaDescription),
            (r"user_name", IdentityValue::PersonaName),
            (r"user_description", IdentityValue::PersonaDescription),
            (r"char", IdentityValue::CharacterName),
            (r"persona", IdentityValue::PersonaName),
            (r"user", IdentityValue::PersonaName),
        ]
        .into_iter()
        .map(|(body, value)| {
            (
                regex::Regex::new(&format!(r"\{{\{{\s*{body}\s*\}}\}}"))
                    .expect("identity placeholder patterns are valid"),
                value,
            )
        })
        .collect()
    })
}

impl PromptRenderValues {
    /// `{{char}}`, `{{persona}}` and `{{user}}` in text the renderer
    /// substitutes verbatim or never renders (history, lorebook text,
    /// memories).
    #[must_use]
    pub fn resolve_names(&self, text: &str) -> String {
        text.replace("{{char}}", &self.character_name)
            .replace("{{persona}}", &self.persona_name)
            .replace("{{user}}", &self.user_name)
    }

    /// Every character and persona identity token, with whitespace allowed
    /// inside the braces, resolved in a value the renderer substitutes
    /// verbatim. Descriptions carry their own name tokens resolved.
    #[must_use]
    pub fn resolve_identity(&self, text: &str) -> String {
        let character_description = self.resolve_names(&self.character_description);
        let persona_description = self.resolve_names(&self.persona_description);
        let mut resolved = std::borrow::Cow::Borrowed(text);
        for (pattern, value) in identity_patterns() {
            if pattern.is_match(&resolved) {
                let replacement = match value {
                    IdentityValue::CharacterName => self.character_name.as_str(),
                    IdentityValue::CharacterDescription => character_description.as_str(),
                    IdentityValue::PersonaName => self.persona_name.as_str(),
                    IdentityValue::PersonaDescription => persona_description.as_str(),
                };
                resolved = std::borrow::Cow::Owned(
                    pattern
                        .replace_all(&resolved, regex::NoExpand(replacement))
                        .into_owned(),
                );
            }
        }
        resolved.into_owned()
    }

    fn render(&self, source: &str) -> Result<String, PromptRenderError> {
        self.render_with_substitutions(source).map(|(text, _)| text)
    }

    fn render_with_substitutions(
        &self,
        source: &str,
    ) -> Result<(String, Vec<PromptSubstitution>), PromptRenderError> {
        let names = |value: &str| self.resolve_names(value);
        let character_description = names(&self.character_description);
        let persona_description = names(&self.persona_description);
        let user_description = names(&self.user_description);
        let ai_description = names(&self.ai_description);
        let scene = names(&self.scene);
        let scene_direction = names(&self.scene_direction);
        let value = |placeholder: &str| -> Option<&str> {
            Some(match placeholder {
                "{{char.name}}" | "{{char}}" => self.character_name.as_str(),
                "{{ai_name}}" => self.ai_name.as_str(),
                "{{char.desc}}" => character_description.as_str(),
                "{{persona.name}}" | "{{persona_name}}" | "{{persona}}" => {
                    self.persona_name.as_str()
                }
                "{{persona.desc}}" | "{{persona_description}}" => persona_description.as_str(),
                "{{user.name}}" | "{{user_name}}" | "{{user}}" => self.user_name.as_str(),
                "{{user.desc}}" | "{{user_description}}" => user_description.as_str(),
                "{{ai_description}}" => ai_description.as_str(),
                "{{scene}}" => scene.as_str(),
                "{{scene_direction}}" => scene_direction.as_str(),
                "{{lorebook}}" => self.lorebook.as_str(),
                "{{author_note}}" => self.author_note.as_str(),
                "{{context_summary}}" => self.context_summary.as_str(),
                "{{key_memories}}" => self.key_memories.as_str(),
                "{{content_rules}}" => self.content_rules.as_str(),
                "{{rules}}" | "{{ai_rules}}" => "",
                "{{reference[chat_background]}}" => self
                    .purpose_values
                    .get(&PromptVariable::ChatBackgroundReferenceText)
                    .map_or("", String::as_str),
                "{{image[chat_background]}}" => self
                    .purpose_values
                    .get(&PromptVariable::ChatBackgroundImage)
                    .map_or("", String::as_str),
                _ => PromptVariable::ALL
                    .iter()
                    .find(|variable| variable.placeholder() == placeholder)
                    .map(|variable| self.purpose_values.get(variable).map_or("", String::as_str))?,
            })
        };
        let conditioned = render_legacy_conditionals(source, |name| {
            value(&format!("{{{{{name}}}}}")).map(|value| !value.is_empty())
        });
        let mut rendered = String::with_capacity(conditioned.len());
        let mut substitutions = Vec::new();
        let mut rest = conditioned.as_str();
        while let Some(start) = rest.find("{{") {
            rendered.push_str(&rest[..start]);
            let candidate = &rest[start..];
            let replacement = candidate
                .find("}}")
                .and_then(|end| value(&candidate[..end + 2]).map(|value| (end + 2, value)));
            match replacement {
                Some((consumed, value)) => {
                    substitutions.push(PromptSubstitution {
                        placeholder: candidate[..consumed].to_owned(),
                        text: value.to_owned(),
                        start: rendered.len(),
                        end: rendered.len() + value.len(),
                    });
                    rendered.push_str(value);
                    rest = &candidate[consumed..];
                }
                None => {
                    rendered.push_str("{{");
                    rest = &candidate[2..];
                }
            }
        }
        rendered.push_str(rest);
        Ok((rendered, substitutions))
    }
}

/// `{{#if name}}…{{else}}…{{/if}}` keeps the first branch when the named
/// render variable is non-empty. Blocks do not nest. A block that is not well
/// formed, names no render variable or nests, and a stray `{{else}}` or
/// `{{/if}}`, stay in the text as written.
fn render_legacy_conditionals(source: &str, present: impl Fn(&str) -> Option<bool>) -> String {
    const OPEN: &str = "{{#if ";
    const ELSE: &str = "{{else}}";
    const CLOSE: &str = "{{/if}}";
    let block = |start: usize| -> Option<(usize, &str)> {
        let condition_start = start + OPEN.len();
        let condition_end = condition_start + source[condition_start..].find("}}")?;
        let condition_present = present(source[condition_start..condition_end].trim())?;
        let body_start = condition_end + 2;
        let close_start = body_start + source[body_start..].find(CLOSE)?;
        let body = &source[body_start..close_start];
        if body.contains(OPEN) {
            return None;
        }
        let (if_body, else_body) = match body.find(ELSE) {
            Some(else_start) => {
                let else_end = else_start + ELSE.len();
                if body[else_end..].contains(ELSE) {
                    return None;
                }
                (&body[..else_start], &body[else_end..])
            }
            None => (body, ""),
        };
        Some((
            close_start + CLOSE.len(),
            if condition_present {
                if_body
            } else {
                else_body
            },
        ))
    };
    let mut output = String::with_capacity(source.len());
    let mut cursor = 0;
    while let Some(relative) = source[cursor..].find(OPEN) {
        let start = cursor + relative;
        output.push_str(&source[cursor..start]);
        match block(start) {
            Some((end, kept)) => {
                output.push_str(kept);
                cursor = end;
            }
            None => {
                output.push_str(OPEN);
                cursor = start + OPEN.len();
            }
        }
    }
    output.push_str(&source[cursor..]);
    output
}

fn validate_render_values(
    purpose: PromptPurpose,
    values: &PromptRenderValues,
) -> Result<(), PromptRenderError> {
    for (variable, value) in &values.purpose_values {
        if value.is_empty() {
            continue;
        }
        if !variable.is_allowed_for(purpose) {
            return Err(PromptRenderError::DisallowedPurposeVariable {
                variable: *variable,
                purpose,
            });
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PromptRenderContext {
    pub conditions: PromptConditionContext,
    pub values: PromptRenderValues,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSubstitution {
    pub placeholder: String,
    pub text: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedPromptMessage {
    pub entry_id: PromptEntryId,
    pub role: PromptEntryRole,
    pub content: String,
    pub depth: u32,
    pub payload: Option<PromptEntryPayload>,
    pub substitutions: Vec<PromptSubstitution>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RenderedPrompt {
    pub document_id: PromptDocumentId,
    pub document_revision: Revision,
    pub relative: Vec<RenderedPromptMessage>,
    pub in_chat: Vec<RenderedPromptMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptPreview {
    pub rendered: RenderedPrompt,
    pub explanation: PromptExplanation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptEntryExplanation {
    pub entry_id: PromptEntryId,
    pub selected: bool,
    pub reason: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptExplanation {
    pub document_id: PromptDocumentId,
    pub behavior_version: PromptBehaviorVersion,
    pub entries: Vec<PromptEntryExplanation>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PromptRenderError {
    #[error("prompt validation failed: {0}")]
    Invalid(#[from] PromptValidationError),
    #[error("prompt variable {variable:?} is not allowed for {purpose:?}")]
    DisallowedPurposeVariable {
        variable: PromptVariable,
        purpose: PromptPurpose,
    },
}

pub fn render_prompt(
    document: &PromptDocument,
    context: &PromptRenderContext,
) -> Result<RenderedPrompt, PromptRenderError> {
    document.validate()?;
    render_prompt_input(
        document.id,
        document.revision,
        document.purpose,
        document.behavior_version,
        &document.entries,
        context,
    )
}

/// Render one catalog fragment with the same placeholder and conditional rules
/// as a document entry, without entry selection or placement.
pub fn render_prompt_text(
    purpose: PromptPurpose,
    content: &str,
    values: &PromptRenderValues,
) -> Result<String, PromptRenderError> {
    validate_render_values(purpose, values)?;
    values.render(content)
}

/// Render a prompt directly from an immutable conversation snapshot input.
/// This shares the exact entry selection and rendering implementation used by
/// live prompt documents without manufacturing library metadata.
pub fn render_prompt_snapshot(
    snapshot: &PromptSnapshot,
    context: &PromptRenderContext,
) -> Result<RenderedPrompt, PromptRenderError> {
    snapshot.validate()?;
    render_prompt_input(
        snapshot.id,
        snapshot.revision,
        snapshot.purpose,
        snapshot.behavior_version,
        &snapshot.entries,
        context,
    )
}

fn contains_volatile_turn_context(content: &str) -> bool {
    [
        "{{lorebook}}",
        "{{key_memories}}",
        "{{context_summary}}",
        "{{memory_summary}}",
        "{{selected_memories}}",
        "{{companion_state}}",
        "{{companion_member_relationships}}",
        "{{companion_perspective_memories}}",
        "{{companion_private_memories}}",
        "{{recalled_summaries}}",
        "{{scheduled_notes}}",
        "{{date",
        "{{time",
        "{{weekday}}",
        "{{datetime_",
    ]
    .iter()
    .any(|placeholder| content.contains(placeholder))
}

fn render_prompt_input(
    document_id: PromptDocumentId,
    document_revision: Revision,
    purpose: PromptPurpose,
    behavior_version: PromptBehaviorVersion,
    entries: &[PromptEntry],
    context: &PromptRenderContext,
) -> Result<RenderedPrompt, PromptRenderError> {
    validate_render_values(purpose, &context.values)?;
    let mut rendered = RenderedPrompt {
        document_id,
        document_revision,
        ..RenderedPrompt::default()
    };
    for entry in entries {
        if !entry_selected(behavior_version, entry, context) {
            continue;
        }
        let mut message = render_entry(entry, &context.values)?;
        if message.content.trim().is_empty() && message.payload.is_none() {
            continue;
        }
        match entry.injection_position {
            PromptEntryPosition::Relative
                if matches!(
                    purpose,
                    PromptPurpose::DirectChat | PromptPurpose::CompanionChat
                ) && contains_volatile_turn_context(&entry.content) =>
            {
                message.depth = 0;
                rendered.in_chat.push(message);
            }
            PromptEntryPosition::Relative => rendered.relative.push(message),
            PromptEntryPosition::InChat => rendered.in_chat.push(message),
            PromptEntryPosition::Conditional => {
                let minimum = entry.conditional_min_messages.unwrap_or(1) as usize;
                if context.conditions.message_count >= minimum {
                    rendered.in_chat.push(message);
                }
            }
            PromptEntryPosition::Interval => {
                let interval = entry.interval_turns.unwrap_or_default() as usize;
                let turns = context.conditions.message_count;
                if interval > 0 && turns > 0 && turns.is_multiple_of(interval) {
                    rendered.in_chat.push(message);
                }
            }
        }
    }
    Ok(rendered)
}

fn entry_selected(
    behavior: PromptBehaviorVersion,
    entry: &PromptEntry,
    context: &PromptRenderContext,
) -> bool {
    let enabled = match behavior {
        PromptBehaviorVersion::LegacyV1 => entry.enabled || entry.system_prompt,
        PromptBehaviorVersion::DeterministicV2 => entry.enabled,
    };
    enabled
        && entry
            .conditions
            .as_ref()
            .is_none_or(|condition| matches_condition(condition, &context.conditions))
}

fn render_entry(
    entry: &PromptEntry,
    values: &PromptRenderValues,
) -> Result<RenderedPromptMessage, PromptRenderError> {
    let (content, substitutions) = values.render_with_substitutions(&entry.content)?;
    Ok(RenderedPromptMessage {
        substitutions,
        entry_id: entry.id,
        role: entry.role,
        content,
        depth: entry.depth,
        payload: entry.payload.clone(),
    })
}

pub fn explain_prompt(
    document: &PromptDocument,
    context: &PromptRenderContext,
) -> Result<PromptExplanation, PromptRenderError> {
    document.validate()?;
    validate_render_values(document.purpose, &context.values)?;
    let entries = document
        .entries
        .iter()
        .map(|entry| {
            let enabled = match document.behavior_version {
                PromptBehaviorVersion::LegacyV1 => entry.enabled || entry.system_prompt,
                PromptBehaviorVersion::DeterministicV2 => entry.enabled,
            };
            let condition_matches = entry
                .conditions
                .as_ref()
                .is_none_or(|condition| matches_condition(condition, &context.conditions));
            let position_matches = match entry.injection_position {
                PromptEntryPosition::Relative | PromptEntryPosition::InChat => true,
                PromptEntryPosition::Conditional => {
                    context.conditions.message_count
                        >= entry.conditional_min_messages.unwrap_or(1) as usize
                }
                PromptEntryPosition::Interval => {
                    let interval = entry.interval_turns.unwrap_or_default() as usize;
                    interval > 0
                        && context.conditions.message_count > 0
                        && context.conditions.message_count.is_multiple_of(interval)
                }
            };
            let (selected, reason) = if !enabled {
                (false, "disabled")
            } else if !condition_matches {
                (false, "condition_false")
            } else if !position_matches {
                (false, "injection_schedule")
            } else {
                (true, "selected")
            };
            PromptEntryExplanation {
                entry_id: entry.id,
                selected,
                reason,
            }
        })
        .collect();
    Ok(PromptExplanation {
        document_id: document.id,
        behavior_version: document.behavior_version,
        entries,
    })
}

pub fn preview_prompt(
    document: &PromptDocument,
    context: &PromptRenderContext,
) -> Result<PromptPreview, PromptRenderError> {
    Ok(PromptPreview {
        rendered: render_prompt(document, context)?,
        explanation: explain_prompt(document, context)?,
    })
}

/// A bounded prompt library query. Cursors are opaque adapter-owned keyset
/// tokens from `PageRequest`; adapters must filter first and then order by
/// `updated_at DESC, id ASC` before applying the limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptLibraryQuery {
    pub page: PageRequest,
    pub status: LifecycleFilter,
    pub purpose: Option<PromptPurpose>,
}

impl Default for PromptLibraryQuery {
    fn default() -> Self {
        Self {
            page: PageRequest::default(),
            status: LifecycleFilter::Active,
            purpose: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptMutationResult {
    /// The complete post-mutation document. Its revision is the one CAS token
    /// to use for the next mutation.
    pub document: PromptDocument,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuiltInPromptSeed {
    pub key: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub seed_version: u32,
    pub metadata: PromptMetadataDraft,
    pub entries: Vec<PromptEntryDraft>,
    pub required: bool,
    pub protected: bool,
}

impl BuiltInPromptSeed {
    pub fn validate(&self) -> Result<(), PromptValidationError> {
        validate_label(&self.key, "built-in prompt key")?;
        let mut prompt_keys = std::collections::HashSet::new();
        prompt_keys.insert(self.key.trim().to_owned());
        for alias in &self.aliases {
            validate_label(alias, "built-in prompt alias")?;
            if !prompt_keys.insert(alias.trim().to_owned()) {
                return Err(PromptValidationError::InvalidBuiltInKey);
            }
        }
        self.metadata.validate()?;
        if self.seed_version == 0 {
            return Err(PromptValidationError::ZeroSeedVersion);
        }
        let mut entry_keys = std::collections::HashSet::with_capacity(self.entries.len());
        for entry in &self.entries {
            entry.validate()?;
            let Some(key) = entry.built_in_entry_key.as_deref() else {
                return Err(PromptValidationError::InvalidBuiltInEntryKey);
            };
            validate_entry_key(key)?;
            if !entry_keys.insert(key) {
                return Err(PromptValidationError::DuplicateBuiltInEntryKey(
                    key.to_owned(),
                ));
            }
        }
        Ok(())
    }

    pub fn computed_seed_digest(&self) -> Result<ContentHash, PromptValidationError> {
        let bytes = serde_json::to_vec(&CanonicalBuiltInSeed {
            key: self.key.trim(),
            aliases: &self.aliases,
            seed_version: self.seed_version,
            metadata: &self.metadata,
            required: self.required,
            protected: self.protected,
            entries: &self.entries,
        })
        .map_err(|error| PromptValidationError::Serialization {
            reason: error.to_string(),
        })?;
        Ok(
            ContentHash::parse(blake3::hash(&bytes).to_hex().to_string())
                .expect("blake3 always produces a 64-character hexadecimal digest"),
        )
    }

    pub fn provenance(&self) -> Result<PromptProvenance, PromptValidationError> {
        self.validate()?;
        let digest = self.computed_seed_digest()?;
        Ok(PromptProvenance::BuiltIn {
            key: self.key.trim().to_owned(),
            seed_version: self.seed_version,
            seed_digest: digest.clone(),
            authored_digest: digest,
            required: self.required,
            protected: self.protected,
            seed_base: Some(self.seed_base()),
        })
    }

    #[must_use]
    pub fn seed_base(&self) -> PromptSeedBase {
        PromptSeedBase {
            built_in_key: self.key.trim().to_owned(),
            entries: self
                .entries
                .iter()
                .filter_map(|entry| {
                    Some(PromptSeedBaseEntry {
                        entry_key: entry.built_in_entry_key.clone()?,
                        entry_id: None,
                        seed_entry_digest: entry.authored_digest(),
                    })
                })
                .collect(),
        }
    }

    #[must_use]
    pub fn is_named(&self, key: &str) -> bool {
        let key = key.trim();
        self.key.trim() == key || self.aliases.iter().any(|alias| alias.trim() == key)
    }
}

#[derive(Serialize)]
struct CanonicalBuiltInSeed<'a> {
    key: &'a str,
    aliases: &'a [String],
    seed_version: u32,
    metadata: &'a PromptMetadataDraft,
    required: bool,
    protected: bool,
    entries: &'a [PromptEntryDraft],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum BuiltInReconcileMode {
    /// Update a seed only when its existing document is still unedited.
    #[default]
    RefreshUnedited,
    /// Replace an existing built-in with the seed even when it was edited.
    ResetToSeed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuiltInReconcileRequest {
    pub seeds: Vec<BuiltInPromptSeed>,
    pub mode: BuiltInReconcileMode,
}

impl BuiltInReconcileRequest {
    pub fn validate(&self) -> Result<(), PromptBootstrapError> {
        let mut keys = std::collections::HashSet::with_capacity(self.seeds.len());
        for seed in &self.seeds {
            seed.validate()?;
            if !keys.insert(seed.key.trim().to_owned()) {
                return Err(PromptBootstrapError::DuplicateKey);
            }
            for alias in &seed.aliases {
                if !keys.insert(alias.trim().to_owned()) {
                    return Err(PromptBootstrapError::AliasCollision);
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PromptBootstrapError {
    #[error("prompt bootstrap validation failed: {0}")]
    Invalid(#[from] PromptValidationError),
    #[error("built-in prompt keys must be unique")]
    DuplicateKey,
    #[error("built-in prompt key or alias collides globally")]
    AliasCollision,
    #[error("stored built-in prompt matches multiple canonical keys or aliases")]
    AliasConflict,
    #[error("stored built-in prompt identity is invalid")]
    InvalidStoredBuiltIn,
    #[error("protected built-in prompt cannot be edited")]
    Protected,
    #[error("required built-in prompt cannot be archived")]
    Required,
    #[error("prompt bootstrap failure: {0}")]
    Failure(String),
}

/// Bootstrap is separate from the user-facing repository so seed/reconcile
/// policy cannot leak into normal prompt CRUD. It has no database or ORM types.
pub trait PromptBootstrapPort: Send + Sync {
    fn reconcile_built_ins(
        &self,
        request: BuiltInReconcileRequest,
        now: TimestampMillis,
    ) -> Result<Vec<BuiltInReconcileOutcome>, PromptBootstrapError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BuiltInReconcileAction {
    Created,
    RefreshedUnedited,
    PreservedEdited,
    ResetEdited,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltInReconcileOutcome {
    pub key: String,
    pub action: BuiltInReconcileAction,
    pub document: PromptDocument,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PromptReferenceOwner {
    Character(CharacterId),
    Group(GroupId),
    Starter {
        character_id: CharacterId,
        starter_id: ConversationStarterId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptReference {
    pub owner: PromptReferenceOwner,
    pub purpose: PromptPurpose,
    pub prompt_id: PromptDocumentId,
}

/// Reads the current typed references held by character/group/starter
/// aggregates. IDs keep this contract independent of those crates.
pub trait PromptDependencyReader: Send + Sync {
    fn references_to(
        &self,
        prompt_id: PromptDocumentId,
    ) -> Result<Vec<PromptReference>, PromptDependencyError>;
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PromptDependencyError {
    #[error("prompt dependency target was not found")]
    NotFound,
    #[error("prompt dependency failure: {0}")]
    Failure(String),
}

pub trait PromptRepository: Send + Sync {
    fn create_user_draft(
        &self,
        metadata: PromptMetadataDraft,
        entries: Vec<PromptEntryDraft>,
        now: TimestampMillis,
    ) -> Result<PromptDocument, PromptRepositoryError>;
    fn get(&self, id: PromptDocumentId) -> Result<Option<PromptDocument>, PromptRepositoryError>;
    fn page(
        &self,
        query: PromptLibraryQuery,
    ) -> Result<Page<PromptDocument>, PromptRepositoryError>;
    fn revise_metadata(
        &self,
        id: PromptDocumentId,
        expected_revision: Revision,
        metadata: PromptMetadataDraft,
        now: TimestampMillis,
    ) -> Result<PromptMutationResult, PromptRepositoryError>;
    fn mutate_entries(
        &self,
        id: PromptDocumentId,
        expected_revision: Revision,
        mutation: PromptEntryMutation,
        now: TimestampMillis,
    ) -> Result<PromptMutationResult, PromptRepositoryError>;
    /// Protected built-ins reject archive with `Protected`; required built-ins
    /// reject archive with `Required`. Protected content/name/condense edits
    /// remain allowed, while purpose/provenance identity edits are protected.
    fn archive(
        &self,
        id: PromptDocumentId,
        expected_revision: Revision,
        now: TimestampMillis,
    ) -> Result<PromptMutationResult, PromptRepositoryError>;
    fn restore(
        &self,
        id: PromptDocumentId,
        expected_revision: Revision,
        now: TimestampMillis,
    ) -> Result<PromptMutationResult, PromptRepositoryError>;
    /// Looks up exactly the requested ID and purpose. This method never
    /// chooses a fallback or app/session precedence; conversation assembly
    /// owns that policy later.
    fn lookup_exact(
        &self,
        id: PromptDocumentId,
        purpose: PromptPurpose,
    ) -> Result<PromptLookupResult, PromptRepositoryError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptLookupResult {
    Missing,
    /// The ID exists but is not eligible for activation. The document is
    /// returned so callers can distinguish archive from an absent reference.
    Archived {
        document: PromptDocument,
    },
    /// The ID exists and is active, but its stored purpose is not the exact
    /// requested purpose. No fallback or nearest-purpose match is implied.
    PurposeMismatch {
        document: PromptDocument,
        requested: PromptPurpose,
        actual: PromptPurpose,
    },
    Available {
        document: PromptDocument,
    },
}

/// Classifies one exact-ID lookup without applying any fallback policy.
pub fn classify_prompt_lookup(
    document: Option<PromptDocument>,
    requested: PromptPurpose,
) -> PromptLookupResult {
    let Some(document) = document else {
        return PromptLookupResult::Missing;
    };
    if document.status == LifecycleStatus::Archived {
        return PromptLookupResult::Archived { document };
    }
    if document.purpose != requested {
        return PromptLookupResult::PurposeMismatch {
            actual: document.purpose,
            document,
            requested,
        };
    }
    PromptLookupResult::Available { document }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PromptRepositoryError {
    #[error("prompt validation failed: {0}")]
    Invalid(#[from] PromptValidationError),
    #[error("prompt repository conflict")]
    Conflict,
    #[error("prompt not found")]
    NotFound,
    #[error("prompt entry was not found")]
    EntryNotFound,
    #[error("protected built-in prompt cannot be edited")]
    Protected,
    #[error("required built-in prompt cannot be archived")]
    Required,
    #[error("prompt repository failure: {0}")]
    Failure(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(entry: PromptEntry) -> PromptDocument {
        PromptDocument {
            id: PromptDocumentId::new(),
            status: LifecycleStatus::Active,
            name: "test prompt".into(),
            purpose: PromptPurpose::DirectChat,
            entries: vec![entry],
            condense: false,
            behavior_version: PromptBehaviorVersion::LegacyV1,
            provenance: PromptProvenance::User,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::UNIX_EPOCH,
            updated_at: TimestampMillis::UNIX_EPOCH,
        }
    }

    #[test]
    fn condition_ast_is_exhaustive_and_nested() {
        let condition = PromptEntryCondition::All {
            conditions: vec![
                PromptEntryCondition::ChatMode {
                    value: PromptEntryChatMode::Direct,
                },
                PromptEntryCondition::Any {
                    conditions: vec![PromptEntryCondition::KeywordAny {
                        values: vec!["rain".into()],
                    }],
                },
                PromptEntryCondition::Not {
                    condition: Box::new(PromptEntryCondition::HasKeyMemories { value: true }),
                },
            ],
        };
        let context = PromptConditionContext {
            recent_text: "rain outside".into(),
            ..PromptConditionContext::default()
        };
        assert!(matches_condition(&condition, &context));
        assert!(condition.validate().is_ok());
    }

    #[test]
    fn the_active_scheduled_note_condition_follows_notes_and_keeps_the_companion_rule() {
        let matches = |companion: bool, active: bool, value: bool| {
            matches_condition(
                &PromptEntryCondition::HasActiveScheduledNote { value },
                &PromptConditionContext {
                    companion_mode_enabled: companion,
                    has_active_scheduled_note: active,
                    ..PromptConditionContext::default()
                },
            )
        };
        assert!(matches(false, true, true));
        assert!(!matches(false, true, false));
        assert!(!matches(false, false, true));
        assert!(!matches(false, false, false));
        assert!(matches(true, true, true));
        assert!(!matches(true, true, false));
        assert!(!matches(true, false, true));
        assert!(matches(true, false, false));
    }

    #[test]
    fn legacy_runs_disabled_system_entry_but_v2_does_not() {
        let entry = PromptEntry {
            id: PromptEntryId::new(),
            name: "legacy".into(),
            content: "{{char}} {{rules}}".into(),
            enabled: false,
            system_prompt: true,
            ..PromptEntry::default()
        };
        let mut context = PromptRenderContext::default();
        context.values.character_name = "Ada".into();
        let mut legacy = document(entry.clone());
        assert_eq!(
            render_prompt(&legacy, &context)
                .expect("valid legacy prompt")
                .relative[0]
                .content,
            "Ada "
        );
        legacy.behavior_version = PromptBehaviorVersion::DeterministicV2;
        assert!(
            render_prompt(&legacy, &context)
                .expect("valid deterministic prompt")
                .relative
                .is_empty()
        );
    }

    #[test]
    fn snapshot_renderer_uses_only_snapshot_identity_and_entries() {
        let entry = PromptEntry {
            id: PromptEntryId::new(),
            name: "snapshot".into(),
            content: "{{char}}".into(),
            ..PromptEntry::default()
        };
        let snapshot = PromptSnapshot {
            id: PromptDocumentId::new(),
            revision: Revision::INITIAL,
            purpose: PromptPurpose::DirectChat,
            behavior_version: PromptBehaviorVersion::LegacyV1,
            condense: false,
            entries: vec![entry],
        };
        let mut context = PromptRenderContext::default();
        context.values.character_name = "Ada".into();
        let rendered = render_prompt_snapshot(&snapshot, &context).expect("snapshot prompt");
        assert_eq!(rendered.document_id, snapshot.id);
        assert_eq!(rendered.document_revision, snapshot.revision);
        assert_eq!(rendered.relative[0].content, "Ada");
    }

    #[test]
    fn invalid_interval_and_duplicate_entries_are_rejected() {
        let entry = PromptEntry {
            id: PromptEntryId::new(),
            name: "interval".into(),
            injection_position: PromptEntryPosition::Interval,
            ..PromptEntry::default()
        };
        assert_eq!(
            document(entry).validate(),
            Err(PromptValidationError::InvalidInterval)
        );

        let first = PromptEntry {
            name: "first".into(),
            ..PromptEntry::default()
        };
        let mut duplicate = document(first.clone());
        duplicate.entries.push(first);
        assert!(matches!(
            duplicate.validate(),
            Err(PromptValidationError::DuplicateEntry(_))
        ));
    }

    #[test]
    fn serde_rejects_unknown_prompt_condition_fields() {
        let raw = r#"{"type":"chatMode","value":"direct","unknown":true}"#;
        assert!(serde_json::from_str::<PromptEntryCondition>(raw).is_err());
    }

    #[test]
    fn legacy_registered_placeholders_are_closed_and_never_leak() {
        let entry = PromptEntry {
            id: PromptEntryId::new(),
            name: "compatibility".into(),
            content: "{{selected_messages}} {{image[character]}} {{rules}}".into(),
            ..PromptEntry::default()
        };
        let mut values = PromptRenderValues::default();
        values
            .purpose_values
            .insert(PromptVariable::SelectedMessages, "messages".into());
        let mut document = document(entry);
        document.purpose = PromptPurpose::LorebookEntryWriter;
        let rendered = render_prompt(
            &document,
            &PromptRenderContext {
                conditions: PromptConditionContext::default(),
                values,
            },
        )
        .expect("valid compatibility render");
        assert_eq!(rendered.relative[0].content, "messages  ");
        assert!(!rendered.relative[0].content.contains("{{"));
    }

    #[test]
    fn snake_case_chat_background_placeholders_are_legacy_aliases() {
        let mut scene = document(PromptEntry {
            id: PromptEntryId::new(),
            name: "background".into(),
            content: "{{reference[chat_background]}}|{{image[chat_background]}}".into(),
            ..PromptEntry::default()
        });
        scene.purpose = PromptPurpose::ScenePromptWriter;
        let mut values = PromptRenderValues::default();
        values
            .purpose_values
            .insert(PromptVariable::ChatBackgroundReferenceText, "notes".into());
        values
            .purpose_values
            .insert(PromptVariable::ChatBackgroundImage, "image".into());
        assert_eq!(
            render_prompt(
                &scene,
                &PromptRenderContext {
                    conditions: PromptConditionContext::default(),
                    values,
                },
            )
            .expect("scene render")
            .relative[0]
                .content,
            "notes|image"
        );
    }

    #[test]
    fn retired_private_memories_placeholder_stays_valid_and_renders_empty() {
        let mut group = document(PromptEntry {
            id: PromptEntryId::new(),
            name: "inner".into(),
            content: "Before[{{companion_private_memories}}]{{#if companion_private_memories}}\n## Between You\n{{companion_private_memories}}{{/if}}After".into(),
            ..PromptEntry::default()
        });
        group.purpose = PromptPurpose::GroupChatRoleplay;
        group.validate().expect("an older template stays valid");
        let rendered = render_prompt(&group, &PromptRenderContext::default())
            .expect("the retired placeholder renders");
        assert_eq!(rendered.relative[0].content, "Before[]After");
    }

    #[test]
    fn purpose_values_enforce_closed_vocabulary_per_prompt_purpose() {
        let entry = PromptEntry {
            id: PromptEntryId::new(),
            name: "purpose".into(),
            content: "{{lora_keywords[character]}}".into(),
            ..PromptEntry::default()
        };
        let mut values = PromptRenderValues::default();
        values
            .purpose_values
            .insert(PromptVariable::CharacterLoraKeywords, "mara-voss".into());
        let mut scene = document(entry.clone());
        scene.purpose = PromptPurpose::ScenePromptWriter;
        assert_eq!(
            render_prompt(
                &scene,
                &PromptRenderContext {
                    conditions: PromptConditionContext::default(),
                    values: values.clone(),
                },
            )
            .expect("scene lora variable is allowed")
            .relative[0]
                .content,
            "mara-voss"
        );
        let mut direct = document(entry.clone());
        direct.purpose = PromptPurpose::DirectChat;
        assert_eq!(
            render_prompt(
                &direct,
                &PromptRenderContext {
                    conditions: PromptConditionContext::default(),
                    values,
                },
            )
            .expect("direct lora variable is allowed")
            .relative[0]
                .content,
            "mara-voss"
        );
        let mut group = document(entry.clone());
        group.purpose = PromptPurpose::GroupChatRoleplay;
        let mut group_values = PromptRenderValues::default();
        group_values
            .purpose_values
            .insert(PromptVariable::GroupCharacters, "cast".into());
        group.entries[0].content = "{{group_characters}}".into();
        assert_eq!(
            render_prompt(
                &group,
                &PromptRenderContext {
                    conditions: PromptConditionContext::default(),
                    values: group_values,
                },
            )
            .expect("group characters variable is allowed")
            .relative[0]
                .content,
            "cast"
        );
        let mut scene = document(entry);
        scene.purpose = PromptPurpose::ScenePromptWriter;
        scene.entries[0].content = "{{image_model_instructions}}".into();
        let mut image_values = PromptRenderValues::default();
        image_values.purpose_values.insert(
            PromptVariable::ImageModelInstructions,
            "instructions".into(),
        );
        assert_eq!(
            render_prompt(
                &scene,
                &PromptRenderContext {
                    conditions: PromptConditionContext::default(),
                    values: image_values,
                },
            )
            .expect("image instructions variable is allowed")
            .relative[0]
                .content,
            "instructions"
        );
        let disallowed = {
            let mut value = document(PromptEntry {
                name: "purpose".into(),
                content: "{{group_characters}}".into(),
                ..PromptEntry::default()
            });
            value.purpose = PromptPurpose::DirectChat;
            value
        };
        let mut disallowed_values = PromptRenderValues::default();
        disallowed_values
            .purpose_values
            .insert(PromptVariable::GroupCharacters, "cast".into());
        assert!(matches!(
            render_prompt(
                &disallowed,
                &PromptRenderContext {
                    conditions: PromptConditionContext::default(),
                    values: disallowed_values,
                },
            ),
            Err(PromptRenderError::DisallowedPurposeVariable {
                variable: PromptVariable::GroupCharacters,
                purpose: PromptPurpose::DirectChat,
            })
        ));
    }

    #[test]
    fn prompt_rejects_zero_revision_and_accepts_long_match_context_and_names() {
        let entry = PromptEntry {
            id: PromptEntryId::new(),
            name: "test".into(),
            ..PromptEntry::default()
        };
        let mut invalid = document(entry.clone());
        invalid.revision = Revision::new(0);
        assert_eq!(invalid.validate(), Err(PromptValidationError::ZeroRevision));

        let context = PromptRenderContext {
            conditions: PromptConditionContext {
                recent_text: "x".repeat(2 * 1024 * 1024),
                ..PromptConditionContext::default()
            },
            values: PromptRenderValues::default(),
        };
        assert!(render_prompt(&document(entry.clone()), &context).is_ok());
        let mut named = document(PromptEntry {
            name: "\u{e9}".repeat(400),
            ..entry
        });
        named.name = "p".repeat(900);
        assert_eq!(named.validate(), Ok(()));
    }

    #[test]
    fn prompt_rejects_reversed_timestamps_and_condense_stays_at_assembly_boundary() {
        let entry = PromptEntry {
            name: "test".into(),
            content: "hello".into(),
            ..PromptEntry::default()
        };
        let mut invalid = document(entry.clone());
        invalid.created_at = TimestampMillis::new(2);
        invalid.updated_at = TimestampMillis::new(1);
        assert_eq!(
            invalid.validate(),
            Err(PromptValidationError::InvalidTimestampOrder)
        );
        let mut condensing = document(entry);
        condensing.condense = true;
        assert_eq!(
            render_prompt(&condensing, &PromptRenderContext::default())
                .expect("renderer preserves entries")
                .relative
                .len(),
            1
        );
    }

    #[test]
    fn metadata_policy_and_entry_drafts_exclude_adapter_fields() {
        let metadata = PromptMetadataDraft {
            name: "draft".into(),
            purpose: PromptPurpose::Undefined,
            condense: false,
            behavior_version: PromptBehaviorVersion::LegacyV1,
        };
        assert_eq!(
            metadata.validate(),
            Err(PromptValidationError::UndefinedPurpose)
        );
        assert!(metadata.validate().is_err());

        let draft = PromptEntryDraft {
            built_in_entry_key: None,
            name: "entry".into(),
            role: PromptEntryRole::System,
            content: "hello".into(),
            enabled: true,
            injection_position: PromptEntryPosition::Relative,
            depth: 0,
            conditional_min_messages: None,
            interval_turns: None,
            system_prompt: false,
            conditions: None,
            payload: None,
        };
        assert_eq!(
            PromptEntryMutation::Replace {
                drafts: vec![draft.clone(); 5_000]
            }
            .validate(),
            Ok(()),
            "SillyTavern presets import with any number of entries"
        );
        let raw = serde_json::to_string(&draft).expect("draft serializes");
        assert!(!raw.contains("id"));
        let mut value = serde_json::to_value(&draft).expect("draft value");
        value["id"] = serde_json::json!(PromptEntryId::new());
        assert!(serde_json::from_value::<PromptEntryDraft>(value).is_err());
        assert!(
            PromptEntryMutation::Add {
                draft,
                target: PromptEntryInsertionTarget::Append,
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn large_runtime_values_are_rendered_in_full() {
        let mut document = document(PromptEntry {
            name: "Scene context".into(),
            content: "{{recent_messages}}".into(),
            ..PromptEntry::default()
        });
        document.purpose = PromptPurpose::SceneGeneration;
        let recent = "🌍".repeat(512 * 1024);
        let mut context = PromptRenderContext::default();
        context
            .values
            .purpose_values
            .insert(PromptVariable::RecentMessages, recent.clone());
        let rendered = render_prompt(&document, &context).expect("render large context");
        assert_eq!(rendered.relative[0].content, recent);
    }

    #[test]
    fn substituted_values_are_not_rendered_again() {
        let entry = PromptEntry {
            id: PromptEntryId::new(),
            name: "context".into(),
            content: "{{char.desc}}|{{lorebook}}|{{author_note}}".into(),
            ..PromptEntry::default()
        };
        let mut context = PromptRenderContext::default();
        context.values.character_name = "Mira".into();
        context.values.user_name = "Sam".into();
        context.values.character_description = "{{char}} trusts {{user}}.".into();
        context.values.lorebook = "Dates look like {{date}}.".into();
        context.values.author_note = "Keep {{content_rules}} literal.".into();
        context.values.content_rules = "RULES".into();
        context
            .values
            .purpose_values
            .insert(PromptVariable::Date, "2026-09-11".into());
        let rendered = render_prompt(&document(entry), &context).expect("render");
        assert_eq!(
            rendered.in_chat[0].content,
            "Mira trusts Sam.|Dates look like {{date}}.|Keep {{content_rules}} literal."
        );
    }

    #[test]
    fn substitutions_record_only_the_placeholder_actually_rendered() {
        let values = PromptRenderValues {
            character_description: "same".into(),
            persona_description: "same".into(),
            ..PromptRenderValues::default()
        };
        let (text, sources) = values
            .render_with_substitutions("literal a {{persona_description}}")
            .expect("render");
        assert_eq!(text, "literal a same");
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].placeholder, "{{persona_description}}");
        assert_eq!(&text[sources[0].start..sources[0].end], "same");
        let (literal, sources) = values.render_with_substitutions("same").expect("literal");
        assert_eq!(literal, "same");
        assert!(sources.is_empty());
    }

    #[test]
    fn identity_tokens_resolve_like_legacy_apply_identity_placeholders() {
        let values = PromptRenderValues {
            character_name: "Mira".into(),
            character_description: "{{char}} maps coasts.".into(),
            persona_name: "Sam".into(),
            persona_description: "A sailor.".into(),
            user_name: "Sam".into(),
            ..PromptRenderValues::default()
        };
        assert_eq!(
            values.resolve_identity(
                "{{ char }} and {{user.name}}: {{char.desc}} / {{persona_description}} {{date}}"
            ),
            "Mira and Sam: Mira maps coasts. / A sailor. {{date}}"
        );
        assert_eq!(
            values.resolve_names("{{char}} meets {{user}} and {{persona}} {{char.desc}}"),
            "Mira meets Sam and Sam {{char.desc}}"
        );
    }

    #[test]
    fn direct_chat_moves_volatile_relative_entries_after_the_transcript() {
        let volatile = PromptEntry {
            id: PromptEntryId::new(),
            name: "memories".into(),
            content: "Known facts:\n{{key_memories}}".into(),
            depth: 3,
            ..PromptEntry::default()
        };
        let stable = PromptEntry {
            id: PromptEntryId::new(),
            name: "rules".into(),
            content: "Stay in character.".into(),
            ..PromptEntry::default()
        };
        let mut prompt = document(volatile.clone());
        prompt.entries.push(stable.clone());
        let mut context = PromptRenderContext::default();
        context.values.key_memories = "- Mira prefers tea".into();
        let rendered = render_prompt(&prompt, &context).expect("direct chat render");
        assert_eq!(rendered.relative.len(), 1);
        assert_eq!(rendered.relative[0].entry_id, stable.id);
        assert_eq!(rendered.in_chat.len(), 1);
        assert_eq!(rendered.in_chat[0].entry_id, volatile.id);
        assert_eq!(rendered.in_chat[0].depth, 0);

        prompt.purpose = PromptPurpose::GroupChatRoleplay;
        let rendered = render_prompt(&prompt, &context).expect("group render");
        assert_eq!(rendered.relative.len(), 2);
        assert!(rendered.in_chat.is_empty());
    }

    #[test]
    fn renderer_skips_blank_text_but_keeps_payload_entries() {
        let blank = PromptEntry {
            id: PromptEntryId::new(),
            name: "blank".into(),
            content: "{{rules}}".into(),
            ..PromptEntry::default()
        };
        let payload = PromptEntry {
            id: PromptEntryId::new(),
            name: "image".into(),
            content: "{{rules}}".into(),
            payload: Some(PromptEntryPayload::ImageSlot {
                slot: PromptEntryImageSlot::Character,
            }),
            ..PromptEntry::default()
        };
        let mut prompt = document(blank);
        prompt.entries.push(payload.clone());
        let rendered = render_prompt(&prompt, &PromptRenderContext::default())
            .expect("blank entries are valid");
        assert_eq!(rendered.relative.len(), 1);
        assert_eq!(rendered.relative[0].entry_id, payload.id);
        assert!(rendered.relative[0].content.trim().is_empty());
    }

    #[test]
    fn exact_prompt_lookup_classifies_every_state_without_fallback() {
        let entry = PromptEntry {
            name: "entry".into(),
            content: "hello".into(),
            ..PromptEntry::default()
        };
        assert_eq!(
            classify_prompt_lookup(None, PromptPurpose::DirectChat),
            PromptLookupResult::Missing
        );
        let mut archived = document(entry.clone());
        archived.status = LifecycleStatus::Archived;
        assert!(matches!(
            classify_prompt_lookup(Some(archived), PromptPurpose::DirectChat),
            PromptLookupResult::Archived { .. }
        ));
        let mismatched = document(entry.clone());
        assert!(matches!(
            classify_prompt_lookup(Some(mismatched), PromptPurpose::GroupChatRoleplay),
            PromptLookupResult::PurposeMismatch { .. }
        ));
        let available = document(entry);
        assert!(matches!(
            classify_prompt_lookup(Some(available), PromptPurpose::DirectChat),
            PromptLookupResult::Available { .. }
        ));
    }

    #[test]
    fn built_in_reconcile_requires_unique_stable_keys() {
        let seed = BuiltInPromptSeed {
            key: "app.direct".into(),
            aliases: Vec::new(),
            seed_version: 1,
            metadata: PromptMetadataDraft {
                name: "Direct".into(),
                purpose: PromptPurpose::DirectChat,
                condense: false,
                behavior_version: PromptBehaviorVersion::LegacyV1,
            },
            entries: vec![],
            required: true,
            protected: true,
        };
        let request = BuiltInReconcileRequest {
            seeds: vec![seed.clone(), seed.clone()],
            mode: BuiltInReconcileMode::RefreshUnedited,
        };
        assert_eq!(request.validate(), Err(PromptBootstrapError::DuplicateKey));
        let mut encoded = serde_json::to_value(&request).expect("reconcile value");
        encoded["extra"] = serde_json::json!(true);
        assert!(serde_json::from_value::<BuiltInReconcileRequest>(encoded).is_err());
        assert_eq!(seed.validate(), Ok(()));
        assert_eq!(
            seed.computed_seed_digest()
                .expect("canonical digest")
                .as_str(),
            "375b8eb61de0135e0d8b9d71360d9be818507c69e94823e692f71b144c88654e"
        );
        let mut changed = seed.clone();
        changed.metadata.name = "Direct changed".into();
        assert_ne!(
            seed.computed_seed_digest().expect("digest"),
            changed.computed_seed_digest().expect("changed digest")
        );
        assert!(matches!(
            seed.provenance(),
            Ok(PromptProvenance::BuiltIn { .. })
        ));
    }

    #[test]
    fn legacy_conditionals_render_both_branches_and_keep_stray_controls_verbatim() {
        let make = |content: &str, current_draft: &str| {
            let entry = PromptEntry {
                name: "conditional".into(),
                content: content.into(),
                ..PromptEntry::default()
            };
            let mut document = document(entry.clone());
            document.purpose = PromptPurpose::ReplyHelperRoleplay;
            let mut values = PromptRenderValues::default();
            values
                .purpose_values
                .insert(PromptVariable::CurrentDraft, current_draft.into());
            render_prompt(
                &document,
                &PromptRenderContext {
                    conditions: PromptConditionContext::default(),
                    values,
                },
            )
        };
        assert_eq!(
            make("{{#if current_draft}}yes{{else}}no{{/if}}", "draft")
                .expect("true branch")
                .relative[0]
                .content,
            "yes"
        );
        assert_eq!(
            make("{{#if current_draft}}yes{{else}}no{{/if}}", "")
                .expect("false branch")
                .relative[0]
                .content,
            "no"
        );
        let mut lore = document(PromptEntry {
            id: PromptEntryId::new(),
            name: "lore".into(),
            content: "Intro{{#if lorebook}}\n# Lore\n{{lorebook}}{{/if}}".into(),
            ..PromptEntry::default()
        });
        lore.purpose = PromptPurpose::GroupChatRoleplay;
        let mut lore_context = PromptRenderContext::default();
        assert_eq!(
            render_prompt(&lore, &lore_context)
                .expect("empty lore")
                .relative[0]
                .content,
            "Intro"
        );
        lore_context.values.lorebook = "Tides".into();
        assert_eq!(
            render_prompt(&lore, &lore_context).expect("lore").relative[0].content,
            "Intro\n# Lore\nTides"
        );
        for (malformed, rendered) in [
            (
                "{{#if current_draft}}nested {{#if current_draft}}x{{/if}}{{/if}}",
                "{{#if current_draft}}nested x{{/if}}",
            ),
            ("{{#if unknown}}x{{/if}}", "{{#if unknown}}x{{/if}}"),
            ("{{#if current_draft}}x", "{{#if current_draft}}x"),
            ("{{else}}x", "{{else}}x"),
            ("{{/if}}x", "{{/if}}x"),
        ] {
            assert_eq!(
                make(malformed, "draft")
                    .expect("stray controls render")
                    .relative[0]
                    .content,
                rendered
            );
        }
    }

    #[test]
    fn built_in_seed_entry_keys_are_required_bounded_unique_and_digested() {
        let mut first = PromptEntryDraft {
            built_in_entry_key: None,
            name: "first".into(),
            role: PromptEntryRole::System,
            content: "one".into(),
            enabled: true,
            injection_position: PromptEntryPosition::Relative,
            depth: 0,
            conditional_min_messages: None,
            interval_turns: None,
            system_prompt: false,
            conditions: None,
            payload: None,
        };
        let seed = BuiltInPromptSeed {
            key: "app.direct".into(),
            aliases: Vec::new(),
            seed_version: 1,
            metadata: PromptMetadataDraft {
                name: "Direct".into(),
                purpose: PromptPurpose::DirectChat,
                condense: false,
                behavior_version: PromptBehaviorVersion::LegacyV1,
            },
            entries: vec![first.clone()],
            required: true,
            protected: true,
        };
        assert_eq!(
            seed.validate(),
            Err(PromptValidationError::InvalidBuiltInEntryKey)
        );
        first.built_in_entry_key = Some("entry.first".into());
        let mut keyed = seed.clone();
        keyed.entries = vec![first.clone()];
        assert_eq!(keyed.validate(), Ok(()));
        let digest = keyed.computed_seed_digest().expect("seed digest");
        first.built_in_entry_key = Some("entry.second".into());
        keyed.entries = vec![first];
        assert_ne!(
            digest,
            keyed.computed_seed_digest().expect("changed digest")
        );
        keyed.entries.push(keyed.entries[0].clone());
        assert!(matches!(
            keyed.validate(),
            Err(PromptValidationError::DuplicateBuiltInEntryKey(_))
        ));
        let mut too_long = seed;
        too_long.entries = vec![PromptEntryDraft {
            built_in_entry_key: Some("x".repeat(MAX_LABEL_BYTES + 1)),
            ..keyed.entries[0].clone()
        }];
        assert_eq!(
            too_long.validate(),
            Err(PromptValidationError::InvalidBuiltInEntryKey)
        );
    }

    #[test]
    fn prompt_rejects_duplicate_stable_entry_keys() {
        let first = PromptEntry {
            name: "first".into(),
            content: "one".into(),
            built_in_entry_key: Some("same".into()),
            ..PromptEntry::default()
        };
        let mut second = first.clone();
        second.id = PromptEntryId::new();
        let mut prompt = document(first);
        prompt.entries.push(second);
        assert!(matches!(
            prompt.validate(),
            Err(PromptValidationError::DuplicateBuiltInEntryKey(key)) if key == "same"
        ));
    }

    #[test]
    fn stable_entry_keys_are_restricted_to_consistent_built_in_documents() {
        let keyed = PromptEntry {
            name: "keyed".into(),
            content: "one".into(),
            built_in_entry_key: Some("keyed".into()),
            ..PromptEntry::default()
        };
        let mut user = document(keyed.clone());
        assert_eq!(
            user.validate(),
            Err(PromptValidationError::BuiltInEntryKeyOnNonBuiltInPrompt)
        );
        user.provenance = PromptProvenance::BuiltIn {
            key: "catalog".into(),
            seed_version: 1,
            seed_digest: ContentHash::parse("a".repeat(64)).expect("hash"),
            authored_digest: ContentHash::parse("a".repeat(64)).expect("hash"),
            required: false,
            protected: false,
            seed_base: None,
        };
        user.entries.push(PromptEntry {
            name: "legacy".into(),
            content: "two".into(),
            ..PromptEntry::default()
        });
        assert_eq!(user.validate(), Ok(()));
    }

    #[test]
    fn ordinary_entry_mutations_cannot_forge_catalog_keys() {
        let draft = PromptEntryDraft {
            built_in_entry_key: Some("catalog.entry".into()),
            name: "entry".into(),
            role: PromptEntryRole::System,
            content: "one".into(),
            enabled: true,
            injection_position: PromptEntryPosition::Relative,
            depth: 0,
            conditional_min_messages: None,
            interval_turns: None,
            system_prompt: false,
            conditions: None,
            payload: None,
        };
        assert_eq!(
            PromptEntryMutation::Add {
                draft: draft.clone(),
                target: PromptEntryInsertionTarget::Append,
            }
            .validate(),
            Err(PromptValidationError::BuiltInEntryKeyNotAllowed)
        );
        assert_eq!(
            PromptEntryMutation::Replace {
                drafts: vec![draft]
            }
            .validate(),
            Err(PromptValidationError::BuiltInEntryKeyNotAllowed)
        );
    }

    #[test]
    fn prompt_library_query_is_bounded_and_uses_updated_order_contract() {
        let query = PromptLibraryQuery::default();
        assert_eq!(query.status, LifecycleFilter::Active);
        assert_eq!(query.page.limit.get(), 50);
        let encoded = serde_json::to_string(&query).expect("query serializes");
        assert!(encoded.contains("page"));
        assert!(encoded.contains("status"));
        // The adapter contract deliberately documents updated_at DESC, id ASC;
        // no created-order or unbounded list field exists on this DTO.
        assert!(!encoded.contains("createdOrder"));
    }

    fn update_entry(key: &str, content: &str) -> PromptEntryDraft {
        PromptEntryDraft {
            built_in_entry_key: Some(key.into()),
            name: key.into(),
            role: PromptEntryRole::System,
            content: content.into(),
            enabled: true,
            injection_position: PromptEntryPosition::Relative,
            depth: 0,
            conditional_min_messages: None,
            interval_turns: None,
            system_prompt: false,
            conditions: None,
            payload: None,
        }
    }

    fn update_seed(entries: &[(&str, &str)]) -> BuiltInPromptSeed {
        BuiltInPromptSeed {
            key: "core".into(),
            aliases: vec!["legacy-core".into()],
            seed_version: 1,
            metadata: PromptMetadataDraft {
                name: "Core".into(),
                purpose: PromptPurpose::DirectChat,
                condense: false,
                behavior_version: PromptBehaviorVersion::LegacyV1,
            },
            entries: entries
                .iter()
                .map(|(key, content)| update_entry(key, content))
                .collect(),
            required: false,
            protected: false,
        }
    }

    fn held(key: &str, content: &str) -> PromptEntry {
        update_entry(key, content).into_entry(PromptEntryId::new())
    }

    fn update_document(provenance: PromptProvenance, entries: Vec<PromptEntry>) -> PromptDocument {
        PromptDocument {
            id: PromptDocumentId::new(),
            status: LifecycleStatus::Active,
            name: "Core".into(),
            purpose: PromptPurpose::DirectChat,
            entries,
            condense: false,
            behavior_version: PromptBehaviorVersion::LegacyV1,
            provenance,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        }
    }

    fn built_in_document(base: &BuiltInPromptSeed, entries: Vec<PromptEntry>) -> PromptDocument {
        update_document(base.provenance().expect("provenance"), entries)
    }

    fn derived_document(
        base: &BuiltInPromptSeed,
        entries: Vec<PromptEntry>,
        holders: &[(&str, PromptEntryId)],
    ) -> PromptDocument {
        let mut seed_base = base.seed_base();
        for entry in &mut seed_base.entries {
            entry.entry_id = holders
                .iter()
                .find(|(key, _)| *key == entry.entry_key)
                .map(|(_, id)| *id);
        }
        update_document(
            PromptProvenance::Derived {
                source: PromptDocumentId::new(),
                source_name: "Core".into(),
                seed_base: Some(seed_base),
            },
            entries,
        )
    }

    fn kinds(changes: &[PromptBuiltInChange]) -> Vec<(&str, &'static str)> {
        changes
            .iter()
            .map(|change| {
                let kind = match change {
                    PromptBuiltInChange::Added { .. } => "added",
                    PromptBuiltInChange::Updated { .. } => "updated",
                    PromptBuiltInChange::Conflict { .. } => "conflict",
                    PromptBuiltInChange::Removed { .. } => "removed",
                };
                (change.entry_key(), kind)
            })
            .collect()
    }

    #[test]
    fn built_in_update_reports_added_updated_conflict_and_removed() {
        let base = update_seed(&[("a", "a1"), ("b", "b1"), ("c", "c1"), ("d", "d1")]);
        let document = built_in_document(
            &base,
            vec![
                held("a", "a1"),
                held("b", "mine b"),
                held("c", "c1"),
                held("d", "d1"),
            ],
        );
        let next = update_seed(&[("a", "a2"), ("b", "b2"), ("c", "c1"), ("e", "e1")]);
        let changes = built_in_update(&document, &next);
        assert_eq!(
            kinds(&changes),
            vec![
                ("a", "updated"),
                ("b", "conflict"),
                ("e", "added"),
                ("d", "removed")
            ]
        );
        let PromptBuiltInChange::Updated { current, new, .. } = &changes[0] else {
            panic!("updated");
        };
        assert_eq!(current.content, "a1");
        assert_eq!(new.content, "a2");
        let PromptBuiltInChange::Conflict { current, new, .. } = &changes[1] else {
            panic!("conflict");
        };
        assert_eq!(
            (current.content.as_str(), new.content.as_str()),
            ("mine b", "b2")
        );
    }

    #[test]
    fn built_in_update_is_empty_when_the_current_entry_already_equals_the_new_seed() {
        let base = update_seed(&[("a", "a1")]);
        let document = built_in_document(&base, vec![held("a", "a2")]);
        assert!(built_in_update(&document, &update_seed(&[("a", "a2")])).is_empty());
    }

    #[test]
    fn built_in_update_is_empty_when_the_seed_did_not_move() {
        let base = update_seed(&[("a", "a1"), ("b", "b1")]);
        let document = built_in_document(&base, vec![held("a", "mine a")]);
        assert!(built_in_update(&document, &base).is_empty());
    }

    #[test]
    fn built_in_update_without_a_matching_base_is_empty() {
        let base = update_seed(&[("a", "a1")]);
        let next = update_seed(&[("a", "a2")]);
        let mut document = built_in_document(&base, vec![held("a", "a1")]);
        assert_eq!(built_in_update(&document, &next).len(), 1);
        document.provenance.set_seed_base(None);
        assert!(built_in_update(&document, &next).is_empty());
        let mut other = base.seed_base();
        other.built_in_key = "other".into();
        document.provenance.set_seed_base(Some(other));
        assert!(built_in_update(&document, &next).is_empty());
        let mut aliased = base.seed_base();
        aliased.built_in_key = "legacy-core".into();
        document.provenance.set_seed_base(Some(aliased));
        assert_eq!(built_in_update(&document, &next).len(), 1);
    }

    #[test]
    fn built_in_update_finds_derived_entries_by_recorded_id() {
        let base = update_seed(&[("a", "a1"), ("b", "b1")]);
        let mut first = held("a", "a1");
        first.built_in_entry_key = None;
        let mut second = held("b", "mine b");
        second.built_in_entry_key = None;
        let document = derived_document(
            &base,
            vec![second.clone(), first.clone()],
            &[("a", first.id), ("b", second.id)],
        );
        let next = update_seed(&[("a", "a2"), ("b", "b2"), ("c", "c1")]);
        let changes = built_in_update(&document, &next);
        assert_eq!(
            kinds(&changes),
            vec![("a", "updated"), ("b", "conflict"), ("c", "added")]
        );
        let PromptBuiltInChange::Updated { current, .. } = &changes[0] else {
            panic!("updated");
        };
        assert_eq!(current.id, first.id);
        let PromptBuiltInChange::Conflict { current, .. } = &changes[1] else {
            panic!("conflict");
        };
        assert_eq!(current.id, second.id);
    }

    #[test]
    fn a_deleted_entry_stays_deleted_until_the_seed_changes_it() {
        let base = update_seed(&[("a", "a1"), ("b", "b1")]);
        let document = built_in_document(&base, vec![held("b", "b1")]);
        assert!(built_in_update(&document, &base).is_empty());
        let changes = built_in_update(&document, &update_seed(&[("a", "a2"), ("b", "b1")]));
        assert_eq!(kinds(&changes), vec![("a", "added")]);
    }

    #[test]
    fn authored_digest_covers_authored_fields_and_not_identity() {
        let plain = update_entry("a", "text");
        let mut keyless = plain.clone();
        keyless.built_in_entry_key = None;
        assert_eq!(plain.authored_digest(), keyless.authored_digest());
        assert_eq!(
            plain.authored_digest(),
            plain
                .clone()
                .into_entry(PromptEntryId::new())
                .authored_digest()
        );
        let mut changed = plain.clone();
        changed.depth = 1;
        assert_ne!(plain.authored_digest(), changed.authored_digest());
        changed = plain.clone();
        changed.enabled = false;
        assert_ne!(plain.authored_digest(), changed.authored_digest());
    }

    #[test]
    fn old_provenance_rows_decode_without_a_seed_base() {
        let json = r#"{"type":"derived","source":"00000000-0000-0000-0000-000000000001","source_name":"Core"}"#;
        let decoded: PromptProvenance = serde_json::from_str(json).expect("decodes");
        assert_eq!(decoded.seed_base(), None);
        let encoded = serde_json::to_string(&decoded).expect("encodes");
        assert!(!encoded.contains("seed_base"));
    }
}
