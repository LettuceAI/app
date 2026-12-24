//! The rules older versions wrote the checkpoint tables by, kept to build the chats the migrations are tested with.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::str::FromStr;

use lettuce_companions::{
    AudienceCorrectionOrigin, CompanionEmotionDelta, CompanionSignalChanges, EmotionalState,
    GroupAudienceChange, GroupAudienceCorrection, GroupCompanionCheckpoint, GroupCompanionEffect,
    GroupCompanionEffectReason, GroupCompanionMember, GroupCompanionMessageSource,
    GroupCompanionRelationshipChange, GroupCompanionRepositoryError as Error, GroupCompanionTarget,
    GroupHearingMark, GroupMemberRelationship, GroupPersonaRelationship, GroupSocialDropReason,
    GroupSocialEvent, RelationshipAxis, RelationshipDefaults, RelationshipDelta, RelationshipState,
    apply_bipolar_delta, group_log_audience, group_persona_relationship,
    initial_group_relationship, upsert_group_persona_relationship,
};
use lettuce_memory::AudienceScope;
use lettuce_types::{
    CharacterId, ConversationBranchId, ConversationId, ConversationParticipantId,
    MessageCandidateId, MessageId, MessageRevisionId, PersonaId, TimestampMillis,
};
use rusqlite::{Connection, Transaction, params};

use super::group_companion_adapter::{AudienceCorrectionOutcome, corrupt, failure};
use crate::Database;
use crate::group_companion_checkpoints::replace_message_checkpoints_in;

type CheckpointRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    i64,
    String,
);

fn load_checkpoint(
    connection: &Connection,
    conversation_id: ConversationId,
    row: CheckpointRow,
) -> Result<GroupCompanionCheckpoint, Error> {
    let message_id = MessageId::from_str(&row.0).map_err(corrupt)?;
    let character_id = CharacterId::from_str(&row.1).map_err(corrupt)?;
    let source = GroupCompanionMessageSource {
        revision_id: row
            .2
            .map(|value| MessageRevisionId::from_str(&value))
            .transpose()
            .map_err(corrupt)?,
        candidate_id: row
            .3
            .map(|value| MessageCandidateId::from_str(&value))
            .transpose()
            .map_err(corrupt)?,
    };
    let emotional_state: EmotionalState = serde_json::from_str(&row.4).map_err(corrupt)?;
    let member_relationships: Vec<GroupMemberRelationship> =
        serde_json::from_str(&row.5).map_err(corrupt)?;
    let persona_relationships: Vec<GroupPersonaRelationship> =
        serde_json::from_str(&row.7).map_err(corrupt)?;
    let effects = load_effects(connection, conversation_id, message_id, character_id)?;
    Ok(GroupCompanionCheckpoint {
        message_id,
        character_id,
        source,
        emotional_state,
        member_relationships,
        persona_relationships,
        effects,
        created_at: TimestampMillis::new(row.6),
    })
}

fn load_effects(
    connection: &Connection,
    conversation_id: ConversationId,
    message_id: MessageId,
    character_id: CharacterId,
) -> Result<Vec<GroupCompanionEffect>, Error> {
    let mut statement = connection
        .prepare(
            "SELECT effect_json FROM group_companion_effects
             WHERE conversation_id = ?1 AND message_id = ?2 AND character_id = ?3
             ORDER BY ordinal",
        )
        .map_err(failure)?;
    let values = statement
        .query_map(
            params![
                conversation_id.to_string(),
                message_id.to_string(),
                character_id.to_string()
            ],
            |row| row.get::<_, String>(0),
        )
        .map_err(failure)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(failure)?;
    values
        .into_iter()
        .map(|value| serde_json::from_str(&value).map_err(corrupt))
        .collect()
}

