//! Migration 0075: the checkpoints and effects of a group chat become rows of the message log.
//!
//! Until now a group kept, beside each message, a full checkpoint per member and a list of
//! effects. This step writes the same history as log rows along the message tree: what a
//! checkpoint held is what the row leaves, what the checkpoint before it held is where the
//! row starts, and the stored effect is its delta. Nothing is calculated by today's rules, so a
//! migrated row carries no input; whatever a checkpoint held beyond its effects is written
//! as a `carry` row. The old tables stay; a later step drops them.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use lettuce_companions::{
    CompanionEmotionDelta, CompanionSignalChanges, CompanionSoulConfig, CompanionTurnEffectSeed,
    EffectSource, EmotionalState, GroupAudienceChange, GroupCompanionCheckpoint,
    GroupCompanionEffectReason, GroupCompanionMemberState, GroupCompanionMessageSource,
    GroupCompanionRelationshipChange, GroupCompanionTarget, GroupHearing, GroupLogEvent,
    GroupLogEventKind, GroupLogRow, RelationshipDelta, RelationshipState, actor_of,
    advance_group_member_state, group_member_runtime_state, group_reply_counterpart,
    initial_group_member_state, initial_group_relationship, replay_stored_turn,
};
use lettuce_types::{CharacterId, ConversationId, MessageId, PersonaId, TimestampMillis};
use rusqlite::{Transaction, params};
use serde::Deserialize;

use crate::DatabaseError;
use crate::companion_chat_state_migration::guarded_step;
use crate::conversation::group_companion_log::{
    ChatTree, branch_end_in, group_log_rows_in, insert_group_log_row_in,
};

/// Stable identity for the migration ledger; bump only on a deliberate change to what this routine produces.
pub(crate) const TAG: &str = "group-companion-message-log-v1";

fn storage(error: impl std::fmt::Debug) -> DatabaseError {
    DatabaseError::DataMigration(format!("{error:?}"))
}

pub(crate) fn run(transaction: &Transaction<'_>) -> Result<(), DatabaseError> {
    let chats: Vec<String> = {
        let mut statement = transaction
            .prepare(
                "SELECT chat.id FROM conversations chat
                  WHERE chat.kind = 'group'
                    AND EXISTS (SELECT 1 FROM group_companion_checkpoints checkpoint
                                 WHERE checkpoint.conversation_id = chat.id)
                    AND NOT EXISTS (SELECT 1 FROM companion_message_effects row
                                     WHERE row.conversation_id = chat.id)
                  ORDER BY chat.id",
            )
            .map_err(storage)?;
        statement
            .query_map([], |row| row.get(0))
            .map_err(storage)?
            .collect::<Result<_, _>>()
            .map_err(storage)?
    };
    let mut configs = Configs::default();
    for chat in chats {
        if !guarded_step(transaction, &chat, "group history", || {
            convert(transaction, &chat, &mut configs)
        })? {
            // Without its history a chat keeps at least where its members stand now.
            guarded_step(transaction, &chat, "last group states", || {
                carry_last_states(transaction, &chat, &mut configs)
            })?;
        }
    }
    Ok(())
}

/// Each member's settings; ones that cannot be read count as the default.
#[derive(Default)]
struct Configs(HashMap<CharacterId, CompanionSoulConfig>);

impl Configs {
    fn get(
        &mut self,
        transaction: &Transaction<'_>,
        character: CharacterId,
    ) -> &CompanionSoulConfig {
        self.0.entry(character).or_insert_with(|| {
            crate::catalog::character_adapter::load_character_details(transaction, character)
                .ok()
                .flatten()
                .and_then(|details| details.character.defaults.companion_soul)
                .unwrap_or_default()
        })
    }
}

/// An effect with only what every version stored; a missing part moved nothing.
#[derive(Deserialize)]
struct StoredEffect {
    reason: GroupCompanionEffectReason,
    social_event: Option<String>,
    #[serde(default)]
    emotion_delta: CompanionEmotionDelta,
    relationship_change: Option<GroupCompanionRelationshipChange>,
    #[serde(default)]
    signal_changes: CompanionSignalChanges,
    #[serde(default)]
    by_user: bool,
}

struct StoredCheckpoint {
    character: CharacterId,
    /// `None` when it cannot be read.
    state: Option<GroupCompanionMemberState>,
    created_at: TimestampMillis,
    effects: Vec<StoredEffect>,
    unreadable_effect: bool,
}

type Checkpoints = HashMap<MessageId, Vec<StoredCheckpoint>>;

fn load_checkpoints(
    transaction: &Transaction<'_>,
    chat: &str,
) -> Result<Checkpoints, DatabaseError> {
    let mut effects: HashMap<(String, String), (Vec<StoredEffect>, bool)> = HashMap::new();
    {
        let mut statement = transaction
            .prepare(
                "SELECT message_id, character_id, effect_json FROM group_companion_effects
                  WHERE conversation_id = ?1 ORDER BY message_id, character_id, ordinal",
            )
            .map_err(storage)?;
        let mut rows = statement.query([chat]).map_err(storage)?;
        while let Some(row) = rows.next().map_err(storage)? {
            let entry = effects
                .entry((row.get(0).map_err(storage)?, row.get(1).map_err(storage)?))
                .or_default();
            match serde_json::from_str(&row.get::<_, String>(2).map_err(storage)?) {
                Ok(effect) => entry.0.push(effect),
                Err(error) => {
                    tracing::warn!(
                        chat,
                        ?error,
                        "a group effect cannot be read; its member keeps the stored state"
                    );
                    entry.1 = true;
                }
            }
        }
    }
    let mut statement = transaction
        .prepare(
            "SELECT message_id, character_id, created_at, emotional_state_json,
                    member_relationships_json, persona_relationships_json
               FROM group_companion_checkpoints
              WHERE conversation_id = ?1 ORDER BY message_id, character_id",
        )
        .map_err(storage)?;
    let mut rows = statement.query([chat]).map_err(storage)?;
    let mut checkpoints = Checkpoints::new();
    while let Some(row) = rows.next().map_err(storage)? {
        let key: (String, String) = (row.get(0).map_err(storage)?, row.get(1).map_err(storage)?);
        let text = |index| row.get::<_, String>(index).map_err(storage);
        let (message_id, character_id) = (
            key.0.parse().map_err(storage)?,
            key.1.parse().map_err(storage)?,
        );
        let created_at = TimestampMillis::new(row.get(2).map_err(storage)?);
        let state = read_state(
            message_id,
            character_id,
            created_at,
            &text(3)?,
            &text(4)?,
            &text(5)?,
        );
        if state.is_none() {
            tracing::warn!(
                chat,
                message = key.0,
                character = key.1,
                "a group checkpoint cannot be read"
            );
        }
        let (effects, unreadable_effect) = effects.remove(&key).unwrap_or_default();
        checkpoints
            .entry(message_id)
            .or_default()
            .push(StoredCheckpoint {
                character: character_id,
                state,
                created_at,
                effects,
                unreadable_effect,
            });
    }
    Ok(checkpoints)
}

fn read_state(
    message_id: MessageId,
    character_id: CharacterId,
    created_at: TimestampMillis,
    emotional: &str,
    members: &str,
    personas: &str,
) -> Option<GroupCompanionMemberState> {
    let checkpoint = GroupCompanionCheckpoint {
        message_id,
        character_id,
        source: GroupCompanionMessageSource {
            revision_id: None,
            candidate_id: None,
        },
        emotional_state: serde_json::from_str::<EmotionalState>(emotional).ok()?,
        member_relationships: serde_json::from_str(members).ok()?,
        persona_relationships: serde_json::from_str(personas).ok()?,
        effects: Vec::new(),
        created_at,
    };
    checkpoint.validate().ok()?;
    Some(checkpoint.into())
}

