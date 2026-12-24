use serde::{Deserialize, Serialize};

/// The ten baseline emotions older app versions require in a file; exports write their old defaults, imports ignore them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct EmotionVector {
    pub warmth: f64,
    pub trust: f64,
    pub calm: f64,
    pub vulnerability: f64,
    pub longing: f64,
    pub hurt: f64,
    pub tension: f64,
    pub irritation: f64,
    pub affection_intensity: f64,
    pub reassurance_need: f64,
}

impl Default for EmotionVector {
    fn default() -> Self {
        Self {
            warmth: 0.45,
            trust: 0.35,
            calm: 0.65,
            vulnerability: 0.2,
            longing: 0.15,
            hurt: 0.05,
            tension: 0.1,
            irritation: 0.05,
            affection_intensity: 0.25,
            reassurance_need: 0.15,
        }
    }
}

/// The four settings, and beside them the nine sliders older app versions require: exports write sliders that translate back to the settings, imports read the sliders only from a file without settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RegulationStyle {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emotion_regulation: Option<lettuce_companions::EmotionRegulation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emotionality: Option<lettuce_companions::Emotionality>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict_behavior: Option<lettuce_companions::ConflictBehavior>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub openness: Option<lettuce_companions::Openness>,
    pub suppression: f64,
    pub volatility: f64,
    pub recovery_speed: f64,
    pub conflict_avoidance: f64,
    pub reassurance_seeking: f64,
    pub protest_behavior: f64,
    pub emotional_transparency: f64,
    pub attachment_activation: f64,
    pub pride: f64,
}

impl Default for RegulationStyle {
    fn default() -> Self {
        Self {
            emotion_regulation: None,
            emotionality: None,
            conflict_behavior: None,
            openness: None,
            suppression: 0.35,
            volatility: 0.25,
            recovery_speed: 0.55,
            conflict_avoidance: 0.45,
            reassurance_seeking: 0.4,
            protest_behavior: 0.2,
            emotional_transparency: 0.55,
            attachment_activation: 0.45,
            pride: 0.3,
        }
    }
}

impl From<&lettuce_companions::RegulationStyle> for RegulationStyle {
    fn from(value: &lettuce_companions::RegulationStyle) -> Self {
        let [
            recovery_speed,
            volatility,
            conflict_avoidance,
            emotional_transparency,
        ] = value.to_sliders();
        Self {
            emotion_regulation: Some(value.emotion_regulation),
            emotionality: Some(value.emotionality),
            conflict_behavior: Some(value.conflict_behavior),
            openness: Some(value.openness),
            volatility,
            recovery_speed,
            conflict_avoidance,
            emotional_transparency,
            ..Self::default()
        }
    }
}

impl From<RegulationStyle> for lettuce_companions::RegulationStyle {
    fn from(value: RegulationStyle) -> Self {
        let sliders = Self::from_sliders(
            value.recovery_speed,
            value.volatility,
            value.conflict_avoidance,
            value.emotional_transparency,
        );
        Self {
            emotion_regulation: value
                .emotion_regulation
                .unwrap_or(sliders.emotion_regulation),
            emotionality: value.emotionality.unwrap_or(sliders.emotionality),
            conflict_behavior: value.conflict_behavior.unwrap_or(sliders.conflict_behavior),
            openness: value.openness.unwrap_or(sliders.openness),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelationshipDefaults {
    pub closeness: f64,
    pub trust: f64,
    pub affection: f64,
    pub tension: f64,
}

impl From<&lettuce_companions::RelationshipDefaults> for RelationshipDefaults {
    fn from(value: &lettuce_companions::RelationshipDefaults) -> Self {
        Self {
            closeness: value.closeness,
            trust: value.trust,
            affection: value.affection,
            tension: value.tension,
        }
    }
}

impl From<RelationshipDefaults> for lettuce_companions::RelationshipDefaults {
    fn from(value: RelationshipDefaults) -> Self {
        Self {
            closeness: value.closeness,
            trust: value.trust,
            affection: value.affection,
            tension: value.tension,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SoulIdentity {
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
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Companion {
    pub soul: SoulIdentity,
    #[serde(default)]
    pub baseline_affect: EmotionVector,
    #[serde(default)]
    pub regulation_style: RegulationStyle,
    pub relationship_defaults: RelationshipDefaults,
    pub authored_facts: Vec<AuthoredFact>,
    pub prompting: Prompting,
    /// Present only in files written before time awareness became a
    /// character setting (`behavior.timeAwareness`); exports never set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_awareness: Option<bool>,
    /// Older app versions require both switches; exports write `true`, imports ignore them.
    #[serde(default = "shared")]
    pub share_memory_across_chats: bool,
    #[serde(default = "shared")]
    pub share_soul_growth_across_chats: bool,
    /// Present only in files written before scheduled notes became a
    /// character-level list (`Character::scheduled_notes`); exports never set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_notes: Option<Vec<ScheduledNote>>,
}

const fn shared() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthoredFact {
    pub key: String,
    pub category: lettuce_companions::SoulCategory,
    pub value: String,
    pub policy: lettuce_companions::SoulFactPolicy,
    pub slot: String,
    pub locked: bool,
    pub weight: f64,
    pub confidence: f64,
    pub evidence_count: u32,
    pub valid_from: i64,
    pub valid_until: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Prompting {
    pub prompt: Option<String>,
    pub style_notes: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledNote {
    pub key: String,
    pub label: String,
    pub content: String,
    pub available_at: i64,
    pub expires_at: Option<i64>,
    pub recurrence: lettuce_companions::ScheduledNoteRecurrence,
    pub recurrence_window_ms: Option<u64>,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub companion: CompanionState,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionState {
    pub soul: Vec<LearnedFact>,
    pub memory: Memory,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Memory {
    pub items: Vec<MemoryItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LearnedFactKind {
    Authored,
    Add,
    Adjust,
    Consolidated,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LearnedFact {
    pub key: String,
    pub category: lettuce_companions::SoulCategory,
    pub value: String,
    pub kind: LearnedFactKind,
    pub policy: lettuce_companions::SoulFactPolicy,
    pub slot: String,
    pub confidence: f64,
    pub evidence_count: u32,
    pub weight: f64,
    pub valid_from: i64,
    pub valid_until: Option<i64>,
    pub locked: bool,
    pub created_at: i64,
    pub supersedes: Vec<String>,
    pub superseded_by: Option<String>,
    pub superseded_at: Option<i64>,
    pub source_memories: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservedPrecision {
    #[serde(alias = "turn")]
    User,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryItem {
    pub key: String,
    pub text: String,
    pub category: Option<lettuce_memory::MemoryCategory>,
    pub origin: lettuce_memory::MemoryOrigin,
    pub observed_at: Option<i64>,
    pub observed_precision: Option<ObservedPrecision>,
    pub supersedes: Vec<String>,
    pub superseded_by: Option<String>,
    pub superseded_at: Option<i64>,
    pub pinned: bool,
    pub cold: bool,
    pub importance: u16,
    pub persistence_importance: u16,
    pub prompt_importance: u16,
    pub volatility: u16,
    pub created_at: i64,
}
