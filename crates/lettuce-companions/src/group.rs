use std::collections::{BTreeMap, BTreeSet, HashSet};

use lettuce_conversations::{
    ChooseCandidate, ChooseCandidateResult, ConversationRepositoryError, EditMessage,
    EditMessageResult, FinalizationDraft, GenerationFinalizationResult, OperationToken,
    SendConversation, SendConversationResult,
};
use lettuce_types::{
    CharacterId, ConversationBranchId, ConversationId, GenerationAttemptId, GenerationTurnId,
    MemorySpaceId, MessageCandidateId, MessageId, MessageRevisionId, PersonaId, Revision,
    TimestampMillis, ToolExecutionId, UsageEventId,
};
use serde::{Deserialize, Serialize};

use crate::{
    CompanionEmotionDelta, CompanionSignalBundle, CompanionSignalChanges,
    EmotionalState, GroupBranchAudience, GroupCompanionMemberState, GroupLogRow,
    GroupSocialEvent, GroupSocialEventCatalog, RelationshipDelta, RelationshipState,
};

const MAX_SIGNAL_BYTES: usize = 256;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupMemberRelationship {
    pub target_character_id: CharacterId,
    pub state: RelationshipState,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupPersonaRelationship {
    /// `None` is the default persona.
    pub persona_id: Option<PersonaId>,
    pub state: RelationshipState,
}

#[must_use]
pub fn group_persona_relationship(
    relationships: &[GroupPersonaRelationship],
    persona_id: Option<PersonaId>,
) -> Option<&RelationshipState> {
    relationships
        .iter()
        .find(|relationship| relationship.persona_id == persona_id)
        .map(|relationship| &relationship.state)
}

pub fn upsert_group_persona_relationship(
    relationships: &mut Vec<GroupPersonaRelationship>,
    persona_id: Option<PersonaId>,
    state: RelationshipState,
) {
    match relationships
        .iter_mut()
        .find(|relationship| relationship.persona_id == persona_id)
    {
        Some(relationship) => relationship.state = state,
        None => relationships.push(GroupPersonaRelationship { persona_id, state }),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "kind", rename_all = "snake_case")]
pub enum GroupCompanionTarget {
    Persona { persona_id: Option<PersonaId> },
    Character { character_id: CharacterId },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupCompanionEffectReason {
    Witnessed,
    Addressed,
    SocialEvent,
    Unheard,
    LeftAudience,
    Overheard,
    JoinedAudience,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupCompanionRelationshipChange {
    pub target: GroupCompanionTarget,
    pub delta: RelationshipDelta,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupCompanionEffect {
    pub reason: GroupCompanionEffectReason,
    pub social_event: Option<String>,
    pub emotion_delta: CompanionEmotionDelta,
    pub relationship_change: Option<GroupCompanionRelationshipChange>,
    pub signal_changes: CompanionSignalChanges,
    #[serde(default)]
    pub by_user: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudienceCorrectionOrigin {
    Model,
    User,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupCompanionMessageSource {
    pub revision_id: Option<MessageRevisionId>,
    pub candidate_id: Option<MessageCandidateId>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroupCompanionCheckpoint {
    pub message_id: MessageId,
    pub character_id: CharacterId,
    pub source: GroupCompanionMessageSource,
    pub emotional_state: EmotionalState,
    pub member_relationships: Vec<GroupMemberRelationship>,
    /// The member's relationship to every persona it has dealt with in this chat.
    pub persona_relationships: Vec<GroupPersonaRelationship>,
    pub effects: Vec<GroupCompanionEffect>,
    pub created_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupCompanionRepositoryError {
    Conflict,
    Invalid { reason: String },
    Corrupt { reason: String },
    Failure { reason: String },
}

/// Reads a companion group chat from its message log.
pub trait GroupCompanionRepository: Send + Sync {
    /// Every member's state at the end of a branch; one without a row on its path stands at its character's baseline.
    fn group_member_states(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
    ) -> Result<BTreeMap<CharacterId, GroupCompanionMemberState>, GroupCompanionRepositoryError>;

    /// The same right after one message.
    fn group_member_states_at(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
    ) -> Result<BTreeMap<CharacterId, GroupCompanionMemberState>, GroupCompanionRepositoryError>;

    /// The members whose state on the branch was moved by a message or an event.
    fn group_logged_members(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
    ) -> Result<BTreeSet<CharacterId>, GroupCompanionRepositoryError>;

    /// The rows of the given messages, in the order they take effect per member.
    fn group_log_rows(
        &self,
        conversation_id: ConversationId,
        message_ids: &[MessageId],
    ) -> Result<Vec<GroupLogRow>, GroupCompanionRepositoryError>;

    fn branch_audience(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
    ) -> Result<GroupBranchAudience, GroupCompanionRepositoryError>;

    /// The member's perspective space on this branch, if one was created.
    fn perspective_space(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        character_id: CharacterId,
    ) -> Result<Option<MemorySpaceId>, GroupCompanionRepositoryError>;

    /// The member's perspective space on this branch, created empty when missing.
    fn ensure_perspective_space(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        character_id: CharacterId,
    ) -> Result<MemorySpaceId, GroupCompanionRepositoryError>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroupPerspectiveMemory {
    pub execution_id: ToolExecutionId,
    pub character_id: CharacterId,
    pub text: String,
    pub category: lettuce_memory::MemoryCategory,
    pub important: bool,
    pub source_message_id: MessageId,
    pub observed_at: TimestampMillis,
}

#[derive(Debug, Clone)]
pub struct GroupCompanionRoundOutputs {
    pub members: Vec<CharacterId>,
    pub perspective_memories: Vec<GroupPerspectiveMemory>,
    pub social_events: Vec<(ToolExecutionId, GroupSocialEvent)>,
    pub audience_corrections: Vec<(ToolExecutionId, GroupAudienceCorrection)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupAudienceCorrection {
    pub character_id: CharacterId,
    pub message_id: MessageId,
    pub heard: bool,
    pub scope: lettuce_memory::AudienceScope,
}

pub trait GroupCompanionMemoryRoundWriter: Send + Sync {
    fn commit_group_companion_memory_round(
        &self,
        commit: lettuce_memory::DynamicMemoryBackgroundRoundCommit,
        outputs: GroupCompanionRoundOutputs,
        catalog: &GroupSocialEventCatalog,
        now: TimestampMillis,
    ) -> Result<
        lettuce_memory::DynamicMemoryBackgroundRoundSettlement,
        lettuce_memory::DynamicMemoryRunRepositoryError,
    >;
}

/// A classified message of a companion group chat. Who hears it, whom it answers and the states before it are read in the transaction that writes the message.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedGroupMessage {
    pub conversation_id: ConversationId,
    /// The persona the chat uses now.
    pub persona_id: Option<PersonaId>,
    /// The members taking part in the chat now.
    pub members: Vec<CharacterId>,
    /// The members the text names.
    pub named: Vec<CharacterId>,
    /// Whether the text names the persona.
    pub names_persona: bool,
    pub signals: CompanionSignalBundle,
    pub at: TimestampMillis,
}

/// Writes a message of a companion group chat together with its log rows.
pub trait GroupCompanionTurnWriter: Send + Sync {
    fn begin_group_companion_send(
        &self,
        command: &SendConversation,
        prepared: &PreparedGroupMessage,
        now: TimestampMillis,
    ) -> Result<SendConversationResult, ConversationRepositoryError>;

    #[allow(clippy::too_many_arguments)]
    fn finalize_group_companion_generation(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        expected_conversation_revision: Revision,
        expected_turn_revision: Revision,
        operation: &OperationToken,
        draft: FinalizationDraft,
        usage_event_id: UsageEventId,
        prepared: &PreparedGroupMessage,
        now: TimestampMillis,
    ) -> Result<GenerationFinalizationResult, ConversationRepositoryError>;

    fn edit_message_with_group_companion(
        &self,
        command: &EditMessage,
        prepared: &PreparedGroupMessage,
        now: TimestampMillis,
    ) -> Result<EditMessageResult, ConversationRepositoryError>;

    fn choose_candidate_with_group_companion(
        &self,
        command: &ChooseCandidate,
        prepared: &PreparedGroupMessage,
        now: TimestampMillis,
    ) -> Result<ChooseCandidateResult, ConversationRepositoryError>;
}

impl GroupCompanionCheckpoint {
    pub fn validate(&self) -> Result<(), GroupCompanionRepositoryError> {
        let emotional = &self.emotional_state;
        let momentum = &emotional.momentum;
        if !emotional.felt.is_unit()
            || !emotional.expressed.is_unit()
            || !emotional.blocked.is_unit()
            || [
                momentum.warmth,
                momentum.trust,
                momentum.calm,
                momentum.vulnerability,
                momentum.longing,
                momentum.hurt,
                momentum.tension,
                momentum.irritation,
                momentum.affection_intensity,
                momentum.reassurance_need,
            ]
            .into_iter()
            .any(|value| !value.is_finite() || !(-1.0..=1.0).contains(&value))
            || !emotional.confidence.is_finite()
            || !(0.0..=1.0).contains(&emotional.confidence)
        {
            return Err(invalid("the emotional state has an out-of-range value"));
        }
        if emotional
            .active_drivers
            .iter()
            .chain(self.effects.iter().flat_map(|effect| {
                effect
                    .signal_changes
                    .added
                    .iter()
                    .chain(&effect.signal_changes.removed)
            }))
            .any(|signal| signal.trim().is_empty() || signal.len() > MAX_SIGNAL_BYTES)
        {
            return Err(invalid("a signal is blank or longer than the limit"));
        }
        let mut targets = HashSet::new();
        if self.member_relationships.iter().any(|relationship| {
            relationship.target_character_id == self.character_id
                || !targets.insert(relationship.target_character_id)
                || !relationship_in_range(&relationship.state)
        }) {
            return Err(invalid(
                "a member relationship repeats a target, targets the owner or has an out-of-range value",
            ));
        }
        let mut personas = HashSet::new();
        if self.persona_relationships.iter().any(|relationship| {
            !personas.insert(relationship.persona_id)
                || !relationship_in_range(&relationship.state)
        }) {
            return Err(invalid(
                "a persona relationship repeats a persona or has an out-of-range value",
            ));
        }
        for effect in &self.effects {
            let social_event = effect.social_event.as_deref();
            let is_social = effect.reason == GroupCompanionEffectReason::SocialEvent;
            let valid_social = match social_event {
                Some(value) => !value.trim().is_empty(),
                None => false,
            };
            if is_social != social_event.is_some() || (is_social && !valid_social) {
                return Err(invalid(
                    "an effect's social event does not match its reason",
                ));
            }
            if effect.relationship_change.as_ref().is_some_and(|change| {
                matches!(
                    change.target,
                    GroupCompanionTarget::Character { character_id }
                        if character_id == self.character_id
                )
            }) {
                return Err(invalid("an effect targets its owner character"));
            }
        }
        Ok(())
    }
}

fn invalid(reason: &str) -> GroupCompanionRepositoryError {
    GroupCompanionRepositoryError::Invalid {
        reason: reason.to_owned(),
    }
}

fn relationship_in_range(state: &RelationshipState) -> bool {
    signed(state.closeness)
        && signed(state.trust)
        && signed(state.affection)
        && unit(state.tension)
        && unit(state.stability)
}

fn signed(value: f64) -> bool {
    value.is_finite() && (-1.0..=1.0).contains(&value)
}

fn unit(value: f64) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EmotionVector, RelationshipDelta, RelationshipState};

    fn relationship(target_character_id: CharacterId) -> GroupMemberRelationship {
        GroupMemberRelationship {
            target_character_id,
            state: RelationshipState {
                closeness: 0.2,
                trust: 0.4,
                affection: 0.1,
                tension: 0.05,
                stability: 0.8,
                interaction_count: 3,
                last_interaction_at: TimestampMillis::new(5),
            },
        }
    }

    fn effect(reason: GroupCompanionEffectReason) -> GroupCompanionEffect {
        GroupCompanionEffect {
            reason,
            social_event: (reason == GroupCompanionEffectReason::SocialEvent)
                .then(|| "party".into()),
            emotion_delta: CompanionEmotionDelta::default(),
            relationship_change: Some(GroupCompanionRelationshipChange {
                target: GroupCompanionTarget::Persona { persona_id: None },
                delta: RelationshipDelta::default(),
            }),
            signal_changes: CompanionSignalChanges {
                added: vec!["emotion:warmth".into()],
                removed: vec!["emotion:hurt".into()],
            },
            by_user: false,
        }
    }

    fn checkpoint() -> GroupCompanionCheckpoint {
        let character_id = CharacterId::new();
        GroupCompanionCheckpoint {
            message_id: MessageId::new(),
            character_id,
            source: GroupCompanionMessageSource {
                revision_id: Some(MessageRevisionId::new()),
                candidate_id: None,
            },
            emotional_state: EmotionalState {
                felt: EmotionVector {
                    warmth: 0.5,
                    ..EmotionVector::default()
                },
                expressed: EmotionVector::default(),
                blocked: EmotionVector::default(),
                momentum: EmotionVector {
                    hurt: -0.5,
                    ..EmotionVector::default()
                },
                active_drivers: vec!["emotion:warmth".into()],
                confidence: 0.7,
                updated_at: TimestampMillis::new(5),
            },
            member_relationships: vec![relationship(CharacterId::new())],
            persona_relationships: vec![GroupPersonaRelationship {
                persona_id: None,
                state: relationship(CharacterId::new()).state,
            }],
            effects: vec![
                effect(GroupCompanionEffectReason::Witnessed),
                effect(GroupCompanionEffectReason::SocialEvent),
            ],
            created_at: TimestampMillis::new(5),
        }
    }

    #[test]
    fn valid_checkpoint_passes() {
        assert_eq!(checkpoint().validate(), Ok(()));
    }

    #[test]
    fn effects_without_by_user_still_decode_as_model_effects() {
        let mut value =
            serde_json::to_value(effect(GroupCompanionEffectReason::Witnessed)).expect("effect");
        value
            .as_object_mut()
            .expect("object")
            .remove("by_user")
            .expect("by_user");
        let effect = serde_json::from_value::<GroupCompanionEffect>(value).expect("legacy effect");
        assert!(!effect.by_user);
    }

    #[test]
    fn emotional_state_must_be_in_range() {
        let mut value = checkpoint();
        value.emotional_state.felt.hurt = -0.1;
        assert!(matches!(
            value.validate(),
            Err(GroupCompanionRepositoryError::Invalid { .. })
        ));

        let mut value = checkpoint();
        value.emotional_state.momentum.hurt = 1.1;
        assert!(matches!(
            value.validate(),
            Err(GroupCompanionRepositoryError::Invalid { .. })
        ));

        let mut value = checkpoint();
        value.emotional_state.confidence = f64::NAN;
        assert!(matches!(
            value.validate(),
            Err(GroupCompanionRepositoryError::Invalid { .. })
        ));
    }

    #[test]
    fn signals_must_be_non_blank_and_bounded() {
        let mut value = checkpoint();
        value.emotional_state.active_drivers = vec!["  ".into()];
        assert!(matches!(
            value.validate(),
            Err(GroupCompanionRepositoryError::Invalid { .. })
        ));

        let mut value = checkpoint();
        value.effects[0].signal_changes.added = vec!["x".repeat(257)];
        assert!(matches!(
            value.validate(),
            Err(GroupCompanionRepositoryError::Invalid { .. })
        ));
    }

    #[test]
    fn member_relationships_must_be_unique_and_not_self() {
        let mut value = checkpoint();
        value.member_relationships[0].target_character_id = value.character_id;
        assert!(matches!(
            value.validate(),
            Err(GroupCompanionRepositoryError::Invalid { .. })
        ));

        let mut value = checkpoint();
        let duplicate = value.member_relationships[0].clone();
        value.member_relationships.push(duplicate);
        assert!(matches!(
            value.validate(),
            Err(GroupCompanionRepositoryError::Invalid { .. })
        ));

        let mut value = checkpoint();
        value.member_relationships[0].state.trust = 1.2;
        assert!(matches!(
            value.validate(),
            Err(GroupCompanionRepositoryError::Invalid { .. })
        ));
    }

    #[test]
    fn persona_relationships_must_be_unique_and_in_range() {
        let mut value = checkpoint();
        let duplicate = value.persona_relationships[0].clone();
        value.persona_relationships.push(duplicate);
        assert!(matches!(
            value.validate(),
            Err(GroupCompanionRepositoryError::Invalid { .. })
        ));

        let mut value = checkpoint();
        value.persona_relationships.push(GroupPersonaRelationship {
            persona_id: Some(PersonaId::new()),
            state: value.persona_relationships[0].state.clone(),
        });
        assert_eq!(value.validate(), Ok(()));

        let mut value = checkpoint();
        value.persona_relationships[0].state.tension = -0.1;
        assert!(matches!(
            value.validate(),
            Err(GroupCompanionRepositoryError::Invalid { .. })
        ));
    }

    #[test]
    fn social_events_and_character_targets_must_match() {
        let mut value = checkpoint();
        value.effects[0].social_event = Some("party".into());
        assert!(matches!(
            value.validate(),
            Err(GroupCompanionRepositoryError::Invalid { .. })
        ));

        let mut value = checkpoint();
        value.effects[1].social_event = None;
        assert!(matches!(
            value.validate(),
            Err(GroupCompanionRepositoryError::Invalid { .. })
        ));

        let mut value = checkpoint();
        value.effects[0].relationship_change = Some(GroupCompanionRelationshipChange {
            target: GroupCompanionTarget::Character {
                character_id: value.character_id,
            },
            delta: RelationshipDelta::default(),
        });
        assert!(matches!(
            value.validate(),
            Err(GroupCompanionRepositoryError::Invalid { .. })
        ));
    }
}