/// Whom a relationship is about: a member, or one of the user's personas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Member(CharacterId),
    Persona(Option<PersonaId>),
}

impl Target {
    fn parts(self, persona: Option<PersonaId>) -> (Option<CharacterId>, Option<PersonaId>) {
        match self {
            Self::Member(character) => (Some(character), persona),
            Self::Persona(persona) => (None, persona),
        }
    }

    fn of(counterpart: Option<CharacterId>, persona: Option<PersonaId>) -> Self {
        counterpart.map_or(Self::Persona(persona), Self::Member)
    }
}

fn relationships(state: &GroupCompanionMemberState) -> Vec<(Target, &RelationshipState)> {
    state
        .persona_relationships
        .iter()
        .map(|entry| (Target::Persona(entry.persona_id), &entry.state))
        .chain(
            state
                .member_relationships
                .iter()
                .map(|entry| (Target::Member(entry.target_character_id), &entry.state)),
        )
        .collect()
}

fn relationship(state: &GroupCompanionMemberState, target: Target) -> Option<&RelationshipState> {
    relationships(state)
        .into_iter()
        .find(|(entry, _)| *entry == target)
        .map(|(_, relationship)| relationship)
}

/// What the messages above one message left behind.
#[derive(Clone, Default)]
struct Walk {
    states: BTreeMap<CharacterId, GroupCompanionMemberState>,
    persona: Option<Option<PersonaId>>,
    away: BTreeSet<CharacterId>,
    /// The newest author, and the newest one other than that.
    authors: Vec<Option<CharacterId>>,
    started: bool,
}

struct Chat {
    id: ConversationId,
    persona: Option<PersonaId>,
    enabled: Vec<CharacterId>,
    tree: ChatTree,
    checkpoints: Checkpoints,
}

fn load_chat(transaction: &Transaction<'_>, chat: &str) -> Result<Chat, DatabaseError> {
    let id: ConversationId = chat.parse().map_err(storage)?;
    let enabled = {
        let mut statement = transaction
            .prepare(
                "SELECT member.source_id FROM conversation_participants member
                   JOIN characters character ON character.id = member.source_id
                  WHERE member.conversation_id = ?1 AND member.role = 'character'
                    AND member.source_kind = 'character' AND member.enabled = 1
                  ORDER BY member.ordinal",
            )
            .map_err(storage)?;
        statement
            .query_map([chat], |row| row.get::<_, String>(0))
            .map_err(storage)?
            .map(|id| id.map_err(storage)?.parse().map_err(storage))
            .collect::<Result<_, _>>()?
    };
    Ok(Chat {
        id,
        persona: crate::group_companion_chat_state_migration::chat_persona_in(transaction, chat)?,
        enabled,
        tree: ChatTree::load_in(transaction, id).map_err(storage)?,
        checkpoints: load_checkpoints(transaction, chat)?,
    })
}

fn convert(
    transaction: &Transaction<'_>,
    chat: &str,
    configs: &mut Configs,
) -> Result<(), DatabaseError> {
    let chat = load_chat(transaction, chat)?;
    // Every message with a checkpoint at it or after it; what is left over was never calculated.
    let mut calculated: HashSet<MessageId> = HashSet::new();
    for message in chat.checkpoints.keys() {
        let mut next = Some(*message);
        while let Some(id) = next.filter(|id| calculated.insert(*id)) {
            next = chat
                .tree
                .messages
                .get(&id)
                .and_then(|message| message.parent);
        }
    }
    each_message(&chat.tree, Walk::default(), |id, walk| {
        let message = &chat.tree.messages[&id];
        if message.deleted {
            return Ok(());
        }
        let rows = match chat.checkpoints.get(&id) {
            Some(checkpoints) => {
                walk.started = true;
                message_rows(transaction, &chat, configs, id, checkpoints, walk)
            }
            None if message.spoken && walk.started && !calculated.contains(&id) => {
                uncalculated_rows(transaction, &chat, configs, id, walk)?
            }
            None => Vec::new(),
        };
        for row in &rows {
            insert_group_log_row_in(transaction, chat.id, row).map_err(storage)?;
        }
        if message.spoken {
            if let Some(author) = message.author {
                walk.away.remove(&author);
            }
            walk.authors.retain(|author| *author != message.author);
            walk.authors.insert(0, message.author);
            walk.authors.truncate(2);
        }
        Ok(())
    })?;
    check(transaction, &chat, configs)
}

/// Visits the message tree from its roots, each branch with what the messages above it left.
fn each_message<S: Clone>(
    tree: &ChatTree,
    start: S,
    mut visit: impl FnMut(MessageId, &mut S) -> Result<(), DatabaseError>,
) -> Result<(), DatabaseError> {
    let mut open: Vec<(MessageId, S)> = tree
        .roots
        .iter()
        .map(|root| (*root, start.clone()))
        .collect();
    while let Some((id, mut state)) = open.pop() {
        visit(id, &mut state)?;
        let mut children = tree
            .children
            .get(&id)
            .into_iter()
            .flatten()
            .copied()
            .peekable();
        while let Some(child) = children.next() {
            if children.peek().is_none() {
                open.push((child, state));
                break;
            }
            open.push((child, state.clone()));
        }
    }
    Ok(())
}

/// The new reader must give what every readable checkpoint held; the rows are read back as they were stored.
fn check(
    transaction: &Transaction<'_>,
    chat: &Chat,
    configs: &mut Configs,
) -> Result<(), DatabaseError> {
    let messages: Vec<MessageId> = chat.tree.messages.keys().copied().collect();
    let mut rows: HashMap<MessageId, Vec<GroupLogRow>> = HashMap::new();
    for row in group_log_rows_in(transaction, chat.id, &messages).map_err(storage)? {
        rows.entry(row.message_id).or_default().push(row);
    }
    let start: HashMap<CharacterId, GroupCompanionMemberState> = HashMap::new();
    each_message(&chat.tree, start, |id, states| {
        if chat.tree.messages[&id].deleted {
            return Ok(());
        }
        for row in rows.get(&id).into_iter().flatten() {
            let state = states.entry(row.character_id).or_insert_with(|| {
                initial_group_member_state(configs.get(transaction, row.character_id))
            });
            advance_group_member_state(state, row);
        }
        for checkpoint in chat.checkpoints.get(&id).into_iter().flatten() {
            let Some(expected) = &checkpoint.state else {
                continue;
            };
            let config = configs.get(transaction, checkpoint.character);
            let same = states
                .get(&checkpoint.character)
                .is_some_and(|state| same_state(state, expected, config));
            if !same {
                return Err(storage(format!(
                    "the log does not give the state member {} had at message {id}",
                    checkpoint.character
                )));
            }
        }
        Ok(())
    })
}

/// Equal in value; a relationship that is not listed stands at the baseline.
fn same_state(
    left: &GroupCompanionMemberState,
    right: &GroupCompanionMemberState,
    config: &CompanionSoulConfig,
) -> bool {
    let baseline = initial_group_relationship(config);
    left.emotional_state == right.emotional_state
        && relationships(left)
            .into_iter()
            .chain(relationships(right))
            .all(|(target, _)| {
                relationship(left, target).unwrap_or(&baseline)
                    == relationship(right, target).unwrap_or(&baseline)
            })
}

