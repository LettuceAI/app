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

/// Decay of turns stored before emotions settled per message; only [`replay_stored_turn`] still uses it.
const DECAY_MINUTES: f64 = 45.0;
/// Messages that do not feed an emotion until half of its distance to the resting value is gone, at the default recovery speed.
const SETTLE_HALF_MESSAGES: f64 = 6.0;
/// A settling value this close to its resting value lands on it.
const SETTLED: f64 = 0.05;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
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
            warmth: 0.0,
            trust: 0.0,
            calm: 0.0,
            vulnerability: 0.0,
            longing: 0.0,
            hurt: 0.0,
            tension: 0.0,
            irritation: 0.0,
            affection_intensity: 0.0,
            reassurance_need: 0.0,
        }
    }
}

impl EmotionVector {
    #[must_use]
    pub fn is_unit(&self) -> bool {
        [
            self.warmth,
            self.trust,
            self.calm,
            self.vulnerability,
            self.longing,
            self.hurt,
            self.tension,
            self.irritation,
            self.affection_intensity,
            self.reassurance_need,
        ]
        .into_iter()
        .all(|value| value.is_finite() && (0.0..=1.0).contains(&value))
    }

    #[must_use]
    pub fn clamp(mut self) -> Self {
        self.warmth = clamp01(self.warmth);
        self.trust = clamp01(self.trust);
        self.calm = clamp01(self.calm);
        self.vulnerability = clamp01(self.vulnerability);
        self.longing = clamp01(self.longing);
        self.hurt = clamp01(self.hurt);
        self.tension = clamp01(self.tension);
        self.irritation = clamp01(self.irritation);
        self.affection_intensity = clamp01(self.affection_intensity);
        self.reassurance_need = clamp01(self.reassurance_need);
        self
    }

    #[must_use]
    pub fn scaled(&self, scale: f64) -> Self {
        Self {
            warmth: self.warmth * scale,
            trust: self.trust * scale,
            calm: self.calm * scale,
            vulnerability: self.vulnerability * scale,
            longing: self.longing * scale,
            hurt: self.hurt * scale,
            tension: self.tension * scale,
            irritation: self.irritation * scale,
            affection_intensity: self.affection_intensity * scale,
            reassurance_need: self.reassurance_need * scale,
        }
        .clamp_signed()
    }

    #[must_use]
    pub fn add(&self, other: &Self) -> Self {
        Self {
            warmth: self.warmth + other.warmth,
            trust: self.trust + other.trust,
            calm: self.calm + other.calm,
            vulnerability: self.vulnerability + other.vulnerability,
            longing: self.longing + other.longing,
            hurt: self.hurt + other.hurt,
            tension: self.tension + other.tension,
            irritation: self.irritation + other.irritation,
            affection_intensity: self.affection_intensity + other.affection_intensity,
            reassurance_need: self.reassurance_need + other.reassurance_need,
        }
        .clamp()
    }

    #[must_use]
    pub fn lerp(&self, target: &Self, weight: f64) -> Self {
        let w = clamp01(weight);
        Self {
            warmth: self.warmth * (1.0 - w) + target.warmth * w,
            trust: self.trust * (1.0 - w) + target.trust * w,
            calm: self.calm * (1.0 - w) + target.calm * w,
            vulnerability: self.vulnerability * (1.0 - w) + target.vulnerability * w,
            longing: self.longing * (1.0 - w) + target.longing * w,
            hurt: self.hurt * (1.0 - w) + target.hurt * w,
            tension: self.tension * (1.0 - w) + target.tension * w,
            irritation: self.irritation * (1.0 - w) + target.irritation * w,
            affection_intensity: self.affection_intensity * (1.0 - w)
                + target.affection_intensity * w,
            reassurance_need: self.reassurance_need * (1.0 - w) + target.reassurance_need * w,
        }
        .clamp_signed()
    }

    #[must_use]
    pub fn subtract_positive(&self, other: &Self) -> Self {
        Self {
            warmth: (self.warmth - other.warmth).max(0.0),
            trust: (self.trust - other.trust).max(0.0),
            calm: (self.calm - other.calm).max(0.0),
            vulnerability: (self.vulnerability - other.vulnerability).max(0.0),
            longing: (self.longing - other.longing).max(0.0),
            hurt: (self.hurt - other.hurt).max(0.0),
            tension: (self.tension - other.tension).max(0.0),
            irritation: (self.irritation - other.irritation).max(0.0),
            affection_intensity: (self.affection_intensity - other.affection_intensity).max(0.0),
            reassurance_need: (self.reassurance_need - other.reassurance_need).max(0.0),
        }
        .clamp()
    }

