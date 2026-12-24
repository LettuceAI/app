use lettuce_types::{
    CharacterId, ConversationId, GenerationAttemptId, GenerationTurnId, OperationRecordId,
    PersonaId, Revision, TimestampMillis, UsageEventId,
};
use serde::{Deserialize, Serialize};

use lettuce_conversations::{
    ChooseCandidate, ChooseCandidateResult, ContinueConversation, ContinueConversationResult,
    ConversationKind, ConversationRepositoryError, CreateConversationResult, EditMessage,
    EditMessageResult, FinalizationDraft, GenerationFinalizationResult, OperationToken,
    PreparedConversationLaunch, SendConversation, SendConversationResult,
};

use crate::effect::CompanionTurnEffectSeed;
use crate::feelings::{
    ConflictBehavior, EmotionRegulation, Emotionality, FeelingBucket, FeelingLevels, MessageAuthor,
    Openness, advance_feelings, advance_relationship, companion_drivers, fading_buckets,
    label_steps, message_steps, relationship_delta_from_drivers, user_message_drivers,
};

/// Decay of turns stored before feelings moved per message; only [`replay_stored_turn`] still uses it.
const DECAY_MINUTES: f64 = 45.0;

/// The four authored settings of how a companion handles feelings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "RegulationStyleRecord")]
pub struct RegulationStyle {
    pub emotion_regulation: EmotionRegulation,
    pub emotionality: Emotionality,
    pub conflict_behavior: ConflictBehavior,
    pub openness: Openness,
}

/// The stored shape of [`RegulationStyle`]: older documents carry nine sliders from 0 to 1, of which four translate and five are dropped.
#[derive(Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
#[derive(Default)]
struct RegulationStyleRecord {
    emotion_regulation: Option<EmotionRegulation>,
    emotionality: Option<Emotionality>,
    conflict_behavior: Option<ConflictBehavior>,
    openness: Option<Openness>,
    recovery_speed: Option<f64>,
    volatility: Option<f64>,
    conflict_avoidance: Option<f64>,
    emotional_transparency: Option<f64>,
    #[serde(rename = "suppression")]
    _suppression: Option<f64>,
    #[serde(rename = "reassuranceSeeking")]
    _reassurance_seeking: Option<f64>,
    #[serde(rename = "protestBehavior")]
    _protest_behavior: Option<f64>,
    #[serde(rename = "attachmentActivation")]
    _attachment_activation: Option<f64>,
    #[serde(rename = "pride")]
    _pride: Option<f64>,
}

impl RegulationStyle {
    /// Translates the four sliders of older versions (0 to 1) that live on as settings.
    #[must_use]
    pub fn from_sliders(
        recovery_speed: f64,
        volatility: f64,
        conflict_avoidance: f64,
        emotional_transparency: f64,
    ) -> Self {
        let percent = |slider: f64| (slider * 100.0).round();
        Self {
            emotion_regulation: match percent(recovery_speed) {
                value if value <= 33.0 => EmotionRegulation::Slow,
                value if value >= 67.0 => EmotionRegulation::Fast,
                _ => EmotionRegulation::Medium,
            },
            emotionality: match percent(volatility) {
                value if value <= 15.0 => Emotionality::Even,
                value if value > 45.0 => Emotionality::Spirited,
                _ => Emotionality::Standard,
            },
            conflict_behavior: match percent(conflict_avoidance) {
                value if value <= 33.0 => ConflictBehavior::StandGround,
                value if value >= 67.0 => ConflictBehavior::Diplomatic,
                _ => ConflictBehavior::Standard,
            },
            openness: if percent(emotional_transparency) >= 67.0 {
                Openness::Vocal
            } else {
                Openness::Standard
            },
        }
    }

    /// Slider values an older version reads these settings back from.
    #[must_use]
    pub const fn to_sliders(&self) -> [f64; 4] {
        [
            match self.emotion_regulation {
                EmotionRegulation::Slow => 0.2,
                EmotionRegulation::Medium => 0.55,
                EmotionRegulation::Fast => 0.8,
            },
            match self.emotionality {
                Emotionality::Even => 0.1,
                Emotionality::Standard => 0.25,
                Emotionality::Spirited => 0.6,
            },
            match self.conflict_behavior {
                ConflictBehavior::StandGround => 0.2,
                ConflictBehavior::Standard => 0.45,
                ConflictBehavior::Diplomatic => 0.8,
            },
            match self.openness {
                Openness::Standard => 0.55,
                Openness::Vocal => 0.8,
            },
        ]
    }
}