/// The stored effect as a delta; one out of range moved the state all the same, so only its record is dropped.
fn draft_of(
    effect: Option<&StoredEffect>,
    row_moves_relationship: bool,
    actor: lettuce_companions::EffectActor,
) -> CompanionTurnEffectSeed {
    let empty = CompanionTurnEffectSeed {
        actor,
        ..CompanionTurnEffectSeed::default()
    };
    let Some(effect) = effect else { return empty };
    let draft = CompanionTurnEffectSeed {
        relationship_delta: effect
            .relationship_change
            .as_ref()
            .filter(|_| row_moves_relationship)
            .map_or_else(RelationshipDelta::default, |change| change.delta.clone()),
        emotion_delta: effect.emotion_delta,
        signal_changes: effect.signal_changes.clone(),
        ..empty.clone()
    };
    if draft.validate().is_ok() {
        draft
    } else {
        empty
    }
}

struct RowPlace {
    message_id: MessageId,
    author: Option<CharacterId>,
    character: CharacterId,
    persona: Option<PersonaId>,
    at: TimestampMillis,
}

impl RowPlace {
    /// A row that leaves the state as it stands.
    #[expect(clippy::too_many_arguments, reason = "the columns of one log row")]
    fn row(
        &self,
        state: &GroupCompanionMemberState,
        config: &CompanionSoulConfig,
        target: Target,
        kind: GroupLogEventKind,
        relationship: bool,
        source: EffectSource,
        ordinal: usize,
    ) -> GroupLogRow {
        let (counterpart, persona_id) = target.parts(self.persona);
        let stands = group_member_runtime_state(state, counterpart, persona_id, config);
        let actor = actor_of(self.author, self.character);
        GroupLogRow {
            message_id: self.message_id,
            character_id: self.character,
            persona_id,
            actor,
            counterpart,
            source,
            ordinal: u32::try_from(ordinal).unwrap_or(u32::MAX),
            run_id: None,
            event: GroupLogEvent::new(kind, relationship),
            pre_state: stands.clone(),
            draft: draft_of(None, false, actor),
            calculated_state: stands,
            created_at: self.at,
            updated_at: self.at,
        }
    }
}

fn set_emotions(row: &mut GroupLogRow, emotional: &EmotionalState) {
    row.calculated_state.emotional_state = emotional.clone();
    row.calculated_state.active_signals = Vec::new();
    row.calculated_state.updated_at = emotional.updated_at;
}

/// The rows of one message that has checkpoints.
fn message_rows(
    transaction: &Transaction<'_>,
    chat: &Chat,
    configs: &mut Configs,
    message_id: MessageId,
    checkpoints: &[StoredCheckpoint],
    walk: &mut Walk,
) -> Vec<GroupLogRow> {
    let author = chat.tree.messages[&message_id].author;
    let turn_of = |checkpoint: &'_ StoredCheckpoint| {
        checkpoint.effects.iter().position(|effect| {
            matches!(
                effect.reason,
                GroupCompanionEffectReason::Witnessed | GroupCompanionEffectReason::Addressed
            )
        })
    };
    let addressed: Vec<CharacterId> = checkpoints
        .iter()
        .filter(|checkpoint| {
            turn_of(checkpoint).is_some_and(|index| {
                checkpoint.effects[index].reason == GroupCompanionEffectReason::Addressed
            })
        })
        .map(|checkpoint| checkpoint.character)
        .collect();
    let present: Vec<CharacterId> = checkpoints
        .iter()
        .map(|checkpoint| checkpoint.character)
        .collect();
    if author.is_none() {
        let spoken_as = checkpoints.iter().find_map(|checkpoint| {
            match &checkpoint.effects[turn_of(checkpoint)?].relationship_change {
                Some(GroupCompanionRelationshipChange {
                    target: GroupCompanionTarget::Persona { persona_id },
                    ..
                }) => Some(*persona_id),
                _ => None,
            }
        });
        if spoken_as.is_some() {
            walk.persona = spoken_as;
        }
    }
    let persona = walk.persona.unwrap_or(chat.persona);
    let mut rows = Vec::new();
    for checkpoint in checkpoints {
        let character = checkpoint.character;
        let config = configs.get(transaction, character);
        let state = walk
            .states
            .entry(character)
            .or_insert_with(|| initial_group_member_state(config));
        // An unreadable checkpoint leaves the member where it stood.
        let stored = checkpoint.state.clone().unwrap_or_else(|| state.clone());
        let place = RowPlace {
            message_id,
            author,
            character,
            persona,
            at: checkpoint.created_at,
        };
        let mut push = |state: &mut GroupCompanionMemberState, row: GroupLogRow| {
            advance_group_member_state(state, &row);
            rows.push(row);
        };
        let changes: Vec<(GroupAudienceChange, bool)> = checkpoint
            .effects
            .iter()
            .filter_map(|effect| {
                Some((
                    GroupAudienceChange::of_reason(effect.reason)?,
                    effect.by_user,
                ))
            })
            .collect();
        // A social event was stored without its persona; 0070 gave it to the persona of the chat.
        let socials: Vec<(&StoredEffect, Option<Target>)> = checkpoint
            .effects
            .iter()
            .filter(|effect| effect.reason == GroupCompanionEffectReason::SocialEvent)
            .map(|effect| {
                let target =
                    effect
                        .relationship_change
                        .as_ref()
                        .map(|change| match change.target {
                            GroupCompanionTarget::Persona { persona_id } => {
                                Target::Persona(persona_id.or(chat.persona))
                            }
                            GroupCompanionTarget::Character { character_id } => {
                                Target::Member(character_id)
                            }
                        });
                (
                    effect,
                    target.filter(|target| *target != Target::Member(character)),
                )
            })
            .collect();
        let by_event = |target: Target| socials.iter().any(|(_, moved)| *moved == Some(target));

        let spoke = author == Some(character);
        let turn = turn_of(checkpoint).map(|index| &checkpoint.effects[index]);
        // A correction gave a member that was not there a checkpoint of its own; that is no turn.
        if spoke || turn.is_some() || checkpoint.unreadable_effect || changes.is_empty() {
            let counterpart = if spoke {
                group_reply_counterpart(
                    character,
                    &addressed,
                    false,
                    &present,
                    walk.authors.iter().copied(),
                )
            } else {
                author
            };
            let target = Target::of(counterpart, persona);
            let hearing = match turn {
                _ if spoke => GroupHearing::Spoke,
                Some(effect) if effect.reason == GroupCompanionEffectReason::Addressed => {
                    GroupHearing::Addressed
                }
                _ => GroupHearing::Witnessed,
            };
            let own = relationship(&stored, target).filter(|_| hearing == GroupHearing::Addressed);
            let mut row = place.row(
                state,
                config,
                target,
                GroupLogEventKind::Message { hearing },
                own.is_some(),
                EffectSource::Turn,
                0,
            );
            row.draft = draft_of(turn.filter(|_| !spoke), own.is_some(), row.actor);
            if let Some(own) = own {
                row.calculated_state.relationship_state = if by_event(target) {
                    replay_stored_turn(
                        &row.pre_state,
                        &config.relationship_defaults,
                        &row.draft,
                        stored.emotional_state.updated_at,
                    )
                    .relationship_state
                } else {
                    own.clone()
                };
            }
            set_emotions(&mut row, &stored.emotional_state);
            push(state, row);
        }

        let baseline = initial_group_relationship(config);
        let mut carried: Vec<(Target, RelationshipState)> = relationships(&stored)
            .into_iter()
            .filter(|(target, held)| relationship(state, *target) != Some(*held))
            .map(|(target, held)| (target, held.clone()))
            .collect();
        for (target, held) in relationships(state) {
            if relationship(&stored, target).is_none() && *held != baseline {
                carried.push((target, baseline.clone()));
            }
        }
        carried.retain(|(target, _)| !by_event(*target));
        let carry = |state: &GroupCompanionMemberState, target, moves, ordinal| {
            let mut row = place.row(
                state,
                config,
                target,
                GroupLogEventKind::Carry,
                moves,
                EffectSource::Carry,
                ordinal,
            );
            set_emotions(&mut row, &stored.emotional_state);
            row
        };
        if carried.is_empty() && state.emotional_state != stored.emotional_state {
            let target = Target::of(author.filter(|_| !spoke), persona);
            let row = carry(state, target, false, 0);
            push(state, row);
        }
        for (ordinal, (target, held)) in carried.into_iter().enumerate() {
            let mut row = carry(state, target, true, ordinal);
            row.calculated_state.relationship_state = held;
            push(state, row);
        }

        for (ordinal, (effect, moved)) in socials.iter().enumerate() {
            let own = moved.and_then(|target| relationship(&stored, target));
            let mut row = place.row(
                state,
                config,
                moved.unwrap_or(Target::of(author.filter(|_| !spoke), persona)),
                GroupLogEventKind::Social {
                    event: effect.social_event.clone().unwrap_or_default(),
                    witness: moved.is_none(),
                },
                own.is_some(),
                EffectSource::Social,
                ordinal,
            );
            row.draft = draft_of(Some(effect), own.is_some(), row.actor);
            if let Some(own) = own {
                let last = socials[ordinal + 1..]
                    .iter()
                    .all(|(_, later)| later != moved);
                row.calculated_state.relationship_state = if last {
                    own.clone()
                } else {
                    moved_by(
                        &row.pre_state.relationship_state,
                        &row.draft.relationship_delta,
                    )
                };
            }
            push(state, row);
        }

        for (ordinal, (change, by_user)) in changes.into_iter().enumerate() {
            match change {
                GroupAudienceChange::LeftAudience if !spoke => {
                    walk.away.insert(character);
                }
                GroupAudienceChange::JoinedAudience => {
                    walk.away.remove(&character);
                }
                _ => {}
            }
            let row = place.row(
                state,
                config,
                Target::of(author.filter(|_| !spoke), persona),
                GroupLogEventKind::Audience { change, by_user },
                false,
                EffectSource::Audience,
                ordinal,
            );
            push(state, row);
        }
    }
    rows
}

