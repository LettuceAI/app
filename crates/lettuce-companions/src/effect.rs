use lettuce_types::{
    CharacterId, CompanionEffectId, ConversationBranchId, ConversationId, DynamicMemoryRunId,
    GenerationTurnId, MemoryId, MessageId, TimestampMillis,
};

use crate::{
    CompanionRuntimeState, CompanionStateOwner, CompanionTurnTransition, FEELING_BUCKET_COUNT,
    FEELING_LEVEL_MAX, FeelingLevels, RelationshipDelta,
};

const MAX_SUMMARY_BYTES: usize = lettuce_types::limits::MAX_TEXT_BYTES;
const MAX_SIGNAL_BYTES: usize = 256;
const MAX_SIGNAL_CHANGES: usize = 64;
const MAX_MEMORY_CHANGES: usize = 512;

/// By how much a message moved each bucket.
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(from = "CompanionEmotionDeltaRecord")]
pub struct CompanionEmotionDelta {
    pub joy: f64,
    pub warmth: f64,
    pub affection: f64,
    pub sadness: f64,
    pub anger: f64,
    pub fear: f64,
}

impl CompanionEmotionDelta {
    #[must_use]
    pub fn between(before: &FeelingLevels, after: &FeelingLevels) -> Self {
        Self {
            joy: after.joy - before.joy,
            warmth: after.warmth - before.warmth,
            affection: after.affection - before.affection,
            sadness: after.sadness - before.sadness,
            anger: after.anger - before.anger,
            fear: after.fear - before.fear,
        }
    }

    #[must_use]
    pub const fn to_array(&self) -> [f64; FEELING_BUCKET_COUNT] {
        [
            self.joy,
            self.warmth,
            self.affection,
            self.sadness,
            self.anger,
            self.fear,
        ]
    }
}

/// The stored shape of [`CompanionEmotionDelta`]: the three ten-emotion deltas of older versions are read and dropped.
#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct CompanionEmotionDeltaRecord {
    joy: f64,
    warmth: f64,
    affection: f64,
    sadness: f64,
    anger: f64,
    fear: f64,
    #[serde(rename = "felt")]
    _felt: serde::de::IgnoredAny,
    #[serde(rename = "expressed")]
    _expressed: serde::de::IgnoredAny,
    #[serde(rename = "blocked")]
    _blocked: serde::de::IgnoredAny,
}

impl From<CompanionEmotionDeltaRecord> for CompanionEmotionDelta {
    fn from(record: CompanionEmotionDeltaRecord) -> Self {
        Self {
            joy: record.joy,
            warmth: record.warmth,
            affection: record.affection,
            sadness: record.sadness,
            anger: record.anger,
            fear: record.fear,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionSignalChanges {
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

/// Whose message a log row belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectActor {
    #[default]
    User,
    Companion,
    /// Another member of a group chat.
    Member,
}

impl EffectActor {
    /// The token stored in the `actor` column of the log.
    #[must_use]
    pub const fn as_db_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Companion => "companion",
            Self::Member => "member",
        }
    }

    #[must_use]
    pub fn from_db_str(value: &str) -> Option<Self> {
        [Self::User, Self::Companion, Self::Member]
            .into_iter()
            .find(|actor| actor.as_db_str() == value)
    }
}

/// What wrote a log row.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Default,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum EffectSource {
    /// The message itself.
    #[default]
    Turn,
    /// A social event a memory run found in the message.
    Social,
    /// A correction of who heard the message; moves no state.
    Audience,
    /// A state taken over from older data.
    Carry,
}

impl EffectSource {
    /// The token stored in the `source` column of the log.
    #[must_use]
    pub const fn as_db_str(self) -> &'static str {
        match self {
            Self::Turn => "turn",
            Self::Social => "social",
            Self::Audience => "audience",
            Self::Carry => "carry",
        }
    }

    #[must_use]
    pub fn from_db_str(value: &str) -> Option<Self> {
        [Self::Turn, Self::Social, Self::Audience, Self::Carry]
            .into_iter()
            .find(|source| source.as_db_str() == value)
    }
}