fn load_checkpoints(
    connection: &Connection,
    conversation_id: ConversationId,
    rows: Vec<CheckpointRow>,
) -> Result<Vec<GroupCompanionCheckpoint>, Error> {
    rows.into_iter()
        .map(|row| load_checkpoint(connection, conversation_id, row))
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CheckpointAudience {
    pub(crate) path: Vec<MessageId>,
    pub(crate) authors: BTreeMap<MessageId, CharacterId>,
    pub(crate) checkpoints: Vec<GroupCompanionCheckpoint>,
    pub(crate) audience: BTreeMap<MessageId, BTreeSet<CharacterId>>,
    pub(crate) away: BTreeSet<CharacterId>,
}

/// Reads the checkpoint tables as the older runtime did.
pub(crate) trait OlderGroupReads {
    fn latest_checkpoints(
        &self,
        conversation_id: ConversationId,
        path: &[MessageId],
    ) -> Result<Vec<GroupCompanionCheckpoint>, Error>;
    fn checkpoints_for_path(
        &self,
        conversation_id: ConversationId,
        path: &[MessageId],
    ) -> Result<Vec<GroupCompanionCheckpoint>, Error>;
}

impl OlderGroupReads for Database {
    fn latest_checkpoints(
        &self,
        conversation_id: ConversationId,
        path: &[MessageId],
    ) -> Result<Vec<GroupCompanionCheckpoint>, Error> {
        let mut latest = BTreeMap::new();
        for checkpoint in self.checkpoints_for_path(conversation_id, path)? {
            latest.insert(checkpoint.character_id, checkpoint);
        }
        Ok(latest.into_values().collect())
    }

    fn checkpoints_for_path(
        &self,
        conversation_id: ConversationId,
        path: &[MessageId],
    ) -> Result<Vec<GroupCompanionCheckpoint>, Error> {
        let connection = self.connection().map_err(failure)?;
        load_checkpoints_for_path_in(&connection, conversation_id, path)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GroupCompanionAuthor {
    Persona { persona_id: Option<PersonaId> },
    Member { character_id: CharacterId },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GroupCompanionEvent {
    pub(crate) message_id: MessageId,
    pub(crate) source: GroupCompanionMessageSource,
    pub(crate) author: GroupCompanionAuthor,
    /// The members that witnessed the event.
    pub(crate) present: Vec<CharacterId>,
    /// The present members the event was directed at.
    pub(crate) addressed: Vec<CharacterId>,
    /// What the older classifier rules made of the message for the relationship.
    pub(crate) relationship_delta: RelationshipDelta,
    pub(crate) at: TimestampMillis,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct GroupSocialOutcome {
    /// The full checkpoint set of every message whose checkpoints changed, in path order.
    pub(crate) checkpoints: Vec<(MessageId, Vec<GroupCompanionCheckpoint>)>,
    pub(crate) applied: Vec<GroupSocialEvent>,
    pub(crate) dropped: Vec<(GroupSocialEvent, GroupSocialDropReason)>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_group_social_events(
    members: &[GroupCompanionMember<'_>],
    path: &[MessageId],
    checkpoints: &[GroupCompanionCheckpoint],
    audience: &BTreeMap<MessageId, BTreeSet<CharacterId>>,
    persona_id: Option<PersonaId>,
    already_applied: &BTreeSet<GroupSocialEvent>,
    events: &[GroupSocialEvent],
    catalog: &OlderSocialCatalog,
) -> GroupSocialOutcome {
    let member_by_id: BTreeMap<CharacterId, GroupCompanionMember<'_>> = members
        .iter()
        .map(|member| (member.character_id, *member))
        .collect();
    let member_ids: HashSet<CharacterId> =
        members.iter().map(|member| member.character_id).collect();
    let path_position: BTreeMap<MessageId, usize> = path
        .iter()
        .enumerate()
        .map(|(position, message_id)| (*message_id, position))
        .collect();

    let (accepted, dropped) = accept_social_events(
        &member_ids,
        path,
        audience,
        already_applied,
        events,
        catalog,
    );
    let mut outcome = GroupSocialOutcome {
        dropped,
        ..GroupSocialOutcome::default()
    };

    let mut working = checkpoints.to_vec();
    for (source_position, _, event, kind) in accepted {
        let target_config = member_by_id[&event.to].config;
        let baseline = initial_group_relationship(target_config);
        let (target, relationship_delta) = if let Some(actor) = event.from {
            let mut source_delta = RelationshipDelta::default();
            for checkpoint in &mut working {
                if checkpoint.character_id != event.to {
                    continue;
                }
                let Some(position) = path_position.get(&checkpoint.message_id).copied() else {
                    continue;
                };
                if position < source_position {
                    continue;
                }
                let before = member_relationship_toward(&checkpoint.member_relationships, actor)
                    .unwrap_or_else(|| baseline.clone());
                let after = apply_relationship_delta(&before, &kind.relationship, &baseline);
                upsert_member_relationship(
                    &mut checkpoint.member_relationships,
                    actor,
                    after.clone(),
                );
                if checkpoint.message_id == event.source_message_id {
                    source_delta = relationship_delta_between(&before, &after);
                }
            }
            (
                GroupCompanionTarget::Character {
                    character_id: actor,
                },
                source_delta,
            )
        } else {
            let mut source_delta = RelationshipDelta::default();
            for checkpoint in &mut working {
                if checkpoint.character_id != event.to {
                    continue;
                }
                let Some(position) = path_position.get(&checkpoint.message_id).copied() else {
                    continue;
                };
                if position < source_position {
                    continue;
                }
                let before =
                    group_persona_relationship(&checkpoint.persona_relationships, persona_id)
                        .cloned()
                        .unwrap_or_else(|| baseline.clone());
                let after = apply_relationship_delta(&before, &kind.relationship, &baseline);
                upsert_group_persona_relationship(
                    &mut checkpoint.persona_relationships,
                    persona_id,
                    after.clone(),
                );
                if checkpoint.message_id == event.source_message_id {
                    source_delta = relationship_delta_between(&before, &after);
                }
            }
            (GroupCompanionTarget::Persona { persona_id }, source_delta)
        };

        if let Some(index) = checkpoint_index(&working, event.source_message_id, event.to) {
            working[index].effects.push(GroupCompanionEffect {
                reason: GroupCompanionEffectReason::SocialEvent,
                social_event: Some(event.kind.clone()),
                emotion_delta: CompanionEmotionDelta::default(),
                relationship_change: Some(GroupCompanionRelationshipChange {
                    target,
                    delta: relationship_delta,
                }),
                signal_changes: CompanionSignalChanges::default(),
                by_user: false,
            });
        }

        if kind.witness {
            for member in members {
                let witness = member.character_id;
                if witness == event.to || event.from == Some(witness) {
                    continue;
                }
                if !audience
                    .get(&event.source_message_id)
                    .is_some_and(|members| members.contains(&witness))
                {
                    continue;
                }
                if let Some(index) = checkpoint_index(&working, event.source_message_id, witness) {
                    working[index].effects.push(GroupCompanionEffect {
                        reason: GroupCompanionEffectReason::SocialEvent,
                        social_event: Some(event.kind.clone()),
                        emotion_delta: CompanionEmotionDelta::default(),
                        relationship_change: None,
                        signal_changes: CompanionSignalChanges::default(),
                        by_user: false,
                    });
                }
            }
        }

        outcome.applied.push(event.clone());
    }

    let changed_messages: BTreeSet<MessageId> = working
        .iter()
        .zip(checkpoints)
        .filter(|(current, previous)| current != previous)
        .map(|(current, _)| current.message_id)
        .collect();
    let mut by_message: BTreeMap<MessageId, Vec<GroupCompanionCheckpoint>> = BTreeMap::new();
    for checkpoint in &working {
        if changed_messages.contains(&checkpoint.message_id) {
            by_message
                .entry(checkpoint.message_id)
                .or_default()
                .push(checkpoint.clone());
        }
    }
    for message_id in path {
        if let Some(checkpoints) = by_message.remove(message_id) {
            outcome.checkpoints.push((*message_id, checkpoints));
        }
    }
    outcome
}

fn checkpoint_index(
    checkpoints: &[GroupCompanionCheckpoint],
    message_id: MessageId,
    character_id: CharacterId,
) -> Option<usize> {
    checkpoints.iter().position(|checkpoint| {
        checkpoint.message_id == message_id && checkpoint.character_id == character_id
    })
}

fn member_relationship_toward(
    relationships: &[GroupMemberRelationship],
    target_character_id: CharacterId,
) -> Option<RelationshipState> {
    relationships
        .iter()
        .find(|relationship| relationship.target_character_id == target_character_id)
        .map(|relationship| relationship.state.clone())
}

fn upsert_member_relationship(
    relationships: &mut Vec<GroupMemberRelationship>,
    target_character_id: CharacterId,
    state: RelationshipState,
) {
    match relationships.binary_search_by_key(&target_character_id, |relationship| {
        relationship.target_character_id
    }) {
        Ok(index) => relationships[index].state = state,
        Err(index) => relationships.insert(
            index,
            GroupMemberRelationship {
                target_character_id,
                state,
            },
        ),
    }
}

fn apply_relationship_delta(
    state: &RelationshipState,
    delta: &RelationshipDelta,
    baseline: &RelationshipState,
) -> RelationshipState {
    let mut next = state.clone();
    next.closeness = apply_bipolar_delta(
        RelationshipAxis::Closeness,
        state.closeness,
        delta.closeness,
        baseline.closeness,
    );
    next.trust = apply_bipolar_delta(
        RelationshipAxis::Trust,
        state.trust,
        delta.trust,
        baseline.trust,
    );
    next.affection = apply_bipolar_delta(
        RelationshipAxis::Affection,
        state.affection,
        delta.affection,
        baseline.affection,
    );
    next.tension = (state.tension + delta.tension).clamp(0.0, 1.0);
    next.stability = (state.stability + delta.stability).clamp(0.0, 1.0);
    next
}

fn relationship_delta_between(
    before: &RelationshipState,
    after: &RelationshipState,
) -> RelationshipDelta {
    RelationshipDelta {
        closeness: after.closeness - before.closeness,
        trust: after.trust - before.trust,
        affection: after.affection - before.affection,
        tension: after.tension - before.tension,
        stability: after.stability - before.stability,
    }
}

/// The social kinds an older version knew, reduced to what it did to the relationship.
pub(crate) struct OlderSocialCatalog(pub(crate) Vec<OlderSocialKind>);

pub(crate) struct OlderSocialKind {
    pub(crate) kind: String,
    pub(crate) relationship: RelationshipDelta,
    /// Whether members that only watched got an effect of their own.
    pub(crate) witness: bool,
}

impl OlderSocialCatalog {
    fn kind(&self, kind: &str) -> Option<&OlderSocialKind> {
        self.0.iter().find(|known| known.kind == kind)
    }
}

/// What an older classifier rule made of a label for the relationship.
pub(crate) fn older_relationship_delta(label: &str) -> RelationshipDelta {
    let (closeness, trust, affection, tension, stability) = match label {
        "joy" | "caring" | "love" => (0.04, 0.03, 0.05, -0.02, 0.01),
        "anger" | "disgust" => (-0.03, -0.04, -0.02, 0.08, -0.03),
        "sadness" => (-0.01, 0.0, -0.01, 0.02, -0.01),
        _ => (0.0, 0.0, 0.0, 0.0, 0.0),
    };
    RelationshipDelta {
        closeness,
        trust,
        affection,
        tension,
        stability,
    }
}

/// The relationship after a message as an older version calculated it, and the delta it stored for it.
pub(crate) fn older_relationship_turn(
    before: &RelationshipState,
    defaults: &RelationshipDefaults,
    input: &RelationshipDelta,
    now: TimestampMillis,
) -> (RelationshipState, RelationshipDelta) {
    let moved = |axis, value, delta, start| apply_bipolar_delta(axis, value, delta, start);
    let pulled = RelationshipState {
        closeness: moved(
            RelationshipAxis::Closeness,
            before.closeness,
            0.0,
            defaults.closeness,
        ),
        trust: moved(RelationshipAxis::Trust, before.trust, 0.0, defaults.trust),
        affection: moved(
            RelationshipAxis::Affection,
            before.affection,
            0.0,
            defaults.affection,
        ),
        ..before.clone()
    };
    let after = RelationshipState {
        closeness: moved(
            RelationshipAxis::Closeness,
            before.closeness,
            input.closeness,
            defaults.closeness,
        ),
        trust: moved(
            RelationshipAxis::Trust,
            before.trust,
            input.trust,
            defaults.trust,
        ),
        affection: moved(
            RelationshipAxis::Affection,
            before.affection,
            input.affection,
            defaults.affection,
        ),
        tension: (before.tension + input.tension).clamp(0.0, 1.0),
        stability: (before.stability + input.stability).clamp(0.0, 1.0),
        interaction_count: before.interaction_count + 1,
        last_interaction_at: now,
    };
    let delta = relationship_delta_between(&pulled, &after);
    (after, delta)
}

type AcceptedSocialEvent<'a> = (usize, usize, &'a GroupSocialEvent, &'a OlderSocialKind);

/// The events that count, in the order they take effect, and why the others do not.
fn accept_social_events<'a>(
    member_ids: &HashSet<CharacterId>,
    path: &[MessageId],
    audience: &BTreeMap<MessageId, BTreeSet<CharacterId>>,
    already_applied: &BTreeSet<GroupSocialEvent>,
    events: &'a [GroupSocialEvent],
    catalog: &'a OlderSocialCatalog,
) -> (
    Vec<AcceptedSocialEvent<'a>>,
    Vec<(GroupSocialEvent, GroupSocialDropReason)>,
) {
    let path_position: BTreeMap<MessageId, usize> = path
        .iter()
        .enumerate()
        .map(|(position, message_id)| (*message_id, position))
        .collect();

    let mut dropped = Vec::new();
    let mut accepted = Vec::new();
    let mut seen = HashSet::new();
    for (index, event) in events.iter().enumerate() {
        let Some(kind) = catalog.kind(&event.kind) else {
            dropped.push((event.clone(), GroupSocialDropReason::UnknownKind));
            continue;
        };
        if !member_ids.contains(&event.to)
            || event.from.is_some_and(|from| !member_ids.contains(&from))
        {
            dropped.push((event.clone(), GroupSocialDropReason::UnknownMember));
            continue;
        }
        if event.from == Some(event.to) {
            dropped.push((event.clone(), GroupSocialDropReason::SelfTarget));
            continue;
        }
        let Some(position) = path_position.get(&event.source_message_id).copied() else {
            dropped.push((event.clone(), GroupSocialDropReason::NotOnPath));
            continue;
        };
        if !audience
            .get(&event.source_message_id)
            .is_some_and(|members| members.contains(&event.to))
        {
            dropped.push((event.clone(), GroupSocialDropReason::TargetNotPresent));
            continue;
        }
        if already_applied.contains(event) || !seen.insert(event.clone()) {
            dropped.push((event.clone(), GroupSocialDropReason::AlreadyApplied));
            continue;
        }
        accepted.push((position, index, event, kind));
    }
    accepted.sort_by_key(|(position, index, _, _)| (*position, *index));
    (accepted, dropped)
}

fn group_message_audience(
    path: &[MessageId],
    authors: &BTreeMap<MessageId, CharacterId>,
    checkpoints: &[GroupCompanionCheckpoint],
) -> BTreeMap<MessageId, BTreeSet<CharacterId>> {
    group_log_audience(path, authors, checkpoint_marks(checkpoints)).0
}

fn group_audience_away(
    path: &[MessageId],
    authors: &BTreeMap<MessageId, CharacterId>,
    checkpoints: &[GroupCompanionCheckpoint],
) -> BTreeSet<CharacterId> {
    group_log_audience(path, authors, checkpoint_marks(checkpoints)).1
}

fn checkpoint_marks(checkpoints: &[GroupCompanionCheckpoint]) -> Vec<GroupHearingMark> {
    checkpoints
        .iter()
        .flat_map(|checkpoint| {
            let changes = checkpoint
                .effects
                .iter()
                .filter_map(|effect| GroupAudienceChange::of_reason(effect.reason));
            std::iter::once(None)
                .chain(changes.map(Some))
                .map(|change| GroupHearingMark {
                    message_id: checkpoint.message_id,
                    character_id: checkpoint.character_id,
                    ordinal: 0,
                    change,
                })
        })
        .collect()
}

pub(crate) fn load_checkpoints_for_path_in(
    connection: &Connection,
    conversation_id: ConversationId,
    path: &[MessageId],
) -> Result<Vec<GroupCompanionCheckpoint>, Error> {
    let path = serde_json::to_string(&path.iter().map(ToString::to_string).collect::<Vec<_>>())
        .map_err(corrupt)?;
    let rows = {
        let mut statement = connection
            .prepare(
                "SELECT c.message_id, c.character_id, c.source_revision_id,
                        c.source_candidate_id, c.emotional_state_json,
                        c.member_relationships_json, c.created_at,
                        c.persona_relationships_json
                 FROM group_companion_checkpoints c
                 JOIN json_each(?2) p ON p.value = c.message_id
                 WHERE c.conversation_id = ?1
                 ORDER BY p.key, c.character_id",
            )
            .map_err(failure)?;
        statement
            .query_map(params![conversation_id.to_string(), path], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            })
            .map_err(failure)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(failure)?
    };
    load_checkpoints(connection, conversation_id, rows)
}

pub(crate) fn branch_audience_in(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
) -> Result<CheckpointAudience, Error> {
    let mut participants = BTreeMap::new();
    {
        let mut statement = transaction
            .prepare(
                "SELECT id, source_id FROM conversation_participants
                 WHERE conversation_id = ?1 AND role = 'character'
                   AND source_kind = 'character'",
            )
            .map_err(failure)?;
        for row in statement
            .query_map([conversation_id.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(failure)?
        {
            let (participant_id, character_id) = row.map_err(failure)?;
            participants.insert(
                ConversationParticipantId::from_str(&participant_id).map_err(corrupt)?,
                CharacterId::from_str(&character_id).map_err(corrupt)?,
            );
        }
    }
    let rows = {
        let mut statement = transaction
            .prepare(
                "WITH RECURSIVE ancestry(id) AS (
                   SELECT coalesce(head_message_id, fork_message_id)
                   FROM conversation_branches
                   WHERE conversation_id = ?1 AND id = ?2
                     AND coalesce(head_message_id, fork_message_id) IS NOT NULL
                   UNION ALL
                   SELECT m.parent_message_id FROM conversation_messages AS m
                   JOIN ancestry ON m.id = ancestry.id
                   WHERE m.conversation_id = ?1 AND m.parent_message_id IS NOT NULL
                 )
                 SELECT m.id, m.author_participant_id
                 FROM conversation_messages AS m JOIN ancestry ON ancestry.id = m.id
                 WHERE m.conversation_id = ?1 AND m.visibility = 'visible'
                   AND m.role IN ('user', 'assistant')
                 ORDER BY m.timeline_ordinal",
            )
            .map_err(failure)?;
        statement
            .query_map(
                params![conversation_id.to_string(), branch_id.to_string()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .map_err(failure)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(failure)?
    };
    let mut path = Vec::new();
    let mut authors = BTreeMap::new();
    for (message_id, participant_id) in rows {
        let message_id = MessageId::from_str(&message_id).map_err(corrupt)?;
        path.push(message_id);
        let Some(participant_id) = participant_id else {
            continue;
        };
        let participant_id =
            ConversationParticipantId::from_str(&participant_id).map_err(corrupt)?;
        if let Some(character_id) = participants.get(&participant_id) {
            authors.insert(message_id, *character_id);
        }
    }
    let checkpoints = load_checkpoints_for_path_in(transaction, conversation_id, &path)?;
    let audience = group_message_audience(&path, &authors, &checkpoints);
    let away = group_audience_away(&path, &authors, &checkpoints);
    Ok(CheckpointAudience {
        path,
        authors,
        checkpoints,
        audience,
        away,
    })
}

fn audience_effect(reason: GroupCompanionEffectReason, by_user: bool) -> GroupCompanionEffect {
    GroupCompanionEffect {
        reason,
        social_event: None,
        emotion_delta: CompanionEmotionDelta::default(),
        relationship_change: None,
        signal_changes: CompanionSignalChanges::default(),
        by_user,
    }
}

fn is_audience_effect(reason: GroupCompanionEffectReason) -> bool {
    matches!(
        reason,
        GroupCompanionEffectReason::Unheard
            | GroupCompanionEffectReason::LeftAudience
            | GroupCompanionEffectReason::Overheard
            | GroupCompanionEffectReason::JoinedAudience
    )
}

fn default_emotional_state() -> EmotionalState {
    EmotionalState::resting(TimestampMillis::UNIX_EPOCH)
}

pub(crate) fn apply_audience_correction_in(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
    correction: &GroupAudienceCorrection,
    origin: AudienceCorrectionOrigin,
    now: TimestampMillis,
) -> Result<AudienceCorrectionOutcome, Error> {
    let GroupAudienceCorrection {
        message_id,
        character_id,
        heard,
        scope,
    } = *correction;
    let member = transaction
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM conversation_participants
                WHERE conversation_id = ?1 AND role = 'character'
                  AND source_kind = 'character' AND source_id = ?2
             )",
            params![conversation_id.to_string(), character_id.to_string()],
            |row| row.get::<_, bool>(0),
        )
        .map_err(failure)?;
    if !member {
        return Ok(AudienceCorrectionOutcome::Invalid);
    }
    let branch = branch_audience_in(transaction, conversation_id, branch_id)?;
    let Some(position) = branch.path.iter().position(|value| *value == message_id) else {
        return Ok(AudienceCorrectionOutcome::Invalid);
    };
    if branch.authors.get(&message_id) == Some(&character_id) {
        return Ok(AudienceCorrectionOutcome::Invalid);
    }
    let reason = match (heard, scope) {
        (false, AudienceScope::Message) => GroupCompanionEffectReason::Unheard,
        (false, AudienceScope::Onward) => GroupCompanionEffectReason::LeftAudience,
        (true, AudienceScope::Message) => GroupCompanionEffectReason::Overheard,
        (true, AudienceScope::Onward) => GroupCompanionEffectReason::JoinedAudience,
    };
    let checkpoint = branch.checkpoints.iter().find(|checkpoint| {
        checkpoint.message_id == message_id && checkpoint.character_id == character_id
    });
    if origin == AudienceCorrectionOrigin::Model
        && checkpoint.is_some_and(|checkpoint| {
            checkpoint
                .effects
                .iter()
                .any(|effect| is_audience_effect(effect.reason) && effect.by_user)
        })
    {
        return Ok(AudienceCorrectionOutcome::UserSet);
    }
    if checkpoint.is_some_and(|checkpoint| {
        checkpoint
            .effects
            .iter()
            .any(|effect| effect.reason == reason)
    }) {
        return Ok(AudienceCorrectionOutcome::AlreadyApplied);
    }
    let mut working = branch.checkpoints.clone();
    if let Some(checkpoint) = working.iter_mut().find(|checkpoint| {
        checkpoint.message_id == message_id && checkpoint.character_id == character_id
    }) {
        checkpoint
            .effects
            .retain(|effect| !is_audience_effect(effect.reason));
        checkpoint.effects.push(audience_effect(
            reason,
            origin == AudienceCorrectionOrigin::User,
        ));
    } else if heard {
        let prior = branch
            .checkpoints
            .iter()
            .filter(|checkpoint| checkpoint.character_id == character_id)
            .filter_map(|checkpoint| {
                branch
                    .path
                    .iter()
                    .position(|value| *value == checkpoint.message_id)
                    .filter(|prior| *prior < position)
                    .map(|prior| (prior, checkpoint))
            })
            .max_by_key(|(prior, _)| *prior)
            .map(|(_, checkpoint)| checkpoint);
        working.push(GroupCompanionCheckpoint {
            message_id,
            character_id,
            source: load_message_source(transaction, conversation_id, message_id)?,
            emotional_state: prior
                .map(|checkpoint| checkpoint.emotional_state.clone())
                .unwrap_or_else(default_emotional_state),
            member_relationships: prior
                .map(|checkpoint| checkpoint.member_relationships.clone())
                .unwrap_or_default(),
            persona_relationships: prior
                .map(|checkpoint| checkpoint.persona_relationships.clone())
                .unwrap_or_default(),
            effects: vec![audience_effect(
                reason,
                origin == AudienceCorrectionOrigin::User,
            )],
            created_at: now,
        });
    } else {
        return Ok(AudienceCorrectionOutcome::Invalid);
    }
    let audience = group_message_audience(&branch.path, &branch.authors, &working);
    let away = group_audience_away(&branch.path, &branch.authors, &working);
    let previous_heard = branch
        .audience
        .get(&message_id)
        .cloned()
        .unwrap_or_default();
    let next_heard = audience.get(&message_id).cloned().unwrap_or_default();
    if previous_heard == next_heard && branch.away == away {
        return Ok(AudienceCorrectionOutcome::Invalid);
    }
    let updated = working
        .into_iter()
        .filter(|checkpoint| checkpoint.message_id == message_id)
        .collect::<Vec<_>>();
    replace_message_checkpoints_in(transaction, conversation_id, message_id, &updated)?;
    Ok(AudienceCorrectionOutcome::Applied)
}

pub(crate) fn load_message_source(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
) -> Result<GroupCompanionMessageSource, Error> {
    let (revision_id, candidate_id) = tx
        .query_row(
            "SELECT active_revision_id, active_candidate_id
             FROM conversation_messages
             WHERE conversation_id = ?1 AND id = ?2",
            params![conversation_id.to_string(), message_id.to_string()],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .map_err(failure)?;
    Ok(GroupCompanionMessageSource {
        revision_id: revision_id
            .map(|value| MessageRevisionId::from_str(&value))
            .transpose()
            .map_err(corrupt)?,
        candidate_id: candidate_id
            .map(|value| MessageCandidateId::from_str(&value))
            .transpose()
            .map_err(corrupt)?,
    })
}