fn moved_by(state: &RelationshipState, delta: &RelationshipDelta) -> RelationshipState {
    RelationshipState {
        closeness: (state.closeness + delta.closeness).clamp(-1.0, 1.0),
        trust: (state.trust + delta.trust).clamp(-1.0, 1.0),
        affection: (state.affection + delta.affection).clamp(-1.0, 1.0),
        tension: (state.tension + delta.tension).clamp(0.0, 1.0),
        stability: (state.stability + delta.stability).clamp(0.0, 1.0),
        ..state.clone()
    }
}

/// The last answer was only ever calculated with the next message. It moves nothing, but its hearers are noted.
fn uncalculated_rows(
    transaction: &Transaction<'_>,
    chat: &Chat,
    configs: &mut Configs,
    message_id: MessageId,
    walk: &mut Walk,
) -> Result<Vec<GroupLogRow>, DatabaseError> {
    let message = &chat.tree.messages[&message_id];
    let persona = walk.persona.unwrap_or(chat.persona);
    let mut members: Vec<CharacterId> = chat
        .enabled
        .iter()
        .copied()
        .filter(|member| !walk.away.contains(member) || message.author == Some(*member))
        .collect();
    if let Some(author) = message.author
        && !members.contains(&author)
    {
        let exists: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM characters WHERE id = ?1)",
                params![author.to_string()],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if exists {
            members.push(author);
        }
    }
    Ok(members
        .into_iter()
        .map(|character| {
            let config = configs.get(transaction, character);
            let state = walk
                .states
                .entry(character)
                .or_insert_with(|| initial_group_member_state(config));
            let spoke = message.author == Some(character);
            let counterpart = if spoke {
                group_reply_counterpart(character, &[], false, &[], walk.authors.iter().copied())
            } else {
                message.author
            };
            let place = RowPlace {
                message_id,
                author: message.author,
                character,
                persona,
                at: TimestampMillis::new(message.created_at),
            };
            let hearing = if spoke {
                GroupHearing::Spoke
            } else {
                GroupHearing::Witnessed
            };
            place.row(
                state,
                config,
                Target::of(counterpart, persona),
                GroupLogEventKind::Message { hearing },
                false,
                EffectSource::Turn,
                0,
            )
        })
        .collect())
}

