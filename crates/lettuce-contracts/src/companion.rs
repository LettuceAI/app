use serde::{Deserialize, Serialize};

use crate::{FeelingChange, RelationshipChange};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum SoulCategory {
    Essence,
    Traits,
    Backstory,
    Appearance,
    Goals,
    Likes,
    Voice,
    RelationalStyle,
    Vulnerabilities,
    Fears,
    Habits,
    Boundaries,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum SoulFactPolicy {
    Current,
    Adaptive,
    Historical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum SoulFactKind {
    Add,
    Adjust,
    Authored,
    Consolidated,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct SoulFactView {
    pub id: String,
    pub category: SoulCategory,
    pub value: String,
    pub kind: SoulFactKind,
    pub policy: SoulFactPolicy,
    pub slot: String,
    pub confidence: f64,
    pub evidence_count: u32,
    pub weight: f64,
    #[cfg_attr(feature = "specta", specta(type = specta_typescript::Number))]
    pub valid_from: i64,
    #[cfg_attr(feature = "specta", specta(type = Option<specta_typescript::Number>))]
    pub valid_until: Option<i64>,
    pub locked: bool,
    #[cfg_attr(feature = "specta", specta(type = specta_typescript::Number))]
    pub created_at: i64,
    pub source_memory_ids: Vec<String>,
    pub supersedes: Vec<String>,
    pub superseded_by: Option<String>,
    #[cfg_attr(feature = "specta", specta(type = Option<specta_typescript::Number>))]
    pub superseded_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct SoulGrowthView {
    #[cfg_attr(feature = "specta", specta(type = specta_typescript::Number))]
    pub revision: u64,
    pub active_count: u32,
    pub superseded_count: u32,
    pub facts: Vec<SoulFactView>,
}

/// One of the six feelings a companion carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum CompanionFeeling {
    Joy,
    Warmth,
    Affection,
    Sadness,
    Anger,
    Fear,
}

/// How full each feeling is, from 0 (at rest) to 100.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct CompanionFeelings {
    pub joy: f64,
    pub warmth: f64,
    pub affection: f64,
    pub sadness: f64,
    pub anger: f64,
    pub fear: f64,
}

/// How fast a companion's feelings fade.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum CompanionEmotionRegulation {
    Fast,
    Medium,
    Slow,
}

/// How strongly a message moves a companion's feelings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum CompanionEmotionality {
    Even,
    Standard,
    Spirited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum CompanionConflictBehavior {
    StandGround,
    Standard,
    Diplomatic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum CompanionOpenness {
    Standard,
    Vocal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct CompanionRegulationStyle {
    pub emotion_regulation: CompanionEmotionRegulation,
    pub emotionality: CompanionEmotionality,
    pub conflict_behavior: CompanionConflictBehavior,
    pub openness: CompanionOpenness,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct CompanionSoulIdentity {
    pub essence: String,
    pub traits: String,
    pub backstory: String,
    pub appearance: String,
    pub goals: String,
    pub likes: String,
    pub voice: String,
    pub relational_style: String,
    pub vulnerabilities: String,
    pub fears: String,
    pub habits: String,
    pub boundaries: String,
    pub regulation_style: CompanionRegulationStyle,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct CompanionRelationshipDefaults {
    pub closeness: f64,
    pub trust: f64,
    pub affection: f64,
    pub tension: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct CompanionPrompting {
    pub prompt_template_id: Option<String>,
    pub style_notes: String,
}

/// The authored configuration of a companion character.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct CompanionSoulConfigView {
    pub soul: CompanionSoulIdentity,
    pub authored_facts: Vec<SoulFactView>,
    pub relationship_defaults: CompanionRelationshipDefaults,
    pub prompting: CompanionPrompting,
}

/// What the Soul writer drafts and takes as the draft to refine: the Soul
/// identity, the authored facts and the relationship defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct CompanionSoulDraft {
    pub soul: CompanionSoulIdentity,
    pub authored_facts: Vec<SoulFactView>,
    pub relationship_defaults: CompanionRelationshipDefaults,
}

/// A companion's authored Soul configuration with the growth the Soul in
/// effect for the conversation (or the character) has gathered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct CompanionSoulView {
    pub character_id: String,
    pub conversation_id: String,
    pub config: CompanionSoulConfigView,
    pub growth: SoulGrowthView,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct CompanionSoulGetRequest {
    pub character_id: String,
    pub conversation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct CompanionStateGetRequest {
    pub conversation_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct CompanionRelationshipView {
    pub closeness: f64,
    pub trust: f64,
    pub affection: f64,
    pub tension: f64,
    pub stability: f64,
    pub interaction_count: u32,
    #[cfg_attr(feature = "specta", specta(type = specta_typescript::Number))]
    pub last_interaction_at: i64,
}

/// A companion chat's current state: the relationship with the persona the chat uses now, the companion's
/// feelings, those that faded with its last message and the emotion labels that message fired.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct CompanionStateView {
    pub conversation_id: String,
    pub character_id: String,
    pub persona_id: Option<String>,
    pub relationship: CompanionRelationshipView,
    pub feelings: CompanionFeelings,
    pub fading: Vec<CompanionFeeling>,
    pub active_signals: Vec<String>,
    #[cfg_attr(feature = "specta", specta(type = specta_typescript::Number))]
    pub emotions_updated_at: i64,
    #[cfg_attr(feature = "specta", specta(type = specta_typescript::Number))]
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct CompanionSoulGrowthClearRequest {
    pub character_id: String,
    pub conversation_id: String,
    pub client_operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct CompanionSoulGrowthRemoveRequest {
    pub character_id: String,
    pub conversation_id: String,
    pub fact_id: String,
    pub client_operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct CompanionSoulGrowthLockRequest {
    pub character_id: String,
    pub conversation_id: String,
    pub fact_id: String,
    pub locked: bool,
    pub client_operation_id: String,
}

/// Asks the Soul writer to draft a Soul from the character's text and the
/// unsaved draft. The draft arrives as the job's result; nothing is saved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct CompanionSoulWriterRunRequest {
    pub character_name: String,
    pub character_definition: Option<String>,
    pub character_description: Option<String>,
    pub opening_context: Option<String>,
    pub current_soul: Option<CompanionSoulDraft>,
    pub user_notes: Option<String>,
    pub model_profile_id: Option<String>,
    pub client_operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct GroupCompanionStateGetRequest {
    pub conversation_id: String,
}

/// How a group member stands toward another member: the four axes of the
/// member relationship.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct GroupMemberRelationshipView {
    pub target_character_id: String,
    pub closeness: f64,
    pub trust: f64,
    pub affection: f64,
    pub tension: f64,
}

/// One member of a companion-mode group chat: its latest state on the active
/// branch (the initial state while `has_checkpoint` is false: no message has moved it yet), its relationship
/// with the persona the chat uses now and its stance toward the other
/// members.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct GroupCompanionMemberView {
    pub character_id: String,
    pub participant_id: String,
    pub display_name: String,
    pub has_checkpoint: bool,
    pub following: bool,
    pub relationship: CompanionRelationshipView,
    pub feelings: CompanionFeelings,
    pub member_relationships: Vec<GroupMemberRelationshipView>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct GroupCompanionStateView {
    pub members: Vec<GroupCompanionMemberView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct GroupCompanionMessageEffectsRequest {
    pub conversation_id: String,
    pub message_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct GroupMessageAudienceGetRequest {
    pub conversation_id: String,
    pub message_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum GroupAudienceScope {
    Message,
    Onward,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct GroupMessageAudienceSetRequest {
    pub conversation_id: String,
    pub message_id: String,
    pub character_id: String,
    pub heard: bool,
    pub scope: GroupAudienceScope,
    pub client_operation_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct GroupMessageAudienceMemberView {
    pub character_id: String,
    pub display_name: String,
    pub heard: bool,
    pub away_after: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(rename_all = "snake_case")]
pub enum GroupCompanionEffectReason {
    /// The member wrote the message itself.
    Spoke,
    Witnessed,
    Addressed,
    SocialEvent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GroupCompanionEffectTarget {
    Persona,
    Character { character_id: String },
}

/// What one message did to one member for one reason. `target` and
/// `relationship` are both set when the effect moved a relationship, and both
/// absent when it only moved emotions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct GroupCompanionEffectView {
    pub reason: GroupCompanionEffectReason,
    pub social_event: Option<String>,
    pub target: Option<GroupCompanionEffectTarget>,
    pub relationship: Option<RelationshipChange>,
    pub feelings: FeelingChange,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
#[serde(deny_unknown_fields)]
pub struct GroupCompanionMemberEffectView {
    pub character_id: String,
    pub display_name: String,
    pub effects: Vec<GroupCompanionEffectView>,
}