/// What a log row carries beyond the state of a 1:1 chat; every row of a 1:1 chat has the default.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageEffectOrigin {
    /// The member the relationship in the row is about; `None` means the persona.
    #[serde(default)]
    pub counterpart_character_id: Option<CharacterId>,
    #[serde(default)]
    pub source: EffectSource,
    /// The place among the rows of the same source; a turn has only one.
    #[serde(default)]
    pub ordinal: u32,
    /// The memory run that wrote the row.
    #[serde(default)]
    pub run_id: Option<DynamicMemoryRunId>,
    /// The stored event document, kept as its exact text.
    #[serde(default)]
    pub event_json: Option<String>,
}

impl MessageEffectOrigin {
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Checks the rules the log table enforces for a row of `character_id`.
    pub fn validate(
        &self,
        character_id: CharacterId,
    ) -> Result<(), CompanionTurnEffectRepositoryError> {
        let reason = if self.counterpart_character_id == Some(character_id) {
            "a log row's counterpart is its own character"
        } else if self.source == EffectSource::Turn && self.ordinal != 0 {
            "a message has only one turn row per character"
        } else if self
            .event_json
            .as_deref()
            .is_some_and(|event| serde_json::from_str::<serde::de::IgnoredAny>(event).is_err())
        {
            "a log row's event is not valid JSON"
        } else {
            return Ok(());
        };
        Err(CompanionTurnEffectRepositoryError::Invalid {
            reason: reason.to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionTurnEffectSeed {
    pub relationship_delta: RelationshipDelta,
    pub emotion_delta: CompanionEmotionDelta,
    pub signal_changes: CompanionSignalChanges,
    /// Which participant this effect was seeded from.
    #[serde(default)]
    pub actor: EffectActor,
    /// The runtime state as it stood before this turn's deltas were applied,
    /// so an edit or swipe can restore it and recompute forward. `None` for
    /// effects that predate the checkpoint or carry no state change.
    #[serde(default)]
    pub pre_state: Option<CompanionRuntimeState>,
    /// The runtime state as it stood right after this turn's deltas were
    /// applied, so selecting or forking a branch can restore the companion to
    /// this branch tail's state instead of whichever branch was written last.
    /// `None` for effects that predate the checkpoint or carry no state change.
    #[serde(default)]
    pub post_state: Option<CompanionRuntimeState>,
}

impl CompanionTurnEffectSeed {
    #[must_use]
    pub fn from_transition(transition: &CompanionTurnTransition) -> Self {
        Self {
            relationship_delta: RelationshipDelta {
                closeness: transition.current.relationship_state.closeness
                    - transition.effect_baseline.relationship_state.closeness,
                trust: transition.current.relationship_state.trust
                    - transition.effect_baseline.relationship_state.trust,
                affection: transition.current.relationship_state.affection
                    - transition.effect_baseline.relationship_state.affection,
                tension: transition.current.relationship_state.tension
                    - transition.effect_baseline.relationship_state.tension,
                stability: transition.current.relationship_state.stability
                    - transition.effect_baseline.relationship_state.stability,
            },
            emotion_delta: CompanionEmotionDelta::between(
                &transition.effect_baseline.emotional_state.levels,
                &transition.current.emotional_state.levels,
            ),
            signal_changes: CompanionSignalChanges {
                added: transition
                    .current
                    .active_signals
                    .iter()
                    .filter(|signal| !transition.previous.active_signals.contains(signal))
                    .cloned()
                    .collect(),
                removed: transition
                    .previous
                    .active_signals
                    .iter()
                    .filter(|signal| !transition.current.active_signals.contains(signal))
                    .cloned()
                    .collect(),
            },
            actor: EffectActor::User,
            pre_state: Some(transition.previous.clone()),
            post_state: Some(transition.current.clone()),
        }
    }

    pub fn validate(&self) -> Result<(), CompanionTurnEffectRepositoryError> {
        let relationship = &self.relationship_delta;
        let relationship_values = [
            relationship.closeness,
            relationship.trust,
            relationship.affection,
            relationship.tension,
            relationship.stability,
        ];
        if relationship_values
            .into_iter()
            .any(|value| !value.is_finite() || !(-2.0..=2.0).contains(&value))
            || self.emotion_delta.to_array().into_iter().any(|value| {
                !value.is_finite() || !(-FEELING_LEVEL_MAX..=FEELING_LEVEL_MAX).contains(&value)
            })
            || self.signal_changes.added.len() + self.signal_changes.removed.len()
                > MAX_SIGNAL_CHANGES
            || self
                .signal_changes
                .added
                .iter()
                .chain(&self.signal_changes.removed)
                .any(|signal| signal.trim().is_empty() || signal.len() > MAX_SIGNAL_BYTES)
        {
            return Err(CompanionTurnEffectRepositoryError::Invalid {
                reason: "a signal is blank or longer than the limit".to_owned(),
            });
        }
        let mut signals = std::collections::HashSet::new();
        if !self
            .signal_changes
            .added
            .iter()
            .chain(&self.signal_changes.removed)
            .all(|signal| signals.insert(signal))
        {
            return Err(CompanionTurnEffectRepositoryError::Invalid {
                reason: "signal changes repeat a signal".to_owned(),
            });
        }
        if let Some(pre_state) = &self.pre_state {
            crate::validate_runtime_state(pre_state).map_err(|error| {
                CompanionTurnEffectRepositoryError::Invalid {
                    reason: format!("the pre-turn checkpoint is invalid: {error:?}"),
                }
            })?;
        }
        if let Some(post_state) = &self.post_state {
            crate::validate_runtime_state(post_state).map_err(|error| {
                CompanionTurnEffectRepositoryError::Invalid {
                    reason: format!("the post-turn checkpoint is invalid: {error:?}"),
                }
            })?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompanionTurnEffectStatus {
    Processing,
    Ready,
    Failed,
    Invalidated,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionMemoryChanges {
    pub added: Vec<MemoryId>,
    pub updated: Vec<MemoryId>,
    pub superseded: Vec<MemoryId>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionEffectSourceWindow {
    pub message_ids: Vec<MessageId>,
    pub enqueued_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionTurnEffect {
    pub id: CompanionEffectId,
    pub conversation_id: ConversationId,
    pub turn_id: GenerationTurnId,
    pub user_message_id: Option<MessageId>,
    pub assistant_message_id: MessageId,
    pub status: CompanionTurnEffectStatus,
    pub summary: Option<String>,
    pub seed: CompanionTurnEffectSeed,
    pub memory_changes: CompanionMemoryChanges,
    pub source_window: Option<CompanionEffectSourceWindow>,
    pub created_at: TimestampMillis,
    pub updated_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompanionTurnEffectOutcome {
    Ready {
        summary: Option<String>,
        memory_changes: CompanionMemoryChanges,
        source_window: CompanionEffectSourceWindow,
    },
    Failed {
        summary: String,
    },
}

impl CompanionTurnEffectOutcome {
    pub fn validate(&self) -> Result<(), CompanionTurnEffectRepositoryError> {
        let summary = match self {
            Self::Ready { summary, .. } => summary.as_deref(),
            Self::Failed { summary } => Some(summary.as_str()),
        };
        if summary.is_some_and(|value| value.len() > MAX_SUMMARY_BYTES)
            || matches!(self, Self::Failed { summary } if summary.trim().is_empty())
        {
            return Err(CompanionTurnEffectRepositoryError::Invalid {
                reason: "the summary is too long or a failed effect has a blank summary".to_owned(),
            });
        }
        if let Self::Ready {
            memory_changes,
            source_window,
            ..
        } = self
        {
            let memories = memory_changes
                .added
                .iter()
                .chain(&memory_changes.updated)
                .chain(&memory_changes.superseded);
            let mut unique_memories = std::collections::HashSet::new();
            if memory_changes.added.len()
                + memory_changes.updated.len()
                + memory_changes.superseded.len()
                > MAX_MEMORY_CHANGES
                || !memories.into_iter().all(|id| unique_memories.insert(id))
                || source_window.message_ids.len() > 2
            {
                return Err(CompanionTurnEffectRepositoryError::Invalid { reason: "the memory changes exceed the limit, repeat a memory or the source window has more than two messages".to_owned() });
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompanionTurnEffectRepositoryError {
    NotFound,
    Conflict,
    Invalid { reason: String },
    Corrupt { reason: String },
    Failure { reason: String },
}

/// The labels a message fired, from the states around it; none while the chat was paused, where the state stays as it was.
#[must_use]
pub fn fired_between(before: &CompanionRuntimeState, after: &CompanionRuntimeState) -> Vec<String> {
    if before == after {
        Vec::new()
    } else {
        after.active_signals.clone()
    }
}

/// What one message did to the companion, read from its log row.
#[derive(Debug, Clone, PartialEq)]
pub struct CompanionMessageSheet {
    pub relationship_delta: RelationshipDelta,
    pub emotion_delta: CompanionEmotionDelta,
    pub signal_changes: CompanionSignalChanges,
    /// The labels this message fired that move a feeling.
    pub fired: Vec<String>,
    /// How full the feelings were after this message.
    pub levels: Option<crate::FeelingLevels>,
    /// Where the relationship stood after this message.
    pub relationship: Option<crate::RelationshipState>,
    /// Relationship and emotions were paused for this message: the state after it is the state before it.
    pub paused: bool,
    /// The message was deleted.
    pub invalidated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompanionMessageMemoryProgress {
    /// Visible user and assistant messages before this one on its timeline.
    pub dialogue_index: u64,
    pub latest_attempt_failed: bool,
    pub succeeded_run_id: Option<lettuce_types::DynamicMemoryRunId>,
}

pub trait CompanionTurnEffectRepository: Send + Sync {
    fn active_branch_for_conversation(
        &self,
        _conversation_id: ConversationId,
    ) -> Result<ConversationBranchId, CompanionTurnEffectRepositoryError> {
        Err(CompanionTurnEffectRepositoryError::Invalid {
            reason: "this repository cannot look up the active branch".to_owned(),
        })
    }

    fn get_for_message(
        &self,
        conversation_id: ConversationId,
        assistant_message_id: MessageId,
    ) -> Result<Option<CompanionTurnEffect>, CompanionTurnEffectRepositoryError>;

    /// The state logged before a message under the owner's persona; `None` when it has no such row.
    fn companion_pre_state_for_message(
        &self,
        _owner: CompanionStateOwner,
        _message_id: MessageId,
    ) -> Result<Option<CompanionRuntimeState>, CompanionTurnEffectRepositoryError> {
        Err(CompanionTurnEffectRepositoryError::Invalid {
            reason: "this repository cannot look up a companion pre-state".to_owned(),
        })
    }

    /// The effect sheet of a message; `None` when it has no log row.
    fn sheet_for_message(
        &self,
        _conversation_id: ConversationId,
        _message_id: MessageId,
    ) -> Result<Option<CompanionMessageSheet>, CompanionTurnEffectRepositoryError> {
        Err(CompanionTurnEffectRepositoryError::Invalid {
            reason: "this repository cannot read a companion effect sheet".to_owned(),
        })
    }

    /// Where the memory system stands for a message, read from its runs.
    fn memory_progress_for_message(
        &self,
        _conversation_id: ConversationId,
        _message_id: MessageId,
        _branch_id: lettuce_types::ConversationBranchId,
    ) -> Result<CompanionMessageMemoryProgress, CompanionTurnEffectRepositoryError> {
        Err(CompanionTurnEffectRepositoryError::Invalid {
            reason: "this repository cannot read memory progress".to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use lettuce_types::TimestampMillis;

    use super::*;
    use crate::{
        CompanionTurnInput, MessageAuthor, RegulationStyle, RelationshipDefaults, apply_turn,
        initial_runtime_state,
    };

    fn turn(previous: &CompanionRuntimeState, fired: &[&str]) -> CompanionTurnTransition {
        apply_turn(
            previous,
            &RegulationStyle::default(),
            &RelationshipDefaults::default(),
            &CompanionTurnInput {
                fired: fired.iter().map(|label| (*label).to_owned()).collect(),
                author: MessageAuthor::Companion,
                now: TimestampMillis::new(60_000),
            },
        )
    }

    #[test]
    fn the_states_around_a_message_name_the_labels_it_fired_and_none_under_a_pause() {
        let start = initial_runtime_state(&RelationshipDefaults::default());
        let first = turn(&start, &["gratitude", "annoyance"]);
        assert_eq!(
            fired_between(&first.previous, &first.current),
            ["gratitude"]
        );
        let again = turn(&first.current, &["gratitude"]);
        assert_eq!(
            fired_between(&again.previous, &again.current),
            ["gratitude"]
        );
        assert!(fired_between(&first.current, &first.current).is_empty());
    }

    #[test]
    fn effect_seed_holds_what_the_message_moved_and_the_signal_changes() {
        let mut previous = initial_runtime_state(&RelationshipDefaults::default());
        previous.emotional_state.levels.warmth = 40.0;
        previous.active_signals = vec!["joy".into(), "old".into()];
        let transition = turn(&previous, &["joy", "gratitude"]);
        let seed = CompanionTurnEffectSeed::from_transition(&transition);

        assert_eq!(seed.signal_changes.added, ["gratitude"]);
        assert_eq!(seed.signal_changes.removed, ["old"]);
        assert_eq!(
            seed.relationship_delta.closeness,
            transition.current.relationship_state.closeness
                - transition.previous.relationship_state.closeness
        );
        assert_eq!(seed.emotion_delta.joy, 40.0);
        assert_eq!(seed.emotion_delta.warmth, 30.0);
        assert_eq!(seed.emotion_delta.fear, 0.0);
        seed.validate().expect("valid seed");
    }

    #[test]
    fn effect_seed_captures_user_actor_and_pre_turn_checkpoint() {
        let previous = initial_runtime_state(&RelationshipDefaults::default());
        let transition = turn(&previous, &["love"]);
        let seed = CompanionTurnEffectSeed::from_transition(&transition);

        assert_eq!(seed.actor, EffectActor::User);
        // The checkpoint is the exact pre-turn state, not the moved current one.
        assert_eq!(seed.pre_state.as_ref(), Some(&transition.previous));
        assert_ne!(seed.pre_state.as_ref(), Some(&transition.current));
        assert_eq!(
            seed.pre_state
                .as_ref()
                .map(|state| state.relationship_state.interaction_count),
            Some(0),
        );
        assert_eq!(transition.current.relationship_state.interaction_count, 1);
    }

    #[test]
    fn seed_validate_rejects_an_out_of_range_pre_state_checkpoint() {
        let previous = initial_runtime_state(&RelationshipDefaults::default());
        let transition = turn(&previous, &[]);
        let mut seed = CompanionTurnEffectSeed::from_transition(&transition);
        seed.validate()
            .expect("a checkpoint from a real transition is valid");

        // A level must stay between 0 and 100; a corrupt checkpoint must be rejected.
        seed.pre_state
            .as_mut()
            .expect("checkpoint")
            .emotional_state
            .levels
            .warmth = 150.0;
        assert!(seed.validate().is_err());
    }

    #[test]
    fn a_seed_of_an_older_version_loads_and_its_ten_emotion_deltas_are_dropped() {
        let vector = r#"{"warmth":0.1,"trust":0,"calm":0,"vulnerability":0,"longing":0,"hurt":0,"tension":0,"irritation":0,"affectionIntensity":0,"reassuranceNeed":0}"#;
        let stored = format!(
            r#"{{"relationship_delta":{{"closeness":0.1,"trust":0,"affection":0,"tension":0,"stability":0}},"emotion_delta":{{"felt":{vector},"expressed":{vector},"blocked":{vector}}},"signal_changes":{{"added":["warmth"],"removed":[]}}}}"#
        );
        let seed: CompanionTurnEffectSeed = serde_json::from_str(&stored).expect("older seed");
        assert_eq!(seed.emotion_delta, CompanionEmotionDelta::default());
        assert_eq!(seed.relationship_delta.closeness, 0.1);
        let again: CompanionTurnEffectSeed =
            serde_json::from_str(&serde_json::to_string(&seed).expect("json")).expect("round trip");
        assert_eq!(again, seed);
    }

    #[test]
    fn effect_actor_db_tokens_round_trip_through_serde() {
        assert_eq!(EffectActor::default(), EffectActor::User);
        assert_eq!(EffectActor::User.as_db_str(), "user");
        assert_eq!(EffectActor::Companion.as_db_str(), "companion");
        for actor in [
            EffectActor::User,
            EffectActor::Companion,
            EffectActor::Member,
        ] {
            let json = serde_json::to_string(&actor).expect("serialize actor");
            assert_eq!(json, format!("\"{}\"", actor.as_db_str()));
            assert_eq!(EffectActor::from_db_str(actor.as_db_str()), Some(actor));
            assert_eq!(
                serde_json::from_str::<EffectActor>(&json).expect("deserialize actor"),
                actor,
            );
        }
    }

    #[test]
    fn a_log_rows_origin_defaults_to_a_turn_and_keeps_the_table_rules() {
        assert_eq!(
            serde_json::from_str::<MessageEffectOrigin>("{}").expect("empty origin"),
            MessageEffectOrigin::default()
        );
        for source in [
            EffectSource::Turn,
            EffectSource::Social,
            EffectSource::Audience,
            EffectSource::Carry,
        ] {
            assert_eq!(
                serde_json::to_string(&source).expect("source"),
                format!("\"{}\"", source.as_db_str())
            );
            assert_eq!(EffectSource::from_db_str(source.as_db_str()), Some(source));
        }
        let character = CharacterId::new();
        let social = MessageEffectOrigin {
            counterpart_character_id: Some(CharacterId::new()),
            source: EffectSource::Social,
            ordinal: 1,
            run_id: Some(DynamicMemoryRunId::new()),
            event_json: Some("{\"kind\": \"apology\"}".into()),
        };
        assert!(social.validate(character).is_ok());
        for invalid in [
            MessageEffectOrigin {
                counterpart_character_id: Some(character),
                ..social.clone()
            },
            MessageEffectOrigin {
                source: EffectSource::Turn,
                ..social.clone()
            },
            MessageEffectOrigin {
                event_json: Some("{".into()),
                ..social.clone()
            },
        ] {
            assert!(invalid.validate(character).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn seed_deserializes_without_actor_or_pre_state_as_a_user_checkpointless_seed() {
        // A legacy backup predates the actor and pre_state fields.
        let legacy = serde_json::json!({
            "relationship_delta": {
                "closeness": 0.0, "trust": 0.0, "affection": 0.0, "tension": 0.0, "stability": 0.0
            },
            "emotion_delta": {
                "felt": { "warmth": 0.0 },
                "expressed": { "warmth": 0.0 },
                "blocked": { "warmth": 0.0 }
            },
            "signal_changes": { "added": [], "removed": [] }
        });
        let seed: CompanionTurnEffectSeed =
            serde_json::from_value(legacy).expect("legacy seed deserializes");
        assert_eq!(seed.actor, EffectActor::User);
        assert_eq!(seed.pre_state, None);
    }
}