    #[must_use]
    pub fn clamp_signed(mut self) -> Self {
        self.warmth = clamp_signed(self.warmth);
        self.trust = clamp_signed(self.trust);
        self.calm = clamp_signed(self.calm);
        self.vulnerability = clamp_signed(self.vulnerability);
        self.longing = clamp_signed(self.longing);
        self.hurt = clamp_signed(self.hurt);
        self.tension = clamp_signed(self.tension);
        self.irritation = clamp_signed(self.irritation);
        self.affection_intensity = clamp_signed(self.affection_intensity);
        self.reassurance_need = clamp_signed(self.reassurance_need);
        self
    }

    #[must_use]
    fn decay_toward(&self, baseline: &Self, elapsed_minutes: f64, recovery_speed: f64) -> Self {
        let decay_strength = (elapsed_minutes / DECAY_MINUTES) * (0.35 + recovery_speed * 0.85);
        let factor = (-decay_strength).exp();
        Self {
            warmth: baseline.warmth + (self.warmth - baseline.warmth) * factor,
            trust: baseline.trust + (self.trust - baseline.trust) * factor,
            calm: baseline.calm + (self.calm - baseline.calm) * factor,
            vulnerability: baseline.vulnerability
                + (self.vulnerability - baseline.vulnerability) * factor,
            longing: baseline.longing + (self.longing - baseline.longing) * factor,
            hurt: baseline.hurt + (self.hurt - baseline.hurt) * factor,
            tension: baseline.tension + (self.tension - baseline.tension) * factor,
            irritation: baseline.irritation + (self.irritation - baseline.irritation) * factor,
            affection_intensity: baseline.affection_intensity
                + (self.affection_intensity - baseline.affection_intensity) * factor,
            reassurance_need: baseline.reassurance_need
                + (self.reassurance_need - baseline.reassurance_need) * factor,
        }
        .clamp()
    }