/// The newest readable checkpoint of each member on each living branch, as `carry` rows.
fn carry_last_states(
    transaction: &Transaction<'_>,
    chat: &str,
    configs: &mut Configs,
) -> Result<(), DatabaseError> {
    let chat = load_chat(transaction, chat)?;
    let branches: Vec<String> = {
        let mut statement = transaction
            .prepare(
                "SELECT id FROM conversation_branches
                  WHERE conversation_id = ?1 AND status <> 'tombstoned' ORDER BY id",
            )
            .map_err(storage)?;
        statement
            .query_map([chat.id.to_string()], |row| row.get(0))
            .map_err(storage)?
            .collect::<Result<_, _>>()
            .map_err(storage)?
    };
    let mut newest: BTreeSet<(MessageId, CharacterId)> = BTreeSet::new();
    for branch in branches {
        let end = branch_end_in(transaction, chat.id, branch.parse().map_err(storage)?)
            .map_err(storage)?;
        let mut found: HashSet<CharacterId> = HashSet::new();
        for message in chat.tree.path_to(end).into_iter().rev() {
            for checkpoint in chat.checkpoints.get(&message).into_iter().flatten() {
                if checkpoint.state.is_some() && found.insert(checkpoint.character) {
                    newest.insert((message, checkpoint.character));
                }
            }
        }
    }
    for (message_id, character) in newest {
        let checkpoint = chat.checkpoints[&message_id]
            .iter()
            .find(|checkpoint| checkpoint.character == character);
        let Some((checkpoint, stored)) =
            checkpoint.and_then(|checkpoint| Some((checkpoint, checkpoint.state.as_ref()?)))
        else {
            continue;
        };
        let config = configs.get(transaction, character);
        let mut state = initial_group_member_state(config);
        let place = RowPlace {
            message_id,
            author: chat.tree.messages[&message_id].author,
            character,
            persona: chat.persona,
            at: checkpoint.created_at,
        };
        let mut held: Vec<(Target, Option<RelationshipState>)> = relationships(stored)
            .into_iter()
            .map(|(target, held)| (target, Some(held.clone())))
            .collect();
        if held.is_empty() {
            held.push((Target::Persona(chat.persona), None));
        }
        for (ordinal, (target, held)) in held.into_iter().enumerate() {
            let mut row = place.row(
                &state,
                config,
                target,
                GroupLogEventKind::Carry,
                held.is_some(),
                EffectSource::Carry,
                ordinal,
            );
            set_emotions(&mut row, &stored.emotional_state);
            if let Some(held) = held {
                row.calculated_state.relationship_state = held;
            }
            advance_group_member_state(&mut state, &row);
            insert_group_log_row_in(transaction, chat.id, &row).map_err(storage)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use lettuce_companions::{
        AudienceCorrectionOrigin, GroupAudienceCorrection, GroupCompanionMember,
        GroupCompanionRepository, GroupSocialEvent,
    };
    use lettuce_memory::AudienceScope;
    use lettuce_types::ConversationBranchId;

    use super::*;
    use crate::Database;
    use crate::conversation::group_companion_log::group_log_audience_in;
    #[cfg(any())]
    use crate::conversation::group_companion_log::{
        add_group_log_rows_in, remove_group_run_rows_in,
    };
    use crate::conversation::group_companion_older::{
        GroupCompanionAuthor, GroupCompanionEvent, OlderGroupReads, OlderSocialCatalog,
        OlderSocialKind, apply_audience_correction_in, apply_group_social_events,
        branch_audience_in, older_relationship_delta,
    };
    use crate::group_companion_chat_state_migration::tests::{
        Chat as StoredChat, companion, stored_group_event, warm_config,
    };
    use crate::group_companion_checkpoints::replace_message_checkpoints_in;

    fn catalog() -> OlderSocialCatalog {
        OlderSocialCatalog(vec![OlderSocialKind {
            kind: "apology".into(),
            relationship: RelationshipDelta {
                closeness: 0.06,
                trust: 0.1,
                affection: 0.05,
                tension: -0.1,
                stability: 0.05,
            },
            witness: true,
        }])
    }

    /// A group chat an older version wrote: every step reads and writes the checkpoint tables as it did.
    struct Older<'a> {
        database: &'a Database,
        chat: StoredChat<'a>,
        members: Vec<(CharacterId, CompanionSoulConfig)>,
        persona: Option<PersonaId>,
        clock: Cell<i64>,
    }

    impl<'a> Older<'a> {
        fn new(database: &'a Database, names: &[&str], persona: Option<PersonaId>) -> Self {
            let members: Vec<_> = names
                .iter()
                .map(|name| (companion(database, name, warm_config()), warm_config()))
                .collect();
            let ids: Vec<_> = members.iter().map(|(id, _)| *id).collect();
            let chat = StoredChat::new(database, &ids, persona, None);
            Self {
                database,
                chat,
                members,
                persona,
                clock: Cell::new(0),
            }
        }

        /// The same in a chat a backup can export.
        fn launched(database: &'a Database, names: &[&str]) -> Self {
            let members: Vec<_> = names
                .iter()
                .map(|name| (companion(database, name, warm_config()), warm_config()))
                .collect();
            let ids: Vec<_> = members.iter().map(|(id, _)| *id).collect();
            let chat = StoredChat::launched(database, &ids);
            Self {
                database,
                chat,
                members,
                persona: None,
                clock: Cell::new(0),
            }
        }

        fn write<T>(&self, work: impl FnOnce(&Transaction<'_>) -> T) -> T {
            let mut connection = self.database.connection().expect("connection");
            let tx = connection.transaction().expect("transaction");
            let result = work(&tx);
            tx.commit().expect("commit");
            result
        }

        fn path(&self, end: Option<MessageId>) -> Vec<MessageId> {
            self.write(|tx| {
                ChatTree::load_in(tx, self.chat.conversation)
                    .expect("tree")
                    .path_to(end)
            })
        }

        fn say(
            &self,
            branch: ConversationBranchId,
            parent: Option<MessageId>,
            author: GroupCompanionAuthor,
            present: &[CharacterId],
            addressed: &[CharacterId],
            label: &str,
        ) -> MessageId {
            self.clock.set(self.clock.get() + 900_000);
            let now = self.clock.get();
            let speaker = match author {
                GroupCompanionAuthor::Member { character_id } => Some(character_id),
                GroupCompanionAuthor::Persona { .. } => None,
            };
            let message = self.chat.message(branch, parent, speaker, now);
            let mut states = self
                .database
                .latest_checkpoints(self.chat.conversation, &self.path(parent))
                .expect("latest")
                .into_iter()
                .map(|checkpoint| (checkpoint.character_id, checkpoint.into()))
                .collect();
            let members: Vec<_> = self
                .members
                .iter()
                .map(|(character_id, config)| GroupCompanionMember {
                    character_id: *character_id,
                    config,
                })
                .collect();
            let checkpoints = stored_group_event(
                &members,
                &mut states,
                &GroupCompanionEvent {
                    message_id: message,
                    source: GroupCompanionMessageSource {
                        revision_id: None,
                        candidate_id: None,
                    },
                    author,
                    present: present.to_vec(),
                    addressed: addressed.to_vec(),
                    relationship_delta: older_relationship_delta(label),
                    at: TimestampMillis::new(now),
                },
            );
            self.write(|tx| {
                replace_message_checkpoints_in(tx, self.chat.conversation, message, &checkpoints)
                    .expect("checkpoints");
            });
            message
        }

        fn social(
            &self,
            end: MessageId,
            from: Option<CharacterId>,
            to: CharacterId,
            source: MessageId,
        ) {
            let path = self.path(Some(end));
            let checkpoints = self
                .database
                .checkpoints_for_path(self.chat.conversation, &path)
                .expect("checkpoints");
            let members: Vec<_> = self
                .members
                .iter()
                .map(|(character_id, config)| GroupCompanionMember {
                    character_id: *character_id,
                    config,
                })
                .collect();
            let mut audience: BTreeMap<MessageId, BTreeSet<CharacterId>> = BTreeMap::new();
            for checkpoint in &checkpoints {
                audience
                    .entry(checkpoint.message_id)
                    .or_default()
                    .insert(checkpoint.character_id);
            }
            let outcome = apply_group_social_events(
                &members,
                &path,
                &checkpoints,
                &audience,
                self.persona,
                &BTreeSet::new(),
                &[GroupSocialEvent {
                    kind: "apology".into(),
                    from,
                    to,
                    source_message_id: source,
                }],
                &catalog(),
            );
            assert_eq!(outcome.applied.len(), 1);
            self.write(|tx| {
                for (message, checkpoints) in &outcome.checkpoints {
                    replace_message_checkpoints_in(
                        tx,
                        self.chat.conversation,
                        *message,
                        checkpoints,
                    )
                    .expect("checkpoints");
                }
            });
        }

        fn correct(
            &self,
            branch: ConversationBranchId,
            message_id: MessageId,
            character_id: CharacterId,
            heard: bool,
            scope: AudienceScope,
        ) {
            let outcome = self.write(|tx| {
                apply_audience_correction_in(
                    tx,
                    self.chat.conversation,
                    branch,
                    &GroupAudienceCorrection {
                        character_id,
                        message_id,
                        heard,
                        scope,
                    },
                    AudienceCorrectionOrigin::User,
                    TimestampMillis::new(self.clock.get()),
                )
                .expect("correction")
            });
            assert_eq!(outcome, crate::AudienceCorrectionOutcome::Applied);
        }

        fn checkpoints(&self) -> Vec<GroupCompanionCheckpoint> {
            let messages: Vec<MessageId> = self.write(|tx| {
                ChatTree::load_in(tx, self.chat.conversation)
                    .expect("tree")
                    .messages
                    .into_iter()
                    .filter(|(_, message)| !message.deleted)
                    .map(|(id, _)| id)
                    .collect()
            });
            self.database
                .checkpoints_for_path(self.chat.conversation, &messages)
                .expect("checkpoints")
        }

        fn assert_reads_the_same(&self) {
            self.assert_reads_the_same_in(self.database, |_| false);
        }

        fn assert_reads_the_same_in(
            &self,
            database: &Database,
            lost: impl Fn(&GroupCompanionCheckpoint) -> bool,
        ) {
            let checkpoints = self.checkpoints();
            assert!(!checkpoints.is_empty());
            for checkpoint in checkpoints
                .into_iter()
                .filter(|checkpoint| !lost(checkpoint))
            {
                let state = database
                    .group_member_states_at(self.chat.conversation, checkpoint.message_id)
                    .expect("states")
                    .remove(&checkpoint.character_id)
                    .expect("member");
                let config = &self
                    .members
                    .iter()
                    .find(|(id, _)| *id == checkpoint.character_id)
                    .expect("member")
                    .1;
                let (message, expected) = (checkpoint.message_id, checkpoint.into());
                assert!(
                    same_state(&state, &expected, config),
                    "{message}: {state:#?} against {expected:#?}"
                );
            }
        }
    }

    const USER: GroupCompanionAuthor = GroupCompanionAuthor::Persona { persona_id: None };

    fn log(database: &Database) -> Vec<String> {
        let connection = database.connection().expect("connection");
        let mut statement = connection
            .prepare(
                "SELECT json_array(id, message_id, character_id, persona_key, actor, counterpart_character_id,
                                   source, ordinal, event_json, pre_state_json, draft_json,
                                   calculated_state_json, created_at, updated_at)
                   FROM companion_message_effects ORDER BY id",
            )
            .expect("statement");
        statement
            .query_map([], |row| row.get(0))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("texts")
    }

    fn migrate(database: &Database) {
        database
            .apply_migrations_before(76)
            .expect("the start is never blocked");
        let written = log(database);
        let mut connection = database.connection().expect("connection");
        let tx = connection.transaction().expect("transaction");
        run(&tx).expect("second run");
        tx.commit().expect("commit");
        drop(connection);
        assert_eq!(log(database), written);
        assert_foreign_keys_hold(database);
    }

    /// Migration 0076 drops the old tables and leaves what is in the log as it is.
    fn retire(database: &Database) {
        database
            .apply_remaining_migrations()
            .expect("the start is never blocked");
        let left: i64 = database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT count(*) FROM (SELECT name, tbl_name FROM sqlite_master
                                        UNION ALL SELECT name, tbl_name FROM sqlite_temp_master)
                  WHERE tbl_name IN ('group_companion_checkpoints', 'group_companion_effects')",
                [],
                |row| row.get(0),
            )
            .expect("schema");
        assert_eq!(left, 0);
        assert_foreign_keys_hold(database);
    }

    fn assert_foreign_keys_hold(database: &Database) {
        let connection = database.connection().expect("connection");
        let broken: i64 = connection
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })
            .expect("foreign keys");
        assert_eq!(broken, 0);
    }

    #[test]
    fn the_log_gives_the_state_of_every_checkpoint_and_who_heard_what() {
        let database = Database::open_in_memory_before_migration(75).expect("database");
        let persona = Some(PersonaId::new());
        let first = GroupCompanionAuthor::Persona {
            persona_id: persona,
        };
        let second = GroupCompanionAuthor::Persona {
            persona_id: Some(PersonaId::new()),
        };
        let older = Older::new(&database, &["Ada", "Bea", "Cas"], persona);
        let [ada, bea, cas] = [0, 1, 2].map(|index| older.members[index].0);
        let by = |character_id| GroupCompanionAuthor::Member { character_id };
        let root = older.chat.root;
        let all = [ada, bea, cas];
        // Cas is corrected into the first message although it has no state yet.
        let m1 = older.say(root, None, first, &[ada, bea], &[ada, bea], "anger");
        older.correct(root, m1, cas, true, AudienceScope::Message);
        let m2 = older.say(root, Some(m1), by(ada), &all, &[bea], "annoyance");
        let m3 = older.say(root, Some(m2), second, &all, &[ada, cas], "love");
        let deleted = older.say(root, Some(m3), by(bea), &all, &[ada], "disgust");
        // Who leaves keeps its place but gets no checkpoint any more.
        let m4 = older.say(root, Some(deleted), first, &[ada, bea], &[ada], "sadness");
        let branch = older.chat.fork(m3);
        let s1 = older.say(branch, Some(m3), by(cas), &all, &[ada], "caring");
        older.correct(branch, s1, bea, false, AudienceScope::Onward);
        let s2 = older.say(branch, Some(s1), second, &[ada, cas], &[ada, cas], "joy");
        older.social(m4, None, ada, m1);
        older.social(m4, Some(ada), bea, m2);
        older.social(s2, None, ada, m3);
        older.social(s2, Some(cas), ada, s1);
        let m5 = older.say(root, Some(m4), first, &[ada, bea], &[bea], "joy");
        database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversation_messages SET visibility = 'tombstoned' WHERE id = ?1",
                [deleted.to_string()],
            )
            .expect("deleted message");
        database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversation_participants SET enabled = 0 WHERE source_id = ?1",
                [cas.to_string()],
            )
            .expect("left member");
        // The newest answer was never calculated.
        let last = older
            .chat
            .message(root, Some(m5), Some(bea), older.clock.get() + 1);

        migrate(&database);

        older.assert_reads_the_same();
        let rows = |message| {
            database
                .group_log_rows(older.chat.conversation, &[message])
                .expect("rows")
        };
        let turns = |message| {
            let mut rows = rows(message);
            rows.retain(|row| row.source == EffectSource::Turn);
            rows
        };
        assert!(rows(deleted).is_empty());
        for (message, persona_id) in [
            (m1, first),
            (m2, first),
            (m3, second),
            (m4, first),
            (s1, second),
        ] {
            for row in turns(message) {
                assert_eq!(
                    GroupCompanionAuthor::Persona {
                        persona_id: row.persona_id
                    },
                    persona_id
                );
            }
        }
        // A correction is no turn: Cas only got one at the second message.
        assert_eq!(turns(m1).len(), 2);
        assert_eq!(turns(m2).len(), 3);
        // Ada's own answer moved nothing back then.
        let own = turns(m2)
            .into_iter()
            .find(|row| row.character_id == ada)
            .expect("own row");
        assert_eq!(
            (own.counterpart, own.event.relationship),
            (Some(bea), false)
        );
        assert_eq!(own.draft.emotion_delta, CompanionEmotionDelta::default());
        // Parked: social events are not booked for now.
        #[cfg(any())]
        {
            // A later event found in old history moves what follows, and taking it back restores every migrated row.
            let migrated = database
                .group_log_rows(older.chat.conversation, &older.path(Some(last)))
                .expect("rows");
            let run = lettuce_types::DynamicMemoryRunId::new();
            let found = lettuce_companions::group_social_rows(
                &all,
                &[m1],
                &BTreeMap::new(),
                &BTreeMap::from([(m1, BTreeSet::from([bea]))]),
                &rows(m1),
                persona,
                &[GroupSocialEvent {
                    kind: "apology".into(),
                    from: None,
                    to: bea,
                    source_message_id: m1,
                }],
                &catalog(),
                Some(run),
                TimestampMillis::new(1),
            );
            older.write(|tx| {
                add_group_log_rows_in(
                    tx,
                    older.chat.conversation,
                    found.rows,
                    TimestampMillis::new(1),
                )
                .expect("event");
            });
            let trust = || {
                database
                    .group_member_states_at(older.chat.conversation, last)
                    .expect("states")[&bea]
                    .persona_relationships[0]
                    .state
                    .trust
            };
            let reconciled = trust();
            older.write(|tx| {
                remove_group_run_rows_in(tx, older.chat.conversation, run, TimestampMillis::new(1))
                    .expect("undo");
            });
            assert!(reconciled > trust());
            let mut restored = database
                .group_log_rows(older.chat.conversation, &older.path(Some(last)))
                .expect("rows");
            for (row, before) in restored.iter_mut().zip(&migrated) {
                row.updated_at = before.updated_at;
            }
            assert_eq!(restored, migrated);
        }
        // The answer nobody calculated moves nothing, but everyone still there heard it.
        let answer = turns(last);
        assert_eq!(answer.len(), 2);
        for row in &answer {
            assert_eq!(row.pre_state, row.calculated_state);
        }
        older.write(|tx| {
            let tree = ChatTree::load_in(tx, older.chat.conversation).expect("tree");
            for branch in [root, branch] {
                let end = branch_end_in(tx, older.chat.conversation, branch).expect("end");
                let old =
                    branch_audience_in(tx, older.chat.conversation, branch).expect("audience");
                let new = group_log_audience_in(tx, older.chat.conversation, &tree, end)
                    .expect("audience");
                assert_eq!(
                    (&new.path, &new.authors, &new.away),
                    (&old.path, &old.authors, &old.away)
                );
                for (message, heard) in &new.audience {
                    if *message == last {
                        assert_eq!(heard, &BTreeSet::from([ada, bea]));
                    } else {
                        assert_eq!(heard, &old.audience[message]);
                    }
                }
            }
        });
        let written = log(&database);
        retire(&database);
        assert_eq!(log(&database), written);
    }

    #[test]
    fn unreadable_rows_cost_only_themselves_and_never_the_start() {
        let database = Database::open_in_memory_before_migration(75).expect("database");
        let build = || {
            let older = Older::new(&database, &["Ada", "Bea"], None);
            let all = [older.members[0].0, older.members[1].0];
            let m1 = older.say(older.chat.root, None, USER, &all, &all, "anger");
            let m2 = older.say(older.chat.root, Some(m1), USER, &all, &all, "love");
            let m3 = older.say(older.chat.root, Some(m2), USER, &all, &all, "joy");
            (older, [m1, m2, m3])
        };
        let (damaged, messages) = build();
        let (stuck, stuck_messages) = build();
        let (lost, lost_messages) = build();
        let (late, late_messages) = build();
        let held: HashMap<(MessageId, CharacterId), GroupCompanionMemberState> =
            [&damaged, &stuck, &late]
                .into_iter()
                .flat_map(Older::checkpoints)
                .map(|checkpoint| {
                    (
                        (checkpoint.message_id, checkpoint.character_id),
                        checkpoint.into(),
                    )
                })
                .collect();
        {
            let connection = database.connection().expect("connection");
            for (sql, message) in [
                (
                    "UPDATE group_companion_effects SET effect_json = '7' WHERE message_id = ?1",
                    messages[0],
                ),
                (
                    "UPDATE group_companion_checkpoints SET emotional_state_json = '{}' WHERE message_id = ?1",
                    messages[1],
                ),
                (
                    "UPDATE group_companion_checkpoints SET emotional_state_json = '{}' WHERE message_id = ?1",
                    stuck_messages[2],
                ),
            ] {
                assert_eq!(
                    connection
                        .execute(sql, [message.to_string()])
                        .expect("damage"),
                    2
                );
            }
            connection
                .execute_batch(&format!(
                    "CREATE TRIGGER stuck BEFORE INSERT ON companion_message_effects
                     WHEN NEW.conversation_id = '{}' AND NEW.source = 'turn' OR NEW.conversation_id = '{}'
                     BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;
                     CREATE TRIGGER late BEFORE INSERT ON companion_message_effects
                     WHEN NEW.conversation_id = '{}'
                     BEGIN SELECT RAISE(ABORT, 'simulated failure'); END",
                    stuck.chat.conversation, lost.chat.conversation, late.chat.conversation
                ))
                .expect("failure");
        }
        let states = |older: &Older<'_>, message| {
            database
                .group_member_states_at(older.chat.conversation, message)
                .expect("states")
        };

        migrate(&database);

        let config = warm_config();
        for (member, _) in &damaged.members {
            for message in [messages[0], messages[2]] {
                assert!(same_state(
                    &states(&damaged, message)[member],
                    &held[&(message, *member)],
                    &config
                ));
            }
            // Where a checkpoint is lost the member stays where it stood, and still heard the message.
            assert_eq!(
                states(&damaged, messages[1])[member],
                states(&damaged, messages[0])[member]
            );
        }
        let written = database
            .group_log_rows(damaged.chat.conversation, &messages)
            .expect("rows");
        assert_eq!(
            written
                .iter()
                .filter(|row| row.source == EffectSource::Turn)
                .count(),
            6
        );
        // Without its effect the change toward the persona is only known from the checkpoint.
        assert!(
            written
                .iter()
                .any(|row| row.message_id == messages[0] && row.source == EffectSource::Carry)
        );
        // A chat whose history cannot be written keeps its last readable state.
        for (member, _) in &stuck.members {
            assert!(same_state(
                &states(&stuck, stuck_messages[2])[member],
                &held[&(stuck_messages[1], *member)],
                &config
            ));
        }
        let carried = database
            .group_log_rows(stuck.chat.conversation, &stuck_messages)
            .expect("rows");
        assert!(!carried.is_empty() && carried.iter().all(|row| row.source == EffectSource::Carry));
        // And where even that fails, the chat starts at the baseline.
        for (member, _) in &lost.members {
            assert_eq!(
                states(&lost, lost_messages[2])[member],
                initial_group_member_state(&config)
            );
        }

        // Before the old tables go, 0076 tries once more what 0075 could not take over; a chat that fails again loses only itself.
        let kept = log(&database);
        assert!(
            database
                .group_log_rows(late.chat.conversation, &late_messages)
                .expect("rows")
                .is_empty()
        );
        database
            .connection()
            .expect("connection")
            .execute_batch(
                "DROP TRIGGER late;
                 INSERT INTO sync_deleted_entities (entity_kind, entity_id, deleted_at)
                 VALUES ('group_companion_message', 'chat:message', 1), ('conversation', 'chat', 1);",
            )
            .expect("later start");
        retire(&database);
        for (member, _) in &late.members {
            for message in late_messages {
                assert!(same_state(
                    &states(&late, message)[member],
                    &held[&(message, *member)],
                    &config
                ));
            }
        }
        assert!(
            database
                .group_log_rows(lost.chat.conversation, &lost_messages)
                .expect("rows")
                .is_empty()
        );
        assert_eq!(log(&database)[..kept.len()], kept[..]);
        let remembered: Vec<String> = database
            .connection()
            .expect("connection")
            .prepare("SELECT entity_kind FROM sync_deleted_entities")
            .expect("statement")
            .query_map([], |row| row.get(0))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("kinds");
        assert_eq!(remembered, ["conversation"]);
    }

    /// Backups of every older version bring checkpoints; the log they end up in is the one an upgrade writes.
    #[test]
    fn an_older_backup_restores_to_the_log_an_upgrade_writes() {
        use crate::backup::restore_writer::tests::{
            assert_backup_round_trip, assert_nothing_shared, carry_checkpoint, restore_adjusted,
            schema,
        };

        let database = Database::open_in_memory_before_migration(75).expect("database");
        let older = Older::launched(&database, &["Ada", "Bea", "Cas"]);
        let all = [0, 1, 2].map(|index| older.members[index].0);
        let [ada, bea, cas] = all;
        let by = |character_id| GroupCompanionAuthor::Member { character_id };
        let root = older.chat.root;
        let m1 = older.say(root, None, USER, &all, &all, "anger");
        let m2 = older.say(root, Some(m1), by(ada), &all, &[bea], "annoyance");
        older.correct(root, m2, cas, false, AudienceScope::Message);
        let deleted = older.say(root, Some(m2), by(bea), &all, &[ada], "disgust");
        let m3 = older.say(root, Some(deleted), USER, &all, &[cas], "love");
        older.social(m3, Some(ada), bea, m1);
        database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversation_messages SET visibility = 'tombstoned' WHERE id = ?1",
                [deleted.to_string()],
            )
            .expect("deleted message");
        let checkpoints = older.checkpoints();
        let restore = |version, broken: Option<MessageId>| {
            restore_adjusted(&database, |graph| {
                for checkpoint in &checkpoints {
                    let mut checkpoint = checkpoint.clone();
                    if broken == Some(checkpoint.message_id) && checkpoint.character_id == ada {
                        checkpoint.emotional_state.levels.joy = 700.0;
                    }
                    carry_checkpoint(graph, older.chat.conversation, &checkpoint, version);
                }
            })
            .1
        };
        let chat_owned = restore(2, None);
        let shared = restore(1, None);
        let damaged = restore(2, Some(m2));

        migrate(&database);
        let rows = |database: &Database| {
            let mut rows = database
                .group_log_rows(older.chat.conversation, &older.path(Some(m3)))
                .expect("rows");
            for row in &mut rows {
                row.updated_at = row.created_at;
            }
            rows
        };
        let upgraded = rows(&database);
        assert!(
            upgraded
                .iter()
                .any(|row| row.source == EffectSource::Social)
        );
        assert!(
            upgraded
                .iter()
                .any(|row| row.source == EffectSource::Audience)
        );
        assert_eq!(rows(&chat_owned), upgraded);
        older.assert_reads_the_same_in(&chat_owned, |_| false);
        // Version 1 knew no relationship to the persona; 0070 calculates it from the stored effects.
        assert_eq!(rows(&shared).len(), upgraded.len());
        for (read, held) in rows(&shared).iter().zip(&upgraded) {
            let (read, held) = (&read.calculated_state, &held.calculated_state);
            assert_eq!(read.emotional_state, held.emotional_state);
            assert!((read.relationship_state.trust - held.relationship_state.trust).abs() < 1e-9);
        }
        // One checkpoint that cannot be read costs its own member's state there and nothing else.
        older.assert_reads_the_same_in(&damaged, |checkpoint| {
            checkpoint.message_id == m2 && checkpoint.character_id == ada
        });
        let fresh = schema(&Database::open_in_memory().expect("database"));
        for restored in [&chat_owned, &shared, &damaged] {
            assert_nothing_shared(restored);
            assert_eq!(schema(restored), fresh);
            let exported = assert_backup_round_trip(restored);
            assert!(exported.group_companion.checkpoints.is_empty());
        }
    }

    /// One start from an old schema takes a group chat through 0070 and 0075 in a row.
    #[test]
    fn an_old_group_chat_arrives_in_the_log_with_one_upgrade() {
        let database = Database::open_in_memory_before_migration(50).expect("database");
        let source = Database::open_in_memory_before_migration(75).expect("database");
        let played = Older::new(&source, &["Ada", "Bea"], None);
        let all = [played.members[0].0, played.members[1].0];
        let mut parent = None;
        for (author, addressed, label) in [
            (USER, &all[..], "anger"),
            (
                GroupCompanionAuthor::Member {
                    character_id: all[0],
                },
                &all[1..],
                "annoyance",
            ),
            (USER, &all[..1], "love"),
        ] {
            parent = Some(played.say(played.chat.root, parent, author, &all, addressed, label));
        }
        let expected = played.checkpoints();
        copy_chat(&source, &database, &played);

        migrate(&database);

        let written = log(&database);
        retire(&database);
        assert_eq!(log(&database), written);

        let mut compared = 0;
        for checkpoint in expected {
            let state = database
                .group_member_states_at(played.chat.conversation, checkpoint.message_id)
                .expect("states")
                .remove(&checkpoint.character_id)
                .expect("member");
            assert_eq!(state.emotional_state, checkpoint.emotional_state);
            assert_eq!(state.member_relationships, checkpoint.member_relationships);
            assert_eq!(
                state.persona_relationships.len(),
                checkpoint.persona_relationships.len()
            );
            for (read, held) in state
                .persona_relationships
                .iter()
                .zip(&checkpoint.persona_relationships)
            {
                // 0070 calculated these again from the stored deltas.
                assert!((read.state.trust - held.state.trust).abs() < 1e-9);
                assert!((read.state.tension - held.state.tension).abs() < 1e-9);
                assert_eq!(read.state.interaction_count, held.state.interaction_count);
                compared += 1;
            }
        }
        assert!(compared > 0);
    }

    /// Copies a chat's rows into an older schema, column by column as far as that schema has them.
    fn copy_chat(from: &Database, to: &Database, older: &Older<'_>) {
        let chat = older.chat.conversation.to_string();
        let from = from.connection().expect("connection");
        let to = to.connection().expect("connection");
        to.pragma_update(None, "foreign_keys", false)
            .expect("foreign keys");
        let characters = older
            .members
            .iter()
            .map(|(id, _)| format!("'{id}'"))
            .collect::<Vec<_>>()
            .join(",");
        for (table, condition) in [
            ("characters", format!("id IN ({characters})")),
            ("conversations", format!("id = '{chat}'")),
            (
                "conversation_participants",
                format!("conversation_id = '{chat}'"),
            ),
            (
                "conversation_messages",
                format!("conversation_id = '{chat}'"),
            ),
            (
                "conversation_message_revisions",
                format!("conversation_id = '{chat}'"),
            ),
            (
                "conversation_branches",
                format!("conversation_id = '{chat}'"),
            ),
            (
                "group_companion_checkpoints",
                format!("conversation_id = '{chat}'"),
            ),
            (
                "group_companion_effects",
                format!("conversation_id = '{chat}'"),
            ),
        ] {
            let columns = |connection: &rusqlite::Connection| -> Vec<String> {
                connection
                    .prepare("SELECT name FROM pragma_table_info(?1)")
                    .expect("statement")
                    .query_map([table], |row| row.get(0))
                    .expect("columns")
                    .collect::<Result<_, _>>()
                    .expect("names")
            };
            let known = columns(&from);
            let shared: Vec<String> = columns(&to)
                .into_iter()
                .filter(|name| known.contains(name))
                .collect();
            let marks = vec!["?"; shared.len()].join(",");
            let mut read = from
                .prepare(&format!(
                    "SELECT {} FROM {table} WHERE {condition}",
                    shared.join(",")
                ))
                .expect("statement");
            let mut rows = read.query([]).expect("rows");
            while let Some(row) = rows.next().expect("row") {
                let values: Vec<rusqlite::types::Value> = (0..shared.len())
                    .map(|index| row.get(index).expect("value"))
                    .collect();
                to.execute(
                    &format!(
                        "INSERT INTO {table} ({}) VALUES ({marks})",
                        shared.join(",")
                    ),
                    rusqlite::params_from_iter(values),
                )
                .unwrap_or_else(|error| panic!("{table}: {error}"));
            }
        }
        to.pragma_update(None, "foreign_keys", true)
            .expect("foreign keys");
    }
}
