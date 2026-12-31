use serde::{Deserialize, Serialize};

use crate::{AssetRef, MediaRole, MessageRole};

/// Asks for the request a reply was generated from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct MessagePromptSnapshotRequest {
    pub message_id: String,
}

/// One HTTP request sent for a reply and the untouched answer, retries
/// included. A body is cut short when it is very long.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct ProviderExchange {
    pub url: String,
    pub status: Option<u16>,
    pub content_type: Option<String>,
    pub request_id: Option<String>,
    pub elapsed_ms: u32,
    pub request_body: String,
    pub request_truncated: bool,
    pub response_body: String,
    pub response_truncated: bool,
    pub error: Option<String>,
}

/// The provider calls behind the shown reply. Empty unless developer mode
/// was on when it was generated and the app has not been closed since.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct ProviderExchanges {
    pub exchanges: Vec<ProviderExchange>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum PromptOperation {
    Send,
    Continue,
    Regenerate,
}

/// The model a request was sent to; nothing that identifies the account or
/// its credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct PromptModel {
    pub display_name: String,
    pub external_model_id: String,
    pub provider_kind: String,
}

/// The sampling parameters a request resolved to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct PromptParameters {
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub top_k: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub context_length: Option<u32>,
    pub frequency_penalty: Option<f64>,
    pub presence_penalty: Option<f64>,
    pub repetition_penalty: Option<f64>,
    /// The reasoning budget reserved on top of `max_output_tokens`, when the
    /// model reasons. Part of what a reserving runtime holds back.
    pub reasoning_budget_tokens: Option<u32>,
    /// The whole completion budget a local runtime reserves inside the context
    /// window (`max_output_tokens` + `reasoning_budget_tokens`). Shown as
    /// "reserved for response" in the context-usage bar.
    pub total_completion_allowance: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum PromptPart {
    Text { text: String },
    Media { asset: AssetRef, role: MediaRole },
    ToolCall { name: String, arguments: String },
    ToolResult { name: String, output: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct PromptMessage {
    pub role: MessageRole,
    pub parts: Vec<PromptPart>,
}

/// How much of the chat the request carried and what it is estimated to
/// cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct PromptBudget {
    pub selected_messages: u32,
    pub omitted_messages: u32,
    pub input_bytes: u32,
    pub estimated_input_tokens: u32,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum PromptSectionKind {
    Character,
    Persona,
    Scene,
    Lorebook,
    Memories,
    AuthorNote,
    CompanionState,
    ScheduledNotes,
    GroupCast,
    PromptEntry,
    History,
    Media,
    Tools,
}

/// What one source contributed to the prompt, with its estimated tokens. A
/// lorebook entry or prompt entry is labelled with its title or name, the
/// character and persona with theirs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct PromptSection {
    pub kind: PromptSectionKind,
    pub label: Option<String>,
    pub estimated_tokens: u32,
}

/// Why a request has no per-section breakdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum PromptSectionsUnavailable {
    PredatesBreakdown,
}

/// The request a reply was generated from, exactly as it was recorded when
/// it was sent. The sections are recorded with it, so they show what was
/// sent even when the character, persona or lorebooks changed since.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct PromptSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub used_sources: Option<PromptSources>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "specta", specta(optional))]
    pub speaker_selection: Option<SpeakerSelectionDetails>,
    pub prompt: Option<crate::HistoricalSourceView>,
    pub lorebooks: Vec<crate::HistoricalSourceView>,
    pub turn_id: String,
    pub candidate_id: String,
    pub operation: PromptOperation,
    pub model: PromptModel,
    pub streaming: bool,
    pub parameters: PromptParameters,
    pub messages: Vec<PromptMessage>,
    pub budget: PromptBudget,
    pub sections: Option<Vec<PromptSection>>,
    pub sections_unavailable: Option<PromptSectionsUnavailable>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct PromptSources {
    pub lorebook_entries: Vec<PromptLorebookEntry>,
    pub memories: Vec<PromptMemory>,
    pub memory_summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct PromptLorebookEntry {
    pub lorebook_id: String,
    pub entry_id: String,
    pub lorebook_name: String,
    pub title: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct PromptMemory {
    pub memory_id: Option<String>,
    pub text: String,
    pub match_score_basis_points: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct SpeakerSelectionDetails {
    pub reason: Option<String>,
    pub heuristic_fallback: bool,
}

/// Renders the prompt the next LLM speaker selection would send in a group
/// chat, for a user message that is not sent yet when `user_message` is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct SpeakerSelectionPreviewRequest {
    pub conversation_id: String,
    pub user_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct SpeakerSelectionPreview {
    pub prompt: String,
}

/// One character's share of the replies on the selected branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct ParticipationStat {
    pub participant_id: String,
    pub character_id: Option<String>,
    pub name: String,
    pub enabled: bool,
    pub muted: bool,
    /// Visible replies the participant spoke on the selected branch.
    #[cfg_attr(feature = "specta", specta(type = specta_typescript::Number))]
    pub message_count: u64,
    /// The share of all replies, rounded to a whole percent.
    pub percent: u32,
    pub last_spoke_message_id: Option<String>,
    #[cfg_attr(feature = "specta", specta(type = Option<specta_typescript::Number>))]
    pub last_spoke_at: Option<i64>,
}

/// Who spoke how much on the selected branch, derived from its timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct ParticipationStats {
    pub items: Vec<ParticipationStat>,
    #[cfg_attr(feature = "specta", specta(type = specta_typescript::Number))]
    pub total_messages: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct MessageCompanionEffectRequest {
    pub message_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum CompanionEffectStatus {
    Processing,
    Ready,
    Failed,
    Invalidated,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct RelationshipChange {
    pub closeness: f64,
    pub trust: f64,
    pub affection: f64,
    pub tension: f64,
    pub stability: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct FeelingChange {
    pub joy: f64,
    pub warmth: f64,
    pub affection: f64,
    pub sadness: f64,
    pub anger: f64,
    pub fear: f64,
}

/// One emotion label a message fired and the steps it gives each feeling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct CompanionFiredLabel {
    pub label: String,
    pub steps: FeelingChange,
    /// The label fired beside this one that resolved it, so that it moved nothing.
    pub resolved_by: Option<String>,
}

/// What a message changed about a companion: how the relationship and the feelings moved, the emotion
/// labels it fired and, once the memory cycle settled, the memories it wrote. Everything but the
/// memories is there while the status is still processing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct MessageCompanionEffect {
    pub status: CompanionEffectStatus,
    pub summary: Option<String>,
    pub relationship: RelationshipChange,
    /// Where the relationship stood after the message; none for a row that holds no state.
    pub relationship_levels: Option<RelationshipChange>,
    pub feelings: FeelingChange,
    /// How full the feelings were after the message; none for a row that holds no state.
    pub feeling_levels: Option<crate::companion::CompanionFeelings>,
    pub labels: Vec<CompanionFiredLabel>,
    /// Relationship and emotions were paused in the chat when this message was counted.
    pub paused: bool,
    pub memories_added: Vec<String>,
    pub memories_updated: Vec<String>,
    pub memories_superseded: Vec<String>,
    /// While processing: the messages still missing before the next memory cycle starts by itself.
    #[cfg_attr(feature = "specta", specta(type = Option<specta_typescript::Number>))]
    pub messages_until_memory_cycle: Option<u64>,
}