    /// One message's settling: each emotion moves toward `baseline` unless `delta` drives it further away.
    fn settle_toward(&self, baseline: &Self, delta: &Self, factor: f64) -> Self {
        Self {
            warmth: settle(self.warmth, baseline.warmth, delta.warmth, factor),
            trust: settle(self.trust, baseline.trust, delta.trust, factor),
            calm: settle(self.calm, baseline.calm, delta.calm, factor),
            vulnerability: settle(self.vulnerability, baseline.vulnerability, delta.vulnerability, factor),
            longing: settle(self.longing, baseline.longing, delta.longing, factor),
            hurt: settle(self.hurt, baseline.hurt, delta.hurt, factor),
            tension: settle(self.tension, baseline.tension, delta.tension, factor),
            irritation: settle(self.irritation, baseline.irritation, delta.irritation, factor),
            affection_intensity: settle(
                self.affection_intensity,
                baseline.affection_intensity,
                delta.affection_intensity,
                factor,
            ),
            reassurance_need: settle(
                self.reassurance_need,
                baseline.reassurance_need,
                delta.reassurance_need,
                factor,
            ),
        }
        .clamp()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct RegulationStyle {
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

impl RegulationStyle {
    #[must_use]
    pub fn is_unit(&self) -> bool {
        [
            self.suppression,
            self.volatility,
            self.recovery_speed,
            self.conflict_avoidance,
            self.reassurance_seeking,
            self.protest_behavior,
            self.emotional_transparency,
            self.attachment_activation,
            self.pride,
        ]
        .into_iter()
        .all(|value| value.is_finite() && (0.0..=1.0).contains(&value))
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmotionalState {
    pub felt: EmotionVector,
    pub expressed: EmotionVector,
    pub blocked: EmotionVector,
    pub momentum: EmotionVector,
    pub active_drivers: Vec<String>,
    pub confidence: f64,
    pub updated_at: TimestampMillis,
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

#[derive(Debug, Clone, PartialEq)]
pub struct CompanionTurnInput {
    pub signals: Vec<String>,
    pub emotion_delta: EmotionVector,
    pub relationship_delta: RelationshipDelta,
    pub confidence: f64,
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
        (
            self.command,
            self.owner,
            self.replacement,
            self.effect_seed,
        )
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
        (
            self.owner,
            self.replacement,
            self.effect_seed,
        )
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

#[must_use]
pub fn regulate_expressed(felt: &EmotionVector, regulation: &RegulationStyle) -> EmotionVector {
    EmotionVector {
        warmth: felt.warmth * (0.6 + regulation.attachment_activation * 0.35),
        trust: felt.trust * 0.85,
        calm: felt.calm * (0.55 + regulation.recovery_speed * 0.4),
        vulnerability: felt.vulnerability
            * (1.0 - regulation.suppression)
            * regulation.emotional_transparency,
        longing: felt.longing
            * (0.35 + regulation.attachment_activation * 0.65)
            * (1.0 - regulation.suppression * 0.25),
        hurt: felt.hurt * (1.0 - regulation.suppression) * regulation.emotional_transparency,
        tension: felt.tension * (1.0 - regulation.recovery_speed * 0.15),
        irritation: felt.irritation * (1.0 - regulation.conflict_avoidance * 0.35),
        affection_intensity: felt.affection_intensity
            * (0.65 + regulation.emotional_transparency * 0.3),
        reassurance_need: felt.reassurance_need
            * regulation.reassurance_seeking
            * (1.0 - regulation.pride * 0.4),
    }
    .clamp()
}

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
pub fn initial_runtime_state(
    baseline: &EmotionVector,
    regulation: &RegulationStyle,
    relationship: &RelationshipDefaults,
) -> CompanionRuntimeState {
    CompanionRuntimeState {
        emotional_state: EmotionalState {
            felt: baseline.clone(),
            expressed: regulate_expressed(baseline, regulation),
            blocked: EmotionVector::default(),
            momentum: EmotionVector::default(),
            active_drivers: Vec::new(),
            confidence: 0.5,
            updated_at: TimestampMillis::UNIX_EPOCH,
        },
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

fn settle_factor(recovery_speed: f64) -> f64 {
    let speed = |recovery: f64| 0.35 + recovery * 0.85;
    let default = RegulationStyle::default().recovery_speed;
    (-std::f64::consts::LN_2 / SETTLE_HALF_MESSAGES * speed(recovery_speed) / speed(default)).exp()
}

fn settle(value: f64, resting: f64, delta: f64, factor: f64) -> f64 {
    let distance = value - resting;
    if distance * delta > 0.0 {
        return value;
    }
    let left = distance * factor;
    if left.abs() <= SETTLED { resting } else { resting + left }
}

/// What a message leaves of the feelings it does not feed. Real time plays no part: a break in the chat changes nothing.
fn settle_for_message(
    state: &CompanionRuntimeState,
    baseline: &EmotionVector,
    regulation: &RegulationStyle,
    relationship_defaults: &RelationshipDefaults,
    input: &CompanionTurnInput,
) -> CompanionRuntimeState {
    let mut state = state.clone();
    let factor = settle_factor(regulation.recovery_speed);
    state.emotional_state.felt =
        state.emotional_state.felt.settle_toward(baseline, &input.emotion_delta, factor);
    let relationship = &mut state.relationship_state;
    // A relationship calmer than it started out does not grow tense again by itself.
    if relationship.tension > relationship_defaults.tension {
        relationship.tension = clamp01(settle(
            relationship.tension,
            relationship_defaults.tension,
            input.relationship_delta.tension,
            factor,
        ));
    }
    relationship.stability =
        clamp01(relationship.stability + (0.55 - relationship.tension) * 0.02);
    state
}

/// The time-based decay of turns stored by older versions.
#[must_use]
fn decay_by_time(
    state: &CompanionRuntimeState,
    baseline: &EmotionVector,
    regulation: &RegulationStyle,
    now: TimestampMillis,
) -> CompanionRuntimeState {
    let mut state = state.clone();
    let elapsed_minutes = elapsed_minutes(state.updated_at, now);
    state.emotional_state.felt = state.emotional_state.felt.decay_toward(
        baseline,
        elapsed_minutes,
        regulation.recovery_speed,
    );
    state.emotional_state.expressed = state.emotional_state.expressed.decay_toward(
        baseline,
        elapsed_minutes,
        regulation.recovery_speed,
    );
    state.emotional_state.blocked = state.emotional_state.blocked.decay_toward(
        &EmotionVector::default(),
        elapsed_minutes,
        regulation.recovery_speed,
    );
    state.relationship_state.tension = clamp01(
        state.relationship_state.tension * (-elapsed_minutes / (DECAY_MINUTES * 2.0)).exp(),
    );
    state.relationship_state.stability = clamp01(
        state.relationship_state.stability
            + ((0.55 - state.relationship_state.tension) * 0.02)
            + (elapsed_minutes / 180.0).min(0.05),
    );
    state
}

#[must_use]
pub fn apply_turn(
    state: &CompanionRuntimeState,
    baseline: &EmotionVector,
    regulation: &RegulationStyle,
    relationship_defaults: &RelationshipDefaults,
    input: &CompanionTurnInput,
) -> CompanionTurnTransition {
    let settled = settle_for_message(state, baseline, regulation, relationship_defaults, input);
    apply_input(state, settled, regulation, relationship_defaults, input)
}

/// Applies something recognised afterwards to the state its message left; it is no message of its own, so nothing settles.
pub fn apply_late_event(
    state: &CompanionRuntimeState,
    regulation: &RegulationStyle,
    relationship_defaults: &RelationshipDefaults,
    input: &CompanionTurnInput,
) -> CompanionTurnTransition {
    apply_input(state, state.clone(), regulation, relationship_defaults, input)
}

fn apply_input(
    previous: &CompanionRuntimeState,
    mut state: CompanionRuntimeState,
    regulation: &RegulationStyle,
    relationship_defaults: &RelationshipDefaults,
    input: &CompanionTurnInput,
) -> CompanionTurnTransition {
    let previous = previous.clone();
    let effect_baseline = turn_effect_baseline(&state, regulation, relationship_defaults);

    let volatility = 0.75 + regulation.volatility * 0.9;
    let delta = input.emotion_delta.scaled(volatility);
    let felt = state.emotional_state.felt.add(&delta).clamp();
    let expressed = regulate_expressed(&felt, regulation);
    let blocked = felt.subtract_positive(&expressed);

    state.emotional_state.momentum = state.emotional_state.momentum.lerp(&delta, 0.45);
    state.emotional_state.felt = felt;
    state.emotional_state.expressed = expressed;
    state.emotional_state.blocked = blocked;
    state.emotional_state.active_drivers = input.signals.clone();
    state.emotional_state.confidence = input.confidence;
    state.emotional_state.updated_at = input.now;

    state.relationship_state.closeness = apply_bipolar_delta(
        RelationshipAxis::Closeness,
        state.relationship_state.closeness,
        input.relationship_delta.closeness,
        relationship_defaults.closeness,
    );
    state.relationship_state.trust = apply_bipolar_delta(
        RelationshipAxis::Trust,
        state.relationship_state.trust,
        input.relationship_delta.trust,
        relationship_defaults.trust,
    );
    state.relationship_state.affection = apply_bipolar_delta(
        RelationshipAxis::Affection,
        state.relationship_state.affection,
        input.relationship_delta.affection,
        relationship_defaults.affection,
    );
    state.relationship_state.tension =
        clamp01(state.relationship_state.tension + input.relationship_delta.tension);
    state.relationship_state.stability =
        clamp01(state.relationship_state.stability + input.relationship_delta.stability);
    state.relationship_state.interaction_count += 1;
    state.relationship_state.last_interaction_at = input.now;
    state.active_signals = input.signals.clone();
    state.updated_at = input.now;

    CompanionTurnTransition {
        previous,
        effect_baseline,
        current: state,
    }
}

/// The effect baseline `apply_turn` derives after passive decay and before it
/// folds in the classifier input: expressed and blocked are re-regulated from
/// the decayed felt, and the three dynamic relationship axes are pulled toward
/// their defaults with a zero delta. Factored out of `apply_turn` so the
/// one-time backfill can replay a stored effect against the identical baseline
/// the live write used (the stored delta is `current - effect_baseline`).
fn turn_effect_baseline(
    decayed: &CompanionRuntimeState,
    regulation: &RegulationStyle,
    relationship_defaults: &RelationshipDefaults,
) -> CompanionRuntimeState {
    let mut baseline = decayed.clone();
    baseline.emotional_state.expressed =
        regulate_expressed(&baseline.emotional_state.felt, regulation);
    baseline.emotional_state.blocked = baseline
        .emotional_state
        .felt
        .subtract_positive(&baseline.emotional_state.expressed);
    baseline.relationship_state.closeness = apply_bipolar_delta(
        RelationshipAxis::Closeness,
        baseline.relationship_state.closeness,
        0.0,
        relationship_defaults.closeness,
    );
    baseline.relationship_state.trust = apply_bipolar_delta(
        RelationshipAxis::Trust,
        baseline.relationship_state.trust,
        0.0,
        relationship_defaults.trust,
    );
    baseline.relationship_state.affection = apply_bipolar_delta(
        RelationshipAxis::Affection,
        baseline.relationship_state.affection,
        0.0,
        relationship_defaults.affection,
    );
    baseline
}

/// Deterministically rebuilds the post-turn runtime state of a turn an older
/// version stored, when feelings still decayed by time, from the state before
/// the turn and that turn's stored effect seed, without the classifier. Used by
/// the one-time backfill that forward-chains historical effects into
/// `companion_message_effects`.
///
/// Exact for everything the seed records: `felt`, `expressed`, `blocked` and the
/// five relationship axes re-add onto the identical baseline `apply_turn` used,
/// so `base + (current - base) = current` even across the non-linear relationship
/// dynamics; active signals and drivers follow the recorded signal changes (set
/// order may differ). `momentum` is not in the seed and resets to neutral;
/// `confidence` is carried from the previous state. Never call this on the live
/// write path — a real turn carries its own classifier input.
#[must_use]
pub fn replay_stored_turn(
    previous: &CompanionRuntimeState,
    baseline: &EmotionVector,
    regulation: &RegulationStyle,
    relationship_defaults: &RelationshipDefaults,
    seed: &CompanionTurnEffectSeed,
    now: TimestampMillis,
) -> CompanionRuntimeState {
    let decayed = decay_by_time(previous, baseline, regulation, now);
    let base = turn_effect_baseline(&decayed, regulation, relationship_defaults);
    let mut signals = previous.active_signals.clone();
    signals.retain(|signal| !seed.signal_changes.removed.contains(signal));
    for added in &seed.signal_changes.added {
        if !signals.contains(added) {
            signals.push(added.clone());
        }
    }
    let relationship = &base.relationship_state;
    CompanionRuntimeState {
        emotional_state: EmotionalState {
            felt: base.emotional_state.felt.add(&seed.emotion_delta.felt),
            expressed: base.emotional_state.expressed.add(&seed.emotion_delta.expressed),
            blocked: base.emotional_state.blocked.add(&seed.emotion_delta.blocked),
            momentum: EmotionVector::default(),
            active_drivers: signals.clone(),
            confidence: previous.emotional_state.confidence,
            updated_at: now,
        },
        relationship_state: RelationshipState {
            closeness: clamp_signed(relationship.closeness + seed.relationship_delta.closeness),
            trust: clamp_signed(relationship.trust + seed.relationship_delta.trust),
            affection: clamp_signed(relationship.affection + seed.relationship_delta.affection),
            tension: clamp01(relationship.tension + seed.relationship_delta.tension),
            stability: clamp01(relationship.stability + seed.relationship_delta.stability),
            interaction_count: previous.relationship_state.interaction_count.saturating_add(1),
            last_interaction_at: now,
        },
        active_signals: signals,
        updated_at: now,
    }
}

pub fn validate_runtime_state(
    state: &CompanionRuntimeState,
) -> Result<(), CompanionStateRepositoryError> {
    let emotional = &state.emotional_state;
    let relationship = &state.relationship_state;
    if !emotional.felt.is_unit()
        || !emotional.expressed.is_unit()
        || !emotional.blocked.is_unit()
        || !is_signed_vector(&emotional.momentum)
        || !unit(emotional.confidence)
        || !signed(relationship.closeness)
        || !signed(relationship.trust)
        || !signed(relationship.affection)
        || !unit(relationship.tension)
        || !unit(relationship.stability)
        || emotional.updated_at > state.updated_at
        || emotional
            .active_drivers
            .iter()
            .any(|value| value.trim().is_empty())
        || state
            .active_signals
            .iter()
            .any(|value| value.trim().is_empty())
    {
        return Err(CompanionStateRepositoryError::Invalid { reason: "the runtime state has an out-of-range value, a timestamp order violation or a blank driver or signal".to_owned() });
    }
    Ok(())
}

fn is_signed_vector(value: &EmotionVector) -> bool {
    [
        value.warmth,
        value.trust,
        value.calm,
        value.vulnerability,
        value.longing,
        value.hurt,
        value.tension,
        value.irritation,
        value.affection_intensity,
        value.reassurance_need,
    ]
    .into_iter()
    .all(signed)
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

    fn baseline() -> EmotionVector {
        EmotionVector {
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

    #[test]
    fn default_initial_state_copies_legacy_values_and_expression_formula() {
        let baseline = baseline();
        let state = initial_runtime_state(
            &baseline,
            &RegulationStyle::default(),
            &RelationshipDefaults::default(),
        );
        assert_eq!(state.emotional_state.felt, baseline);
        assert!((state.emotional_state.expressed.warmth - 0.340875).abs() < 1e-12);
        assert!((state.emotional_state.expressed.vulnerability - 0.0715).abs() < 1e-12);
        assert!((state.emotional_state.expressed.reassurance_need - 0.0528).abs() < 1e-12);
        assert_eq!(state.emotional_state.blocked, EmotionVector::default());
        assert_eq!(state.relationship_state.closeness, 0.1);
        assert_eq!(state.relationship_state.trust, 0.1);
        assert_eq!(state.relationship_state.affection, 0.05);
        assert_eq!(state.relationship_state.stability, 0.5);
    }

    #[test]
    fn vector_operations_copy_legacy_signed_and_unit_clamps() {
        let delta = EmotionVector {
            warmth: 0.8,
            hurt: -0.8,
            ..EmotionVector::default()
        };
        let scaled = delta.scaled(2.0);
        assert_eq!(scaled.warmth, 1.0);
        assert_eq!(scaled.hurt, -1.0);

        let added = baseline().add(&scaled);
        assert_eq!(added.warmth, 1.0);
        assert_eq!(added.hurt, 0.0);

        let lerped = EmotionVector::default().lerp(&scaled, 2.0);
        assert_eq!(lerped, scaled);
    }

    #[test]
    fn regulation_copies_legacy_suppression_and_transparency_math() {
        let felt = EmotionVector {
            vulnerability: 0.8,
            hurt: 0.6,
            reassurance_need: 0.5,
            ..EmotionVector::default()
        };
        let regulation = RegulationStyle {
            suppression: 1.0,
            emotional_transparency: 1.0,
            reassurance_seeking: 1.0,
            pride: 1.0,
            ..RegulationStyle::default()
        };
        let expressed = regulate_expressed(&felt, &regulation);
        assert_eq!(expressed.vulnerability, 0.0);
        assert_eq!(expressed.hurt, 0.0);
        assert!((expressed.reassurance_need - 0.3).abs() < 1e-12);
    }

    #[test]
    fn bipolar_axes_copy_legacy_damage_recovery_and_saturation() {
        let trust_down = apply_bipolar_delta(RelationshipAxis::Trust, 0.3, -0.045, 0.3);
        let trust_up = apply_bipolar_delta(RelationshipAxis::Trust, 0.3, 0.045, 0.3);
        assert!(0.3 - trust_down > trust_up - 0.3);
        let recovered = apply_bipolar_delta(RelationshipAxis::Trust, -0.1, 0.0, 0.3);
        assert!((recovered - (-0.0952)).abs() < 1e-12);
        let low_gain = apply_bipolar_delta(RelationshipAxis::Affection, 0.0, 0.1, 0.15);
        let high_gain = apply_bipolar_delta(RelationshipAxis::Affection, 0.9, 0.1, 0.15) - 0.9;
        assert!(high_gain < low_gain);
    }

    #[test]
    fn replay_stored_turn_reconstructs_the_apply_turn_result() {
        fn close(a: f64, b: f64) -> bool {
            (a - b).abs() < 1e-9
        }
        fn vectors_close(a: &EmotionVector, b: &EmotionVector) -> bool {
            close(a.warmth, b.warmth)
                && close(a.trust, b.trust)
                && close(a.calm, b.calm)
                && close(a.vulnerability, b.vulnerability)
                && close(a.longing, b.longing)
                && close(a.hurt, b.hurt)
                && close(a.tension, b.tension)
                && close(a.irritation, b.irritation)
                && close(a.affection_intensity, b.affection_intensity)
                && close(a.reassurance_need, b.reassurance_need)
        }

        let regulation = RegulationStyle::default();
        let defaults = RelationshipDefaults::default();
        let baseline = baseline();
        // A state with real history so decay, re-regulation and the relationship
        // baseline pull all do work during both the forward turn and the replay.
        let mut previous = initial_runtime_state(&baseline, &regulation, &defaults);
        previous.emotional_state.felt.warmth = 0.7;
        previous.emotional_state.felt.hurt = 0.3;
        previous.emotional_state.confidence = 0.42;
        previous.emotional_state.updated_at = TimestampMillis::new(1_000_000);
        previous.relationship_state.closeness = 0.4;
        previous.relationship_state.trust = 0.3;
        previous.relationship_state.tension = 0.25;
        previous.relationship_state.interaction_count = 2;
        previous.active_signals = vec!["warm".to_owned()];
        previous.updated_at = TimestampMillis::new(1_000_000);

        let now = TimestampMillis::new(1_000_000 + 60 * 60_000);
        let input = CompanionTurnInput {
            signals: vec!["warm".to_owned(), "curious".to_owned()],
            emotion_delta: EmotionVector {
                warmth: 0.5,
                hurt: -0.2,
                longing: 0.3,
                ..EmotionVector::default()
            },
            relationship_delta: RelationshipDelta {
                closeness: 0.2,
                trust: 0.1,
                affection: 0.15,
                tension: -0.05,
                stability: 0.05,
            },
            // deliberately different from previous.confidence (0.42) so the test
            // proves the replay carries the previous value rather than
            // reconstructing this turn's confidence, which the seed never records.
            confidence: 0.9,
            now,
        };

        let decayed = decay_by_time(&previous, &baseline, &regulation, now);
        let transition = apply_input(&previous, decayed, &regulation, &defaults, &input);
        let seed = CompanionTurnEffectSeed::from_transition(&transition);
        let replayed = replay_stored_turn(&previous, &baseline, &regulation, &defaults, &seed, now);
        let want = &transition.current;

        assert!(vectors_close(&replayed.emotional_state.felt, &want.emotional_state.felt));
        assert!(vectors_close(
            &replayed.emotional_state.expressed,
            &want.emotional_state.expressed
        ));
        assert!(vectors_close(
            &replayed.emotional_state.blocked,
            &want.emotional_state.blocked
        ));
        // momentum is not recorded in the seed and resets to neutral.
        assert_eq!(replayed.emotional_state.momentum, EmotionVector::default());
        assert_eq!(
            replayed.emotional_state.active_drivers,
            want.emotional_state.active_drivers
        );
        assert_eq!(replayed.active_signals, want.active_signals);
        assert!(close(
            replayed.relationship_state.closeness,
            want.relationship_state.closeness
        ));
        assert!(close(
            replayed.relationship_state.trust,
            want.relationship_state.trust
        ));
        assert!(close(
            replayed.relationship_state.affection,
            want.relationship_state.affection
        ));
        assert!(close(
            replayed.relationship_state.tension,
            want.relationship_state.tension
        ));
        assert!(close(
            replayed.relationship_state.stability,
            want.relationship_state.stability
        ));
        assert_eq!(
            replayed.relationship_state.interaction_count,
            want.relationship_state.interaction_count
        );
        assert_eq!(
            replayed.relationship_state.last_interaction_at,
            want.relationship_state.last_interaction_at
        );
        assert_eq!(replayed.updated_at, want.updated_at);
        // confidence is NOT reconstructed from the seed: the replay carries the
        // previous state's value, which here differs from the turn's confidence.
        assert_eq!(
            replayed.emotional_state.confidence,
            previous.emotional_state.confidence
        );
        assert_ne!(
            replayed.emotional_state.confidence,
            want.emotional_state.confidence
        );
    }

    #[test]
    fn stored_turns_decay_by_the_legacy_exponential_and_stability_math() {
        let baseline = baseline();
        let mut state = initial_runtime_state(
            &baseline,
            &RegulationStyle::default(),
            &RelationshipDefaults::default(),
        );
        state.updated_at = TimestampMillis::new(60_000);
        state.emotional_state.felt.warmth = 1.0;
        state.relationship_state.tension = 0.8;
        let decayed = decay_by_time(
            &state,
            &baseline,
            &RegulationStyle::default(),
            TimestampMillis::new(2_760_000),
        );
        let factor = (-(45.0_f64 / 45.0) * (0.35 + 0.55 * 0.85)).exp();
        assert!((decayed.emotional_state.felt.warmth - (0.45 + 0.55 * factor)).abs() < 1e-12);
        assert!((decayed.relationship_state.tension - 0.8 * (-0.5_f64).exp()).abs() < 1e-12);
    }

    fn message(state: &CompanionRuntimeState, recovery: f64, irritation: f64, hours: i64) -> CompanionRuntimeState {
        let regulation = RegulationStyle { recovery_speed: recovery, ..RegulationStyle::default() };
        apply_turn(
            state,
            &baseline(),
            &regulation,
            &RelationshipDefaults::default(),
            &CompanionTurnInput {
                signals: Vec::new(),
                emotion_delta: EmotionVector { irritation, ..EmotionVector::default() },
                relationship_delta: RelationshipDelta { tension: irritation, ..RelationshipDelta::default() },
                confidence: 0.5,
                now: TimestampMillis::new(state.updated_at.get() + 1 + hours * 3_600_000),
            },
        )
        .current
    }

    fn angry(irritation: f64) -> CompanionRuntimeState {
        let mut state = initial_runtime_state(
            &baseline(),
            &RegulationStyle::default(),
            &RelationshipDefaults::default(),
        );
        state.emotional_state.felt.irritation = baseline().irritation + irritation;
        state.relationship_state.tension = 0.9;
        state
    }

    fn messages_until_settled(irritation: f64, recovery: f64) -> usize {
        let mut state = angry(irritation);
        (1..100)
            .find(|_| {
                state = message(&state, recovery, 0.0, 0);
                state.emotional_state.felt.irritation == baseline().irritation
            })
            .expect("a feeling reaches its resting value")
    }

    #[test]
    fn a_feeling_no_message_feeds_settles_and_reaches_its_resting_value() {
        let distance = |state: &CompanionRuntimeState| state.emotional_state.felt.irritation - baseline().irritation;
        let mut state = angry(0.8);
        for _ in 0..6 {
            state = message(&state, 0.55, 0.0, 0);
        }
        assert!((distance(&state) - 0.4).abs() < 1e-9);
        assert_eq!(messages_until_settled(0.1, 0.55), 6);
        assert_eq!(messages_until_settled(0.5, 0.55), 20);
        assert!(messages_until_settled(0.5, 1.0) < 20);
        assert!(messages_until_settled(0.5, 0.0) > 40);
        for _ in 0..40 {
            state = message(&state, 0.55, 0.0, 0);
        }
        assert_eq!(state.relationship_state.tension, RelationshipDefaults::default().tension);
        assert_eq!(state.emotional_state.felt, baseline());
    }

    #[test]
    fn a_feeling_the_message_feeds_does_not_settle_and_an_opposite_one_sinks_further() {
        let state = angry(0.4);
        let volatility = 0.75 + 0.25 * 0.9;
        let felt = |state: &CompanionRuntimeState| state.emotional_state.felt.irritation;
        let fed = message(&state, 0.55, 0.1, 0);
        assert!((felt(&fed) - (felt(&state) + 0.1 * volatility)).abs() < 1e-12);
        assert!((fed.relationship_state.tension - 1.0).abs() < 1e-12);
        let neutral = message(&state, 0.55, 0.0, 0);
        let soothed = message(&state, 0.55, -0.1, 0);
        assert!(felt(&soothed) < felt(&neutral) && felt(&neutral) < felt(&state));
        assert!((felt(&neutral) - felt(&soothed) - 0.1 * volatility).abs() < 1e-12);
    }

    #[test]
    fn a_break_in_the_chat_changes_no_feeling() {
        let state = angry(0.6);
        let at_once = message(&state, 0.55, 0.0, 0);
        let next_day = message(&state, 0.55, 0.0, 24);
        assert_eq!(at_once.emotional_state.felt, next_day.emotional_state.felt);
        assert_eq!(at_once.relationship_state.tension, next_day.relationship_state.tension);
        assert_eq!(at_once.relationship_state.stability, next_day.relationship_state.stability);
    }

    #[test]
    fn a_relationship_calmer_than_it_started_does_not_grow_tense_by_itself() {
        let defaults = RelationshipDefaults { tension: 0.5, ..RelationshipDefaults::default() };
        let mut state = initial_runtime_state(&baseline(), &RegulationStyle::default(), &defaults);
        state.relationship_state.tension = 0.2;
        let input = CompanionTurnInput {
            signals: Vec::new(),
            emotion_delta: EmotionVector::default(),
            relationship_delta: RelationshipDelta::default(),
            confidence: 0.5,
            now: TimestampMillis::new(1),
        };
        let after = apply_turn(&state, &baseline(), &RegulationStyle::default(), &defaults, &input).current;
        assert_eq!(after.relationship_state.tension, 0.2);
    }

    #[test]
    fn something_recognised_afterwards_settles_nothing() {
        let state = angry(0.4);
        let input = CompanionTurnInput {
            signals: vec!["social:apology".into()],
            emotion_delta: EmotionVector { hurt: 0.1, ..EmotionVector::default() },
            relationship_delta: RelationshipDelta::default(),
            confidence: 0.5,
            now: state.updated_at,
        };
        let after = apply_late_event(
            &state,
            &RegulationStyle::default(),
            &RelationshipDefaults::default(),
            &input,
        )
        .current;
        assert_eq!(after.emotional_state.felt.irritation, state.emotional_state.felt.irritation);
        assert_eq!(after.relationship_state.tension, state.relationship_state.tension);
        assert!(after.emotional_state.felt.hurt > state.emotional_state.felt.hurt);
    }

    #[test]
    fn pure_turn_transition_copies_legacy_volatility_momentum_and_axes() {
        let baseline = baseline();
        let regulation = RegulationStyle::default();
        let relationship = RelationshipDefaults::default();
        let state = initial_runtime_state(&baseline, &regulation, &relationship);
        let transition = apply_turn(
            &state,
            &baseline,
            &regulation,
            &relationship,
            &CompanionTurnInput {
                signals: vec!["emotion:love".into()],
                emotion_delta: EmotionVector {
                    warmth: 0.1,
                    trust: 0.04,
                    affection_intensity: 0.15,
                    ..EmotionVector::default()
                },
                relationship_delta: RelationshipDelta {
                    closeness: 0.035,
                    affection: 0.055,
                    ..RelationshipDelta::default()
                },
                confidence: 0.82,
                now: TimestampMillis::new(1_000),
            },
        );
        let volatility = 0.75 + 0.25 * 0.9;
        assert!(
            (transition.current.emotional_state.felt.warmth - (0.45 + 0.1 * volatility)).abs()
                < 1e-12
        );
        assert!(
            (transition.current.emotional_state.momentum.warmth - (0.1 * volatility * 0.45)).abs()
                < 1e-12
        );
        assert_eq!(transition.current.emotional_state.confidence, 0.82);
        assert_eq!(transition.current.relationship_state.interaction_count, 1);
        assert_eq!(transition.current.active_signals, ["emotion:love"]);
        assert_eq!(
            transition.effect_baseline.updated_at,
            TimestampMillis::UNIX_EPOCH
        );
    }

    #[test]
    fn runtime_validation_distinguishes_signed_momentum_from_unit_state() {
        let mut state = initial_runtime_state(
            &baseline(),
            &RegulationStyle::default(),
            &RelationshipDefaults::default(),
        );
        state.emotional_state.momentum.hurt = -0.4;
        assert_eq!(validate_runtime_state(&state), Ok(()));
        state.emotional_state.felt.hurt = -0.1;
        assert!(matches!(
            validate_runtime_state(&state),
            Err(CompanionStateRepositoryError::Invalid { .. })
        ));
    }
}
