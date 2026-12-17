use lettuce_types::{CharacterId, PersonaId};

use crate::{
    CompanionSoulConfig, EmotionalState, GroupCompanionCheckpoint, GroupMemberRelationship,
    GroupPersonaRelationship, RelationshipAxis, RelationshipReading, RelationshipState,
    TensionReading, group_persona_relationship, initial_runtime_state,
};

#[derive(Debug, Clone, Copy)]
pub struct GroupCompanionMember<'a> {
    pub character_id: CharacterId,
    pub config: &'a CompanionSoulConfig,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroupCompanionMemberState {
    pub emotional_state: EmotionalState,
    pub member_relationships: Vec<GroupMemberRelationship>,
    pub persona_relationships: Vec<GroupPersonaRelationship>,
}

impl GroupCompanionMemberState {
    /// The member's relationship to `persona_id` in this chat, or the character's baseline.
    #[must_use]
    pub fn persona_relationship(
        &self,
        persona_id: Option<PersonaId>,
        config: &CompanionSoulConfig,
    ) -> RelationshipState {
        group_persona_relationship(&self.persona_relationships, persona_id)
            .cloned()
            .unwrap_or_else(|| initial_group_relationship(config))
    }
}

impl From<GroupCompanionCheckpoint> for GroupCompanionMemberState {
    fn from(checkpoint: GroupCompanionCheckpoint) -> Self {
        Self {
            emotional_state: checkpoint.emotional_state,
            member_relationships: checkpoint.member_relationships,
            persona_relationships: checkpoint.persona_relationships,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroupMemberStance {
    pub target_character_id: CharacterId,
    pub closeness: RelationshipReading,
    pub trust: RelationshipReading,
    pub affection: RelationshipReading,
    pub tension: TensionReading,
}

#[must_use]
pub fn initial_group_member_state(config: &CompanionSoulConfig) -> GroupCompanionMemberState {
    GroupCompanionMemberState {
        emotional_state: initial_runtime_state(
            &config.soul.baseline_affect,
            &config.soul.regulation_style,
            &config.relationship_defaults,
        )
        .emotional_state,
        member_relationships: Vec::new(),
        persona_relationships: Vec::new(),
    }
}

#[must_use]
pub fn initial_group_relationship(config: &CompanionSoulConfig) -> RelationshipState {
    initial_runtime_state(
        &config.soul.baseline_affect,
        &config.soul.regulation_style,
        &config.relationship_defaults,
    )
    .relationship_state
}

#[must_use]
pub fn group_member_stances(state: &GroupCompanionMemberState) -> Vec<GroupMemberStance> {
    state
        .member_relationships
        .iter()
        .map(|relationship| GroupMemberStance {
            target_character_id: relationship.target_character_id,
            closeness: RelationshipReading::of(
                RelationshipAxis::Closeness,
                relationship.state.closeness,
            ),
            trust: RelationshipReading::of(RelationshipAxis::Trust, relationship.state.trust),
            affection: RelationshipReading::of(
                RelationshipAxis::Affection,
                relationship.state.affection,
            ),
            tension: TensionReading::of(relationship.state.tension),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RelationshipBand, TensionBand};
    use lettuce_types::TimestampMillis;

    fn config() -> CompanionSoulConfig {
        CompanionSoulConfig::default()
    }

    #[test]
    fn stances_map_relationship_bands() {
        let config = config();
        let a = CharacterId::new();
        let b = CharacterId::new();
        let state = GroupCompanionMemberState {
            emotional_state: initial_group_member_state(&config).emotional_state,
            member_relationships: vec![
                GroupMemberRelationship {
                    target_character_id: a,
                    state: RelationshipState {
                        closeness: 0.8,
                        trust: -0.6,
                        affection: 0.3,
                        tension: 0.7,
                        stability: 0.5,
                        interaction_count: 1,
                        last_interaction_at: TimestampMillis::new(1),
                    },
                },
                GroupMemberRelationship {
                    target_character_id: b,
                    state: RelationshipState {
                        closeness: -0.2,
                        trust: 0.1,
                        affection: -0.3,
                        tension: 0.1,
                        stability: 0.5,
                        interaction_count: 1,
                        last_interaction_at: TimestampMillis::new(1),
                    },
                },
            ],
            persona_relationships: Vec::new(),
        };
        let stances = group_member_stances(&state);

        assert_eq!(stances.len(), 2);
        assert_eq!(stances[0].target_character_id, a);
        assert_eq!(
            stances[0].closeness,
            RelationshipReading::of(RelationshipAxis::Closeness, 0.8)
        );
        assert_eq!(stances[0].closeness.band, RelationshipBand::Highest);
        assert_eq!(stances[0].trust.band, RelationshipBand::Lower);
        assert_eq!(stances[0].affection.band, RelationshipBand::High);
        assert_eq!(stances[0].tension.band, TensionBand::Strained);

        assert_eq!(stances[1].target_character_id, b);
        assert_eq!(stances[1].closeness.band, RelationshipBand::Low);
        assert_eq!(stances[1].trust.band, RelationshipBand::Neutral);
        assert_eq!(stances[1].affection.band, RelationshipBand::Low);
        assert_eq!(stances[1].tension.band, TensionBand::Calm);
    }
}