impl From<RegulationStyleRecord> for RegulationStyle {
    fn from(record: RegulationStyleRecord) -> Self {
        // A slider a document lacks stood at its default, which is the middle setting.
        let sliders = Self::from_sliders(
            record.recovery_speed.unwrap_or(0.55),
            record.volatility.unwrap_or(0.25),
            record.conflict_avoidance.unwrap_or(0.45),
            record.emotional_transparency.unwrap_or(0.55),
        );
        Self {
            emotion_regulation: record
                .emotion_regulation
                .unwrap_or(sliders.emotion_regulation),
            emotionality: record.emotionality.unwrap_or(sliders.emotionality),
            conflict_behavior: record
                .conflict_behavior
                .unwrap_or(sliders.conflict_behavior),
            openness: record.openness.unwrap_or(sliders.openness),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct RelationshipDefaults {
    pub closeness: f64,
    pub trust: f64,
    pub affection: f64,
    pub tension: f64,
}

impl Default for RelationshipDefaults {
    fn default() -> Self {
        Self {
            closeness: 0.1,
            trust: 0.1,
            affection: 0.05,
            tension: 0.0,
        }
    }
}

impl RelationshipDefaults {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        [self.closeness, self.trust, self.affection]
            .into_iter()
            .all(|value| value.is_finite() && (-1.0..=1.0).contains(&value))
            && self.tension.is_finite()
            && (0.0..=1.0).contains(&self.tension)
    }
}

/// The companion's feelings as its last own message left them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "EmotionalStateRecord")]
pub struct EmotionalState {
    pub levels: FeelingLevels,
    /// Buckets the last own message lowered.
    pub fading: Vec<FeelingBucket>,
    pub updated_at: TimestampMillis,
}

impl EmotionalState {
    #[must_use]
    pub fn resting(updated_at: TimestampMillis) -> Self {
        Self {
            levels: FeelingLevels::default(),
            fading: Vec::new(),
            updated_at,
        }
    }
}

/// The stored shape of [`EmotionalState`]: what older versions stored of their ten emotions is read and dropped, so those feelings start at rest.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmotionalStateRecord {
    #[serde(default)]
    levels: FeelingLevels,
    #[serde(default)]
    fading: Vec<FeelingBucket>,
    updated_at: TimestampMillis,
    #[serde(default, rename = "felt")]
    _felt: serde::de::IgnoredAny,
    #[serde(default, rename = "expressed")]
    _expressed: serde::de::IgnoredAny,
    #[serde(default, rename = "blocked")]
    _blocked: serde::de::IgnoredAny,
    #[serde(default, rename = "momentum")]
    _momentum: serde::de::IgnoredAny,
    #[serde(default, rename = "active_drivers")]
    _active_drivers: serde::de::IgnoredAny,
    #[serde(default, rename = "confidence")]
    _confidence: serde::de::IgnoredAny,
}

impl From<EmotionalStateRecord> for EmotionalState {
    fn from(record: EmotionalStateRecord) -> Self {
        Self {
            levels: record.levels,
            fading: record.fading,
            updated_at: record.updated_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelationshipState {
    pub closeness: f64,
    pub trust: f64,
    pub affection: f64,
    pub tension: f64,
    pub stability: f64,
    pub interaction_count: u32,
    pub last_interaction_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionRuntimeState {
    pub emotional_state: EmotionalState,
    pub relationship_state: RelationshipState,
    pub active_signals: Vec<String>,
    pub updated_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelationshipDelta {
    pub closeness: f64,
    pub trust: f64,
    pub affection: f64,
    pub tension: f64,
    pub stability: f64,
}

/// One message as the classifier read it.
#[derive(Debug, Clone, PartialEq)]
pub struct CompanionTurnInput {
    /// The labels the message fires ([`fired_labels`]).
    pub fired: Vec<String>,
    pub author: MessageAuthor,
    pub now: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompanionTurnTransition {
    pub previous: CompanionRuntimeState,
    pub effect_baseline: CompanionRuntimeState,
    pub current: CompanionRuntimeState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionStateOwner {
    pub conversation_id: ConversationId,
    pub character_id: CharacterId,
    pub persona_id: Option<PersonaId>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompanionStateSnapshot {
    pub owner: CompanionStateOwner,
    pub state: CompanionRuntimeState,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompanionStateReplacement {
    pub state: CompanionRuntimeState,
    pub applied_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionStateApplyReceipt {
    pub operation_id: OperationRecordId,
    pub owner: CompanionStateOwner,
    pub expected_session_revision: Revision,
    pub resulting_session_revision: Revision,
    pub expected_relationship_revision: Revision,
    pub resulting_relationship_revision: Revision,
    pub applied_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompanionStateRepositoryError {
    NotFound,
    AlreadyExists,
    Conflict,
    Invalid { reason: String },
    OperationMismatch,
    Corrupt { reason: String },
    Failure { reason: String },
}

pub trait CompanionStateRepository: Send + Sync {
    fn create(
        &self,
        owner: CompanionStateOwner,
        initial: CompanionRuntimeState,
        now: TimestampMillis,
    ) -> Result<CompanionStateSnapshot, CompanionStateRepositoryError>;

    fn get(
        &self,
        owner: CompanionStateOwner,
    ) -> Result<Option<CompanionStateSnapshot>, CompanionStateRepositoryError>;

    fn get_continuity_episode(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<CompanionContinuityEpisode>, CompanionStateRepositoryError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionContinuityEpisode {
    pub conversation_id: ConversationId,
    pub character_id: CharacterId,
    pub persona_id: Option<PersonaId>,
    pub episode_index: u32,
    pub previous_conversation_id: Option<ConversationId>,
    pub started_at: TimestampMillis,
    pub ended_at: Option<TimestampMillis>,
    pub updated_at: TimestampMillis,
}

#[derive(Debug)]
pub struct PreparedCompanionLaunch {
    conversation: PreparedConversationLaunch,
    owner: CompanionStateOwner,
    initial: CompanionRuntimeState,
    time_awareness: bool,
}

impl PreparedCompanionLaunch {
    pub fn new(
        conversation: PreparedConversationLaunch,
        owner: CompanionStateOwner,
        initial: CompanionRuntimeState,
    ) -> Result<Self, CompanionLaunchRepositoryError> {
        let plan = conversation.plan();
        let character_matches = matches!(&plan.kind, ConversationKind::Direct(details)
            if details.character.source_id == owner.character_id)
            && plan.conversation_id == owner.conversation_id;
        if !character_matches {
            return Err(CompanionLaunchRepositoryError::Invalid {
                reason:
                    "the launch plan is not a direct conversation with the state owner character"
                        .to_owned(),
            });
        }
        validate_runtime_state(&initial).map_err(|error| {
            CompanionLaunchRepositoryError::Invalid {
                reason: format!("the initial runtime state is invalid: {error:?}"),
            }
        })?;
        Ok(Self {
            conversation,
            owner,
            initial,
            time_awareness: false,
        })
    }

    /// Starts the conversation time aware, the character's default for new
    /// conversations.
    #[must_use]
    pub fn with_time_awareness(mut self, time_awareness: bool) -> Self {
        self.time_awareness = time_awareness;
        self
    }

    #[must_use]
    pub const fn time_awareness(&self) -> bool {
        self.time_awareness
    }

    #[must_use]
    pub fn conversation(&self) -> &PreparedConversationLaunch {
        &self.conversation
    }

    #[must_use]
    pub fn into_parts(
        self,
    ) -> (
        PreparedConversationLaunch,
        CompanionStateOwner,
        CompanionRuntimeState,
    ) {
        (self.conversation, self.owner, self.initial)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompanionLaunchRepositoryError {
    Conversation(ConversationRepositoryError),
    State(CompanionStateRepositoryError),
    Invalid { reason: String },
}

pub trait CompanionConversationCreator: Send + Sync {
    fn create_companion_conversation(
        &self,
        launch: PreparedCompanionLaunch,
        now: TimestampMillis,
    ) -> Result<CreateConversationResult, CompanionLaunchRepositoryError>;
}

#[derive(Debug)]
pub struct PreparedCompanionSend {
    command: SendConversation,
    owner: CompanionStateOwner,
    replacement: CompanionStateReplacement,
    effect_seed: CompanionTurnEffectSeed,
}

impl PreparedCompanionSend {
    /// `effect_seed` always carries the turn's pre/post checkpoint so the state is
    /// logged on every send; `track_memory` gates only the dynamic-memory draft
    /// (which a memory job later settles) — the state log is unconditional.
    pub fn new(
        command: SendConversation,
        owner: CompanionStateOwner,
        replacement: CompanionStateReplacement,
        effect_seed: CompanionTurnEffectSeed,
    ) -> Result<Self, CompanionSendRepositoryError> {
        command
            .validate()
            .map_err(|error| CompanionSendRepositoryError::Invalid {
                reason: format!("the send command failed validation: {error}"),
            })?;
        if command.conversation_id != owner.conversation_id
            || validate_runtime_state(&replacement.state).is_err()
            || effect_seed.validate().is_err()
        {
            return Err(CompanionSendRepositoryError::Invalid {
                reason: "the send replacement state, effect seed or conversation does not validate"
                    .to_owned(),
            });
        }
        Ok(Self {
            command,
            owner,
            replacement,
            effect_seed,
        })
    }

    #[must_use]
    pub fn command(&self) -> &SendConversation {
        &self.command
    }

    #[must_use]
    pub fn into_parts(
        self,
    ) -> (
        SendConversation,
        CompanionStateOwner,
        CompanionStateReplacement,
        CompanionTurnEffectSeed,
    ) {
        (self.command, self.owner, self.replacement, self.effect_seed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompanionSendRepositoryError {
    Conversation(ConversationRepositoryError),
    Invalid { reason: String },
}

pub trait CompanionConversationSender: Send + Sync {
    fn begin_companion_send(
        &self,
        prepared: PreparedCompanionSend,
        now: TimestampMillis,
    ) -> Result<SendConversationResult, CompanionSendRepositoryError>;
}

/// The companion half of finalizing a generated reply: the state the reply moves
/// the companion to and the effect it seeds (`actor = Companion`, its `pre_state`
/// the post-user checkpoint). Written in the same transaction as the reply so the
/// message and its emotional effect commit together, mirroring `PreparedCompanionSend`.
#[derive(Debug)]
pub struct PreparedCompanionReply {
    owner: CompanionStateOwner,
    replacement: CompanionStateReplacement,
    effect_seed: CompanionTurnEffectSeed,
}

impl PreparedCompanionReply {
    pub fn new(
        owner: CompanionStateOwner,
        replacement: CompanionStateReplacement,
        effect_seed: CompanionTurnEffectSeed,
    ) -> Result<Self, CompanionFinalizeRepositoryError> {
        if validate_runtime_state(&replacement.state).is_err() || effect_seed.validate().is_err() {
            return Err(CompanionFinalizeRepositoryError::Invalid {
                reason: "the reply replacement state or effect seed does not validate".to_owned(),
            });
        }
        Ok(Self {
            owner,
            replacement,
            effect_seed,
        })
    }

    #[must_use]
    pub fn into_parts(
        self,
    ) -> (
        CompanionStateOwner,
        CompanionStateReplacement,
        CompanionTurnEffectSeed,
    ) {
        (self.owner, self.replacement, self.effect_seed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompanionFinalizeRepositoryError {
    Conversation(ConversationRepositoryError),
    Invalid { reason: String },
}

/// Finalizes a generated reply and commits the companion's own emotional effect
/// in one transaction. The plain `finalize_generation` stays for non-companion
/// chats; this is its companion-aware twin, parallel to `begin_companion_send`.
pub trait CompanionConversationFinalizer: Send + Sync {
    #[allow(clippy::too_many_arguments)]
    fn finalize_companion_generation(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        expected_conversation_revision: Revision,
        expected_turn_revision: Revision,
        operation: &OperationToken,
        draft: FinalizationDraft,
        usage_event_id: UsageEventId,
        prepared: PreparedCompanionReply,
        now: TimestampMillis,
    ) -> Result<GenerationFinalizationResult, CompanionFinalizeRepositoryError>;
}

/// The companion half of editing a reply: the state the recomputed reply moves
/// the companion to (from the fixed `pre_state`) and the effect it reseeds on the
/// turn whose draft carries that checkpoint. Written in the edit's transaction so
/// the new text and its effect commit together.
#[derive(Debug)]
pub struct PreparedCompanionEdit {
    owner: CompanionStateOwner,
    replacement: CompanionStateReplacement,
    effect_seed: CompanionTurnEffectSeed,
}

impl PreparedCompanionEdit {
    pub fn new(
        owner: CompanionStateOwner,
        replacement: CompanionStateReplacement,
        effect_seed: CompanionTurnEffectSeed,
    ) -> Result<Self, CompanionEditRepositoryError> {
        if validate_runtime_state(&replacement.state).is_err() || effect_seed.validate().is_err() {
            return Err(CompanionEditRepositoryError::Invalid {
                reason: "the edit replacement state or effect seed does not validate".to_owned(),
            });
        }
        Ok(Self {
            owner,
            replacement,
            effect_seed,
        })
    }

    #[must_use]
    pub fn into_parts(
        self,
    ) -> (
        CompanionStateOwner,
        CompanionStateReplacement,
        CompanionTurnEffectSeed,
    ) {
        (self.owner, self.replacement, self.effect_seed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompanionEditRepositoryError {
    Conversation(ConversationRepositoryError),
    Invalid { reason: String },
}

/// Edits a companion reply and recomputes its emotional effect from the fixed
/// pre-state in one transaction. The plain `edit_message` stays for everything
/// else; this is its companion-aware twin, parallel to `begin_companion_send`
/// and `finalize_companion_generation`.
pub trait CompanionConversationEditor: Send + Sync {
    fn edit_message_with_companion(
        &self,
        command: &EditMessage,
        prepared: PreparedCompanionEdit,
        now: TimestampMillis,
    ) -> Result<EditMessageResult, CompanionEditRepositoryError>;

    /// Switches a companion reply to another candidate (a swipe-back) and
    /// recomputes its effect from the fixed pre-state in the same transaction.
    /// `prepared` carries the recompute for the chosen candidate's text.
    fn choose_candidate_with_companion(
        &self,
        command: &ChooseCandidate,
        prepared: PreparedCompanionEdit,
        now: TimestampMillis,
    ) -> Result<ChooseCandidateResult, CompanionEditRepositoryError>;
}

/// Saves a message whose new text has no known effect. What its old text did to the companions goes in the same transaction, so their state is the one before the message; a chat outside companion mode loses nothing.
pub trait CompanionEffectForgetter: Send + Sync {
    fn edit_message_forgetting_effect(
        &self,
        command: &EditMessage,
        now: TimestampMillis,
    ) -> Result<EditMessageResult, ConversationRepositoryError>;

    fn choose_candidate_forgetting_effect(
        &self,
        command: &ChooseCandidate,
        now: TimestampMillis,
    ) -> Result<ChooseCandidateResult, ConversationRepositoryError>;

    #[allow(clippy::too_many_arguments)]
    fn finalize_generation_forgetting_effect(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        expected_conversation_revision: Revision,
        expected_turn_revision: Revision,
        operation: &OperationToken,
        draft: FinalizationDraft,
        usage_event_id: UsageEventId,
        now: TimestampMillis,
    ) -> Result<GenerationFinalizationResult, ConversationRepositoryError>;
}

#[derive(Debug)]
pub struct PreparedCompanionContinue {
    command: ContinueConversation,
}

impl PreparedCompanionContinue {
    pub fn new(command: ContinueConversation) -> Result<Self, CompanionContinueRepositoryError> {
        lettuce_conversations::ConversationMutation::Continue(command.clone())
            .validate()
            .map_err(|error| CompanionContinueRepositoryError::Invalid {
                reason: format!("the continue command failed validation: {error}"),
            })?;
        Ok(Self { command })
    }

    #[must_use]
    pub fn into_command(self) -> ContinueConversation {
        self.command
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompanionContinueRepositoryError {
    Conversation(ConversationRepositoryError),
    Invalid { reason: String },
}

pub trait CompanionConversationContinuer: Send + Sync {
    fn begin_companion_continue(
        &self,
        prepared: PreparedCompanionContinue,
        now: TimestampMillis,
    ) -> Result<ContinueConversationResult, CompanionContinueRepositoryError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelationshipAxis {
    Closeness,
    Trust,
    Affection,
}

#[derive(Debug, Clone, Copy)]
struct AxisDynamics {
    neg_mult: f64,
    recovery_rate: f64,
}

const TRUST_DYN: AxisDynamics = AxisDynamics {
    neg_mult: 1.6,
    recovery_rate: 0.012,
};
const AFFECTION_DYN: AxisDynamics = AxisDynamics {
    neg_mult: 1.4,
    recovery_rate: 0.018,
};
const CLOSENESS_DYN: AxisDynamics = AxisDynamics {
    neg_mult: 1.3,
    recovery_rate: 0.02,
};
// Steps are small now, so a message recovers a quarter of what older versions did.
const RECOVERY_SHARE: f64 = 0.25;

/// One message on an axis: a step that does not lower it also lets a value below its start recover a little.
#[must_use]
pub fn move_axis(axis: RelationshipAxis, current: f64, raw_delta: f64, start: f64) -> f64 {
    let cfg = match axis {
        RelationshipAxis::Closeness => CLOSENESS_DYN,
        RelationshipAxis::Trust => TRUST_DYN,
        RelationshipAxis::Affection => AFFECTION_DYN,
    };
    if raw_delta < 0.0 {
        return clamp_signed(current + raw_delta * cfg.neg_mult * (1.0 + current).max(0.0));
    }
    let moved = current + raw_delta * (1.0 - current).max(0.0);
    let gap = moved - start;
    let recovered = if gap < 0.0 {
        moved - cfg.recovery_rate * RECOVERY_SHARE * gap
    } else {
        moved
    };
    clamp_signed(recovered)
}

/// The axis rule of older versions, kept for replaying their stored turns.
#[must_use]
pub fn apply_bipolar_delta(
    axis: RelationshipAxis,
    current: f64,
    raw_delta: f64,
    baseline: f64,
) -> f64 {
    let cfg = match axis {
        RelationshipAxis::Closeness => CLOSENESS_DYN,
        RelationshipAxis::Trust => TRUST_DYN,
        RelationshipAxis::Affection => AFFECTION_DYN,
    };
    let d = if raw_delta < 0.0 {
        raw_delta * cfg.neg_mult
    } else {
        raw_delta
    };
    let headroom = if d >= 0.0 {
        1.0 - current
    } else {
        1.0 + current
    };
    let v = current + d * headroom.max(0.0);
    let gap = v - baseline;
    let out = if gap < 0.0 {
        v - cfg.recovery_rate * gap
    } else {
        v
    };
    clamp_signed(out)
}

#[must_use]
pub fn initial_runtime_state(relationship: &RelationshipDefaults) -> CompanionRuntimeState {
    CompanionRuntimeState {
        emotional_state: EmotionalState::resting(TimestampMillis::UNIX_EPOCH),
        relationship_state: RelationshipState {
            closeness: relationship.closeness,
            trust: relationship.trust,
            affection: relationship.affection,
            tension: relationship.tension,
            stability: 0.5,
            interaction_count: 0,
            last_interaction_at: TimestampMillis::UNIX_EPOCH,
        },
        active_signals: Vec::new(),
        updated_at: TimestampMillis::UNIX_EPOCH,
    }
}

#[must_use]
fn elapsed_minutes(previous: TimestampMillis, now: TimestampMillis) -> f64 {
    if previous == TimestampMillis::UNIX_EPOCH || now <= previous {
        0.0
    } else {
        (now.get() - previous.get()) as f64 / 60_000.0
    }
}

/// One message: the companion's own moves its feelings, and either side's moves the relationship through the two buckets that drive it.
#[must_use]
pub fn apply_turn(
    state: &CompanionRuntimeState,
    style: &RegulationStyle,
    relationship_defaults: &RelationshipDefaults,
    input: &CompanionTurnInput,
) -> CompanionTurnTransition {
    let previous = state.clone();
    let mut current = state.clone();
    let steps = message_steps(&input.fired);
    let drivers = match input.author {
        MessageAuthor::Companion => {
            let levels = advance_feelings(
                &state.emotional_state.levels,
                &steps,
                style.emotion_regulation,
                style.emotionality,
            );
            current.emotional_state = EmotionalState {
                fading: fading_buckets(&state.emotional_state.levels, &steps),
                levels,
                updated_at: input.now,
            };
            companion_drivers(&levels, &steps)
        }
        MessageAuthor::User => user_message_drivers(&steps),
    };
    let delta = relationship_delta_from_drivers(&drivers, input.author);
    current.relationship_state =
        advance_relationship(&state.relationship_state, relationship_defaults, &delta);
    current.relationship_state.interaction_count += 1;
    current.relationship_state.last_interaction_at = input.now;
    // A chat clock set back must not leave the feelings stamped later than the state.
    current.emotional_state.updated_at = input.now;
    current.active_signals = input
        .fired
        .iter()
        .filter(|label| label_steps(label).is_some())
        .cloned()
        .collect();
    current.updated_at = input.now;
    CompanionTurnTransition {
        effect_baseline: previous.clone(),
        previous,
        current,
    }
}

/// Rebuilds the relationship a turn of an older version left, from the state before it and its stored deltas. Those deltas sit on that version's time-based decay, so it is repeated here; the feelings of such a turn are not carried over and rest.
#[must_use]
pub fn replay_stored_turn(
    previous: &CompanionRuntimeState,
    relationship_defaults: &RelationshipDefaults,
    seed: &CompanionTurnEffectSeed,
    now: TimestampMillis,
) -> CompanionRuntimeState {
    let elapsed_minutes = elapsed_minutes(previous.updated_at, now);
    let before = &previous.relationship_state;
    let tension = clamp01(before.tension * (-elapsed_minutes / (DECAY_MINUTES * 2.0)).exp());
    let stability =
        clamp01(before.stability + ((0.55 - tension) * 0.02) + (elapsed_minutes / 180.0).min(0.05));
    let settled = |axis, value, start| apply_bipolar_delta(axis, value, 0.0, start);
    let delta = &seed.relationship_delta;
    CompanionRuntimeState {
        emotional_state: EmotionalState::resting(now),
        relationship_state: RelationshipState {
            closeness: clamp_signed(
                settled(
                    RelationshipAxis::Closeness,
                    before.closeness,
                    relationship_defaults.closeness,
                ) + delta.closeness,
            ),
            trust: clamp_signed(
                settled(
                    RelationshipAxis::Trust,
                    before.trust,
                    relationship_defaults.trust,
                ) + delta.trust,
            ),
            affection: clamp_signed(
                settled(
                    RelationshipAxis::Affection,
                    before.affection,
                    relationship_defaults.affection,
                ) + delta.affection,
            ),
            tension: clamp01(tension + delta.tension),
            stability: clamp01(stability + delta.stability),
            interaction_count: before.interaction_count.saturating_add(1),
            last_interaction_at: now,
        },
        active_signals: Vec::new(),
        updated_at: now,
    }
}

pub fn validate_runtime_state(
    state: &CompanionRuntimeState,
) -> Result<(), CompanionStateRepositoryError> {
    let emotional = &state.emotional_state;
    let relationship = &state.relationship_state;
    if !emotional.levels.is_valid()
        || !signed(relationship.closeness)
        || !signed(relationship.trust)
        || !signed(relationship.affection)
        || !unit(relationship.tension)
        || !unit(relationship.stability)
        || emotional.updated_at > state.updated_at
        || state
            .active_signals
            .iter()
            .any(|value| value.trim().is_empty())
    {
        return Err(CompanionStateRepositoryError::Invalid { reason: "the runtime state has an out-of-range value, a timestamp order violation or a blank signal".to_owned() });
    }
    Ok(())
}

fn unit(value: f64) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}

fn signed(value: f64) -> bool {
    value.is_finite() && (-1.0..=1.0).contains(&value)
}

fn clamp01(value: f64) -> f64 {
    value.clamp(0.0, 1.0)
}

fn clamp_signed(value: f64) -> f64 {
    value.clamp(-1.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(author: MessageAuthor, fired: &[&str], at: i64) -> CompanionTurnInput {
        CompanionTurnInput {
            fired: fired.iter().map(|label| (*label).to_owned()).collect(),
            author,
            now: TimestampMillis::new(at),
        }
    }

    fn turn(
        state: &CompanionRuntimeState,
        author: MessageAuthor,
        fired: &[&str],
    ) -> CompanionRuntimeState {
        apply_turn(
            state,
            &RegulationStyle::default(),
            &RelationshipDefaults::default(),
            &input(author, fired, 1_000),
        )
        .current
    }

    fn close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "{actual} is not {expected}"
        );
    }

    #[test]
    fn a_fresh_state_rests_and_starts_from_the_authored_relationship() {
        let defaults = RelationshipDefaults {
            closeness: 0.3,
            trust: -0.2,
            affection: 0.1,
            tension: 0.4,
        };
        let state = initial_runtime_state(&defaults);
        assert_eq!(state.emotional_state.levels, FeelingLevels::default());
        assert!(state.emotional_state.fading.is_empty());
        let relationship = &state.relationship_state;
        assert_eq!(
            (
                relationship.closeness,
                relationship.trust,
                relationship.affection,
                relationship.tension
            ),
            (0.3, -0.2, 0.1, 0.4)
        );
        assert_eq!(relationship.stability, 0.5);
        validate_runtime_state(&state).expect("valid state");
    }

    #[test]
    fn old_sliders_translate_into_the_four_settings_at_the_agreed_bounds() {
        let style = |json: &str| serde_json::from_str::<RegulationStyle>(json).expect("style");
        for (recovery, expected) in [
            (0.0, EmotionRegulation::Slow),
            (0.33, EmotionRegulation::Slow),
            (0.34, EmotionRegulation::Medium),
            (0.66, EmotionRegulation::Medium),
            (0.67, EmotionRegulation::Fast),
            (1.0, EmotionRegulation::Fast),
        ] {
            let read = style(&format!(r#"{{"recoverySpeed":{recovery}}}"#));
            assert_eq!(read.emotion_regulation, expected, "{recovery}");
        }
        for (volatility, expected) in [
            (0.15, Emotionality::Even),
            (0.16, Emotionality::Standard),
            (0.45, Emotionality::Standard),
            (0.46, Emotionality::Spirited),
        ] {
            let read = style(&format!(r#"{{"volatility":{volatility}}}"#));
            assert_eq!(read.emotionality, expected, "{volatility}");
        }
        for (avoidance, expected) in [
            (0.33, ConflictBehavior::StandGround),
            (0.34, ConflictBehavior::Standard),
            (0.66, ConflictBehavior::Standard),
            (0.67, ConflictBehavior::Diplomatic),
        ] {
            let read = style(&format!(r#"{{"conflictAvoidance":{avoidance}}}"#));
            assert_eq!(read.conflict_behavior, expected, "{avoidance}");
        }
        assert_eq!(
            style(r#"{"emotionalTransparency":0.66}"#).openness,
            Openness::Standard
        );
        assert_eq!(
            style(r#"{"emotionalTransparency":0.67}"#).openness,
            Openness::Vocal
        );

        // The defaults of the nine sliders are the four middle settings; the five dropped sliders are read and ignored.
        let old_default = style(
            r#"{"suppression":0.35,"volatility":0.25,"recoverySpeed":0.55,"conflictAvoidance":0.45,"reassuranceSeeking":0.4,"protestBehavior":0.2,"emotionalTransparency":0.55,"attachmentActivation":0.45,"pride":0.3}"#,
        );
        assert_eq!(old_default, RegulationStyle::default());
        assert_eq!(style("{}"), RegulationStyle::default());
        assert!(serde_json::from_str::<RegulationStyle>(r#"{"unknown":1}"#).is_err());
        for style in [
            old_default,
            RegulationStyle::from_sliders(0.1, 0.9, 0.1, 0.9),
            RegulationStyle::from_sliders(0.9, 0.0, 0.9, 0.0),
        ] {
            let [recovery, volatility, conflict, transparency] = style.to_sliders();
            assert_eq!(
                RegulationStyle::from_sliders(recovery, volatility, conflict, transparency),
                style
            );
        }
    }

    #[test]
    fn the_four_settings_round_trip_and_win_over_an_old_slider() {
        let style = RegulationStyle {
            emotion_regulation: EmotionRegulation::Fast,
            emotionality: Emotionality::Spirited,
            conflict_behavior: ConflictBehavior::StandGround,
            openness: Openness::Vocal,
        };
        let json = serde_json::to_value(style).expect("json");
        assert_eq!(
            json,
            serde_json::json!({
                "emotionRegulation": "fast",
                "emotionality": "spirited",
                "conflictBehavior": "stand_ground",
                "openness": "vocal"
            })
        );
        assert_eq!(
            serde_json::from_value::<RegulationStyle>(json).expect("style"),
            style
        );
        let both: RegulationStyle =
            serde_json::from_str(r#"{"emotionRegulation":"fast","recoverySpeed":0.1}"#)
                .expect("style");
        assert_eq!(both.emotion_regulation, EmotionRegulation::Fast);
    }

    #[test]
    fn a_state_of_an_older_version_loads_with_resting_feelings_and_its_relationship() {
        let vector = r#"{"warmth":0.4,"trust":0.3,"calm":0.6,"vulnerability":0.2,"longing":0.1,"hurt":0.0,"tension":0.1,"irritation":0.0,"affectionIntensity":0.2,"reassuranceNeed":0.1}"#;
        let stored = format!(
            r#"{{"emotional_state":{{"felt":{vector},"expressed":{vector},"blocked":{vector},"momentum":{vector},"active_drivers":["warmth"],"confidence":0.7,"updated_at":5000}},"relationship_state":{{"closeness":0.42,"trust":-0.1,"affection":0.3,"tension":0.2,"stability":0.6,"interaction_count":12,"last_interaction_at":5000}},"active_signals":["warmth"],"updated_at":5000}}"#
        );
        let state: CompanionRuntimeState = serde_json::from_str(&stored).expect("older state");
        assert_eq!(
            state.emotional_state,
            EmotionalState::resting(TimestampMillis::new(5000))
        );
        assert_eq!(state.relationship_state.closeness, 0.42);
        assert_eq!(state.relationship_state.interaction_count, 12);
        validate_runtime_state(&state).expect("valid state");
        let again: CompanionRuntimeState =
            serde_json::from_str(&serde_json::to_string(&state).expect("json"))
                .expect("round trip");
        assert_eq!(again, state);
        assert!(serde_json::from_str::<EmotionalState>(r#"{"updated_at":1,"mood":1}"#).is_err());
    }

    #[test]
    fn the_companions_own_message_moves_its_feelings_and_the_users_does_not() {
        let start = initial_runtime_state(&RelationshipDefaults::default());
        let own = turn(&start, MessageAuthor::Companion, &["joy", "neutral"]);
        assert_eq!(
            own.emotional_state.levels,
            FeelingLevels {
                joy: 30.0,
                warmth: 10.0,
                affection: 10.0,
                ..FeelingLevels::default()
            }
        );
        assert_eq!(own.active_signals, ["joy"]);
        assert_eq!(own.relationship_state.interaction_count, 1);
        assert_eq!(own.updated_at, TimestampMillis::new(1_000));

        let heard = turn(&own, MessageAuthor::User, &["anger"]);
        assert_eq!(heard.emotional_state, own.emotional_state);
        assert_eq!(heard.active_signals, ["anger"]);
        assert_eq!(heard.relationship_state.interaction_count, 2);
        validate_runtime_state(&heard).expect("valid state");
    }

    #[test]
    fn a_message_under_a_chat_clock_set_back_leaves_a_valid_state() {
        let start = initial_runtime_state(&RelationshipDefaults::default());
        let own = turn(&start, MessageAuthor::Companion, &["joy"]);
        for author in [MessageAuthor::User, MessageAuthor::Companion] {
            let earlier = apply_turn(
                &own,
                &RegulationStyle::default(),
                &RelationshipDefaults::default(),
                &input(author, &["love"], -2_520_000_000_000),
            )
            .current;
            assert_eq!(earlier.updated_at, TimestampMillis::new(-2_520_000_000_000));
            validate_runtime_state(&earlier).expect("valid state");
        }
    }

    #[test]
    fn a_message_that_lowers_a_bucket_marks_it_as_fading() {
        let mut state = initial_runtime_state(&RelationshipDefaults::default());
        state.emotional_state.levels = FeelingLevels {
            sadness: 40.0,
            fear: 8.0,
            ..FeelingLevels::default()
        };
        let after = turn(&state, MessageAuthor::Companion, &["joy"]);
        assert_eq!(after.emotional_state.fading, [FeelingBucket::Sadness]);
        let quiet = turn(&after, MessageAuthor::Companion, &[]);
        assert!(quiet.emotional_state.fading.is_empty());
    }

    #[test]
    fn the_relationship_follows_the_two_driving_buckets_of_either_side() {
        let start = initial_runtime_state(&RelationshipDefaults::default());
        // One joyful message leaves joy at 30, which drives; warmth at 10 does not yet.
        let own = turn(&start, MessageAuthor::Companion, &["joy"]);
        close(own.relationship_state.closeness, 0.1 + 0.003 * 0.9);
        close(own.relationship_state.trust, 0.1 + 0.0015 * 0.9);
        close(own.relationship_state.stability, 0.5015);
        close(own.relationship_state.tension, 0.0);

        // A faint feeling moves nothing.
        let faint = turn(&start, MessageAuthor::Companion, &["amusement"]);
        assert_eq!(faint.relationship_state.closeness, 0.1);

        // The user's message counts with the two buckets it raises most, at 0.7.
        let thanked = turn(&start, MessageAuthor::User, &["gratitude"]);
        close(
            thanked.relationship_state.closeness,
            0.1 + 0.003 * 0.7 * 0.9,
        );
        close(
            thanked.relationship_state.affection,
            0.05 + 0.0021 * 0.7 * 0.95,
        );

        // Harm weighs more than gain and raises the tension.
        let angry = turn(&start, MessageAuthor::User, &["anger"]);
        let lost = 0.003 * 0.7 * 1.6 * 1.1;
        close(angry.relationship_state.trust, 0.1 - lost);
        close(angry.relationship_state.tension, 0.06 * 0.7);
    }

    #[test]
    fn a_stored_turn_of_an_older_version_replays_its_relationship_and_leaves_the_feelings_at_rest()
    {
        let defaults = RelationshipDefaults::default();
        let mut previous = initial_runtime_state(&defaults);
        previous.relationship_state.tension = 0.4;
        previous.updated_at = TimestampMillis::new(60_000);
        let seed = CompanionTurnEffectSeed {
            relationship_delta: RelationshipDelta {
                closeness: 0.05,
                tension: 0.1,
                ..RelationshipDelta::default()
            },
            ..CompanionTurnEffectSeed::default()
        };
        let now = TimestampMillis::new(60_000 + 90 * 60_000);
        let replayed = replay_stored_turn(&previous, &defaults, &seed, now);
        // Ninety minutes are one time constant of the old tension decay.
        let tension = 0.4 * (-1.0f64).exp();
        close(replayed.relationship_state.tension, tension + 0.1);
        close(
            replayed.relationship_state.stability,
            0.5 + (0.55 - tension) * 0.02 + 0.05,
        );
        close(replayed.relationship_state.closeness, 0.15);
        assert_eq!(replayed.relationship_state.interaction_count, 1);
        assert_eq!(replayed.emotional_state, EmotionalState::resting(now));
        validate_runtime_state(&replayed).expect("valid state");
    }

    #[test]
    fn bipolar_axes_copy_legacy_damage_recovery_and_saturation() {
        close(
            apply_bipolar_delta(RelationshipAxis::Trust, 0.5, 0.2, 0.0),
            0.6,
        );
        close(
            apply_bipolar_delta(RelationshipAxis::Trust, 0.5, -0.2, 0.0),
            0.5 - 0.2 * 1.6 * 1.5,
        );
        let below = apply_bipolar_delta(RelationshipAxis::Closeness, -0.2, 0.0, 0.1);
        close(below, -0.2 + 0.02 * 0.3);
        assert_eq!(
            apply_bipolar_delta(RelationshipAxis::Affection, 1.0, 0.5, 0.0),
            1.0
        );
    }

    #[test]
    fn an_axis_below_its_start_recovers_only_on_a_message_that_does_not_lower_it() {
        close(
            move_axis(RelationshipAxis::Closeness, -0.2, 0.0, 0.1),
            -0.2 + 0.005 * 0.3,
        );
        close(
            move_axis(RelationshipAxis::Trust, -0.2, 0.0, 0.1),
            -0.2 + 0.003 * 0.3,
        );
        close(
            move_axis(RelationshipAxis::Affection, -0.2, 0.0, 0.1),
            -0.2 + 0.0045 * 0.3,
        );
        close(
            move_axis(RelationshipAxis::Closeness, -0.2, -0.003, 0.1),
            -0.2 - 0.003 * 1.3 * 0.8,
        );
        close(move_axis(RelationshipAxis::Closeness, 0.5, 0.0, 0.1), 0.5);
        close(move_axis(RelationshipAxis::Trust, 0.5, 0.2, 0.0), 0.6);
        assert_eq!(move_axis(RelationshipAxis::Affection, 1.0, 0.5, 0.0), 1.0);
    }

    #[test]
    fn lasting_anger_wears_the_relationship_down_without_a_floor() {
        let defaults = RelationshipDefaults::default();
        let mut state = initial_runtime_state(&defaults);
        for _ in 0..400 {
            state = turn(&state, MessageAuthor::Companion, &["anger"]);
        }
        let relationship = &state.relationship_state;
        assert!(
            relationship.closeness < -0.6
                && relationship.trust < -0.6
                && relationship.affection < -0.6
        );
    }

    #[test]
    fn runtime_validation_rejects_values_out_of_range() {
        let valid = initial_runtime_state(&RelationshipDefaults::default());
        let mut state = valid.clone();
        state.emotional_state.levels.joy = 100.5;
        assert!(validate_runtime_state(&state).is_err());
        let mut state = valid.clone();
        state.relationship_state.trust = -1.1;
        assert!(validate_runtime_state(&state).is_err());
        let mut state = valid.clone();
        state.relationship_state.tension = -0.1;
        assert!(validate_runtime_state(&state).is_err());
        let mut state = valid.clone();
        state.active_signals = vec![" ".into()];
        assert!(validate_runtime_state(&state).is_err());
        let mut state = valid;
        state.emotional_state.updated_at = TimestampMillis::new(9);
        assert!(validate_runtime_state(&state).is_err());
    }
}
