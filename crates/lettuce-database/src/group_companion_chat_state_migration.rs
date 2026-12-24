//! Migration 0070: a group chat owns each member's relationship to the user, its Soul and
//! its memories.
//!
//! Until now a member's relationship to the user's persona lived in one row shared by all
//! chats of the character, its Soul could be the character's, and a speaker read the
//! character's memory pool. This step hands every existing group chat its own state: the
//! relationship is recomputed from the effects stored in the chat alone and written into
//! every checkpoint, the character's Soul is copied for a member that has none in the chat
//! or whose own one is older than the Soul it shared, and the pool's memories are copied
//! into the member's perspective space of every branch of a chat that read the pool. The
//! shared rows and the pool stay as they are.
//!
//! Like migration 0067 this is a standalone step: it calls only the character loader and
//! the baseline and stored-turn replay of the stable crates.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use lettuce_characters::InteractionMode;
use lettuce_companions::{
    CompanionRuntimeState, CompanionSoulConfig, CompanionTurnEffectSeed, GroupCompanionTarget,
    GroupPersonaRelationship, RelationshipDelta, RelationshipState, initial_runtime_state,
    replay_stored_turn,
};
use lettuce_types::{CharacterId, ConversationId, PersonaId, TimestampMillis};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Deserialize;

use crate::DatabaseError;
use crate::companion_chat_state_migration::{copy_items_as, copy_shared_soul_in, guarded_step};

/// Stable identity for the migration ledger; bump only on a deliberate change to what this routine produces.
pub(crate) const TAG: &str = "group-companion-chat-owned-state-v1";

fn storage(error: impl std::fmt::Debug) -> DatabaseError {
    DatabaseError::DataMigration(format!("{error:?}"))
}

pub(crate) fn run(transaction: &Transaction<'_>) -> Result<(), DatabaseError> {
    let mut members: HashMap<String, Member> = HashMap::new();
    for chat in group_chats(transaction, None, STORED_PERSONAL_MEMORIES)? {
        let conversation = chat.conversation.as_str();
        guarded_step(transaction, conversation, "relationships", || {
            recompute_relationships(transaction, &chat, &mut members)
        })?;
        for character in &character_participants(transaction, conversation)? {
            let (shares_soul, shares_memory) = {
                let member = member(transaction, &mut members, character);
                (member.shares_soul, member.shares_memory)
            };
            guarded_step(transaction, conversation, "Soul", || {
                copy_character_soul(transaction, &chat, character, shares_soul)
            })?;
            if chat.companion_mode
                && chat.personal_memories
                && shares_memory
                && !guarded_step(transaction, conversation, "memories", || {
                    copy_pool_memory(transaction, &chat, character)
                })?
            {
                crate::companion_pool_retirement::keep_pool_of_in(transaction, character)?;
            }
        }
    }
    Ok(())
}

/// The relationships of the step for the checkpoints of a restored older backup; a chat that cannot be recomputed keeps them as stored.
pub(crate) fn recompute_restored_in(transaction: &Transaction<'_>) -> Result<(), DatabaseError> {
    let mut members: HashMap<String, Member> = HashMap::new();
    for chat in group_chats(transaction, None, "0")? {
        guarded_step(transaction, &chat.conversation, "relationships", || {
            recompute_relationships(transaction, &chat, &mut members)
        })?;
    }
    Ok(())
}

/// The Souls and memories of the step for a restored older backup, whose switches are staged beside the pools.
pub(crate) fn adopt_restored_in(transaction: &Transaction<'_>) -> Result<(), DatabaseError> {
    let mut members: HashMap<String, Member> = HashMap::new();
    for chat in group_chats(transaction, None, STAGED_PERSONAL_MEMORIES)? {
        adopt(transaction, &chat, &mut members, true).map_err(|error| chat_error(&chat, error))?;
    }
    Ok(())
}

/// Hands one imported group chat the Souls and memories its members shared; what the chat already owns stays.
pub(crate) fn adopt_shared_in(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<(), DatabaseError> {
    let mut members: HashMap<String, Member> = HashMap::new();
    for chat in group_chats(
        transaction,
        Some(&conversation_id.to_string()),
        STAGED_PERSONAL_MEMORIES,
    )? {
        adopt(transaction, &chat, &mut members, false)?;
    }
    Ok(())
}

fn adopt(
    transaction: &Transaction<'_>,
    chat: &GroupChat,
    members: &mut HashMap<String, Member>,
    replace_stale_soul: bool,
) -> Result<(), DatabaseError> {
    let cast = character_participants(transaction, &chat.conversation)?;
    for character in &cast {
        // A freshly imported chat has no Soul from an unshared period of this app.
        let shares_soul = replace_stale_soul && member(transaction, members, character).shares_soul;
        copy_character_soul(transaction, chat, character, shares_soul)?;
    }
    if chat.companion_mode && chat.personal_memories {
        for character in &cast {
            if member(transaction, members, character).shares_memory {
                copy_pool_memory(transaction, chat, character)?;
            }
        }
    }
    Ok(())
}

fn chat_error(chat: &GroupChat, error: DatabaseError) -> DatabaseError {
    DatabaseError::DataMigration(format!(
        "group companion chat migration failed for conversation {}: {error:?}",
        chat.conversation
    ))
}

struct GroupChat {
    conversation: String,
    /// The persona the chat uses now; `None` is the default persona.
    persona: Option<PersonaId>,
    companion_mode: bool,
    personal_memories: bool,
}

/// What a character brought into its group chats before this step.
struct Member {
    config: CompanionSoulConfig,
    baseline: RelationshipState,
    shares_memory: bool,
    shares_soul: bool,
}

/// The chat's own setting wins, else the group's; a chat whose group is gone had it off.
const STORED_PERSONAL_MEMORIES: &str =
    "COALESCE(settings.companion_personal_memories, source.companion_personal_memories, 0)";

/// The same answer from the switches staged for imported data; a group that states none had it on.
const STAGED_PERSONAL_MEMORIES: &str = "COALESCE(
    (SELECT personal_memories FROM temp.companion_memory_switches WHERE owner_id = chat.id),
    (SELECT personal_memories FROM temp.companion_memory_switches WHERE owner_id = source.id),
    source.id IS NOT NULL)";

fn group_chats(
    transaction: &Transaction<'_>,
    only: Option<&str>,
    personal_memories: &str,
) -> Result<Vec<GroupChat>, DatabaseError> {
    let mut statement = transaction
        .prepare(&format!(
            "SELECT chat.id,
                    CASE COALESCE(settings.persona_provenance, 'launch_inherited')
                      WHEN 'current_override'
                        THEN json_extract(settings.persona_json, '$.value.source_id')
                      WHEN 'disabled' THEN NULL
                      ELSE json_extract(chat.kind_json,
                                        '$.value.details.group.persona.value.source_id')
                    END,
                    COALESCE(settings.companion_mode, source.companion_mode, 0),
                    {personal_memories}
               FROM conversations chat
               LEFT JOIN conversation_settings settings ON settings.conversation_id = chat.id
               LEFT JOIN groups source
                 ON source.id = json_extract(chat.kind_json, '$.value.details.group.source_id')
              WHERE chat.kind = 'group' AND (?1 IS NULL OR chat.id = ?1)
              ORDER BY chat.id"
        ))
        .map_err(storage)?;
    statement
        .query_map([only], |row| {
            Ok(GroupChat {
                conversation: row.get(0)?,
                persona: row
                    .get::<_, Option<rusqlite::types::Value>>(1)?
                    .and_then(|value| match value {
                        rusqlite::types::Value::Text(id) => PersonaId::from_str(&id).ok(),
                        _ => None,
                    }),
                companion_mode: row.get(2)?,
                personal_memories: row.get(3)?,
            })
        })
        .map_err(storage)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(storage)
}

/// The persona a group chat uses now.
pub(crate) fn chat_persona_in(
    transaction: &Transaction<'_>,
    conversation: &str,
) -> Result<Option<PersonaId>, DatabaseError> {
    Ok(group_chats(transaction, Some(conversation), "0")?
        .into_iter()
        .next()
        .and_then(|chat| chat.persona))
}

fn character_participants(
    transaction: &Transaction<'_>,
    conversation: &str,
) -> Result<Vec<String>, DatabaseError> {
    let mut statement = transaction
        .prepare(
            "SELECT DISTINCT member.source_id
               FROM conversation_participants member
               JOIN characters character ON character.id = member.source_id
              WHERE member.conversation_id = ?1 AND member.role = 'character'
                AND member.source_kind = 'character'
              ORDER BY member.source_id",
        )
        .map_err(storage)?;
    statement
        .query_map([conversation], |row| row.get(0))
        .map_err(storage)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(storage)
}

fn member<'a>(
    transaction: &Transaction<'_>,
    members: &'a mut HashMap<String, Member>,
    character: &str,
) -> &'a Member {
    members
        .entry(character.to_owned())
        .or_insert_with(|| read_member(transaction, character))
}

fn read_member(transaction: &Transaction<'_>, character: &str) -> Member {
    // A character whose settings cannot be read counts as one with default settings; the step must never block the start.
    let defaults = CharacterId::from_str(character)
        .ok()
        .and_then(|id| {
            crate::catalog::character_adapter::load_character_details(transaction, id)
                .ok()
                .flatten()
        })
        .map(|details| details.character.defaults);
    let companion = match &defaults {
        Some(defaults) => defaults.interaction_mode == InteractionMode::Companion,
        None => transaction
            .query_row(
                "SELECT interaction_mode = 'companion' FROM characters WHERE id = ?1",
                [character],
                |row| row.get(0),
            )
            .unwrap_or(false),
    };
    // An unreadable or missing config shared its memory and its Soul, as the default did.
    let stored = match defaults
        .as_ref()
        .and_then(|defaults| defaults.companion_soul.as_ref())
    {
        Some(_) => crate::companion_chat_state_migration::stored_sharing_in(transaction, character),
        None => crate::companion_chat_state_migration::StoredSharing::SHARED,
    };
    let config = defaults
        .and_then(|defaults| defaults.companion_soul)
        .unwrap_or_default();
    Member {
        baseline: initial_runtime_state(&config.relationship_defaults).relationship_state,
        shares_memory: companion && stored.memory,
        shares_soul: stored.soul,
        config,
    }
}

#[derive(Deserialize)]
struct StoredEffect {
    social_event: Option<String>,
    relationship_change: Option<StoredRelationshipChange>,
}

#[derive(Deserialize)]
struct StoredRelationshipChange {
    target: GroupCompanionTarget,
    delta: RelationshipDelta,
}

#[derive(Deserialize)]
struct StoredClock {
    updated_at: TimestampMillis,
}

struct StoredCheckpoint {
    character: String,
    created_at: i64,
    emotional_updated_at: TimestampMillis,
    stored: String,
    effects: Vec<StoredEffect>,
}

/// A member's relationships along one message chain, and when its emotional state last moved.
#[derive(Clone, Default)]
struct Carried {
    relationships: Vec<GroupPersonaRelationship>,
    updated_at: Option<TimestampMillis>,
}

/// Every checkpoint gets the member's relationship to each persona as the effects stored on its own message chain produce it from the character's baseline.
fn recompute_relationships(
    transaction: &Transaction<'_>,
    chat: &GroupChat,
    members: &mut HashMap<String, Member>,
) -> Result<(), DatabaseError> {
    let mut checkpoints: HashMap<String, Vec<StoredCheckpoint>> = HashMap::new();
    // A member the chat already keeps relationships for is not recomputed.
    let mut skipped: HashSet<String> = HashSet::new();
    {
        let mut statement = transaction
            .prepare(
                "SELECT message_id, character_id, created_at, emotional_state_json,
                        persona_relationships_json
                   FROM group_companion_checkpoints
                  WHERE conversation_id = ?1 ORDER BY message_id, character_id",
            )
            .map_err(storage)?;
        let rows = statement
            .query_map([&chat.conversation], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .map_err(storage)?;
        for row in rows {
            let (message, character, created_at, emotional, stored) = row.map_err(storage)?;
            if serde_json::from_str::<Vec<serde_json::Value>>(&stored)
                .map_or(true, |owned| !owned.is_empty())
            {
                skipped.insert(character.clone());
            }
            let emotional_updated_at = serde_json::from_str::<StoredClock>(&emotional)
                .map_or(TimestampMillis::new(created_at), |clock| clock.updated_at);
            checkpoints
                .entry(message)
                .or_default()
                .push(StoredCheckpoint {
                    character,
                    created_at,
                    emotional_updated_at,
                    stored,
                    effects: Vec::new(),
                });
        }
    }
    if checkpoints.is_empty() {
        return Ok(());
    }
    {
        let mut statement = transaction
            .prepare(
                "SELECT message_id, character_id, effect_json FROM group_companion_effects
                  WHERE conversation_id = ?1 ORDER BY message_id, character_id, ordinal",
            )
            .map_err(storage)?;
        let rows = statement
            .query_map([&chat.conversation], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(storage)?;
        for row in rows {
            let (message, character, effect) = row.map_err(storage)?;
            // A member with an unreadable effect keeps what it has; its history cannot be followed.
            let Ok(effect) = serde_json::from_str::<StoredEffect>(&effect) else {
                skipped.insert(character);
                continue;
            };
            if let Some(checkpoint) = checkpoints
                .get_mut(&message)
                .and_then(|list| list.iter_mut().find(|entry| entry.character == character))
            {
                checkpoint.effects.push(effect);
            }
        }
    }
    // The message tree: a checkpoint follows from the checkpoints on the chain of parents above it, so every branch reads a state of its own path and a shared prefix has one value.
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    let mut tombstoned: HashSet<String> = HashSet::new();
    let mut walk: Vec<(String, HashMap<String, Carried>)> = Vec::new();
    {
        let mut statement = transaction
            .prepare(
                "SELECT message.id, parent.id, message.visibility = 'tombstoned'
                   FROM conversation_messages message
                   LEFT JOIN conversation_messages parent
                     ON parent.conversation_id = message.conversation_id
                    AND parent.id = message.parent_message_id
                  WHERE message.conversation_id = ?1
                  ORDER BY message.timeline_ordinal DESC",
            )
            .map_err(storage)?;
        let rows = statement
            .query_map([&chat.conversation], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            })
            .map_err(storage)?;
        for row in rows {
            let (message, parent, deleted) = row.map_err(storage)?;
            if deleted {
                tombstoned.insert(message.clone());
            }
            match parent {
                Some(parent) => children.entry(parent).or_default().push(message),
                None => walk.push((message, HashMap::new())),
            }
        }
    }
    while let Some((message, mut carried)) = walk.pop() {
        // A deleted message is not on any path: its effects do not count and its checkpoints stay as they are.
        if !tombstoned.contains(&message) {
            for checkpoint in checkpoints.get(&message).into_iter().flatten() {
                if skipped.contains(&checkpoint.character) {
                    continue;
                }
                let owner = member(transaction, members, &checkpoint.character);
                let state = carried.entry(checkpoint.character.clone()).or_default();
                for effect in &checkpoint.effects {
                    apply_effect(state, effect, checkpoint, owner, chat.persona);
                }
                state.updated_at = Some(checkpoint.emotional_updated_at);
                let relationships = serde_json::to_string(&state.relationships).map_err(storage)?;
                if relationships != checkpoint.stored {
                    transaction
                        .execute(
                            "UPDATE group_companion_checkpoints SET persona_relationships_json = ?4
                              WHERE conversation_id = ?1 AND message_id = ?2 AND character_id = ?3",
                            params![
                                chat.conversation,
                                message,
                                checkpoint.character,
                                relationships
                            ],
                        )
                        .map_err(storage)?;
                }
            }
        }
        let mut next = children.remove(&message).unwrap_or_default();
        while let Some(child) = next.pop() {
            let state = if next.is_empty() {
                std::mem::take(&mut carried)
            } else {
                carried.clone()
            };
            walk.push((child, state));
        }
    }
    Ok(())
}

fn apply_effect(
    state: &mut Carried,
    effect: &StoredEffect,
    checkpoint: &StoredCheckpoint,
    member: &Member,
    chat_persona: Option<PersonaId>,
) {
    let Some(StoredRelationshipChange {
        target: GroupCompanionTarget::Persona { persona_id },
        delta,
    }) = &effect.relationship_change
    else {
        return;
    };
    let social = effect.social_event.is_some();
    // A social event was stored without its persona; it changed the relationship to the persona of the chat.
    let persona_id = if social {
        persona_id.or(chat_persona)
    } else {
        *persona_id
    };
    let before = state
        .relationships
        .iter()
        .find(|relationship| relationship.persona_id == persona_id)
        .map_or_else(
            || member.baseline.clone(),
            |relationship| relationship.state.clone(),
        );
    let after = if social {
        // A social event moved the five axes and nothing else.
        RelationshipState {
            closeness: (before.closeness + delta.closeness).clamp(-1.0, 1.0),
            trust: (before.trust + delta.trust).clamp(-1.0, 1.0),
            affection: (before.affection + delta.affection).clamp(-1.0, 1.0),
            tension: (before.tension + delta.tension).clamp(0.0, 1.0),
            stability: (before.stability + delta.stability).clamp(0.0, 1.0),
            ..before
        }
    } else {
        // A turn decays the relationship over the time since the member's last event, adds the stored delta and counts the interaction.
        let config = &member.config;
        let mut previous = initial_runtime_state(&config.relationship_defaults);
        previous.relationship_state = before;
        previous.updated_at = state.updated_at.unwrap_or(TimestampMillis::UNIX_EPOCH);
        let replayed: CompanionRuntimeState = replay_stored_turn(
            &previous,
            &config.relationship_defaults,
            &CompanionTurnEffectSeed {
                relationship_delta: delta.clone(),
                ..CompanionTurnEffectSeed::default()
            },
            TimestampMillis::new(checkpoint.created_at),
        );
        replayed.relationship_state
    };
    if ![
        after.closeness,
        after.trust,
        after.affection,
        after.tension,
        after.stability,
    ]
    .into_iter()
    .all(f64::is_finite)
    {
        return;
    }
    match state
        .relationships
        .iter_mut()
        .find(|relationship| relationship.persona_id == persona_id)
    {
        Some(relationship) => relationship.state = after,
        None => state.relationships.push(GroupPersonaRelationship {
            persona_id,
            state: after,
        }),
    }
}

/// A member without a Soul of its own in the chat starts one as a copy of the character's; an own Soul gives way only while the character shared its growth and the shared Soul is the newer one.
fn copy_character_soul(
    transaction: &Transaction<'_>,
    chat: &GroupChat,
    character: &str,
    shares_soul: bool,
) -> Result<(), DatabaseError> {
    let own: Option<i64> = transaction
        .query_row(
            "SELECT updated_at FROM companion_soul_states WHERE character_id = ?1 AND scope = ?2",
            params![character, chat.conversation],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    let Some(own) = own else {
        let facts: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM companion_soul_facts WHERE character_id = ?1 AND scope = ?2)",
                params![character, chat.conversation],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if facts {
            return Ok(());
        }
        return copy_shared_soul_in(transaction, character, &chat.conversation);
    };
    if !shares_soul {
        return Ok(());
    }
    // A Soul the chat took over or grew since is at least as new as the shared one, so a repeated step keeps it.
    let shared: Option<i64> = transaction
        .query_row(
            "SELECT updated_at FROM companion_soul_states
              WHERE character_id = ?1 AND scope = '' AND updated_at > ?2",
            params![character, own],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    let Some(shared) = shared else {
        return Ok(());
    };
    copy_shared_soul_in(transaction, character, &chat.conversation)?;
    transaction
        .execute(
            "UPDATE companion_soul_states SET updated_at = ?3 WHERE character_id = ?1 AND scope = ?2",
            params![character, chat.conversation, shared],
        )
        .map_err(storage)?;
    Ok(())
}

/// The copy's id follows from its origin, so two devices that migrate the same chat produce the same memory.
fn copied_memory_id(conversation: &str, branch: &str, character: &str, pool_item: &str) -> String {
    let name =
        format!("lettuce/group-perspective-memory/{conversation}/{branch}/{character}/{pool_item}");
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, name.as_bytes()).to_string()
}

fn perspective_space_id(conversation: &str, branch: &str, character: &str) -> String {
    let name = format!("lettuce/group-perspective-space/{conversation}/{branch}/{character}");
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, name.as_bytes()).to_string()
}

/// A member that read its character's memory pool in this chat gets the pool's memories in its perspective space of every branch.
fn copy_pool_memory(
    transaction: &Transaction<'_>,
    chat: &GroupChat,
    character: &str,
) -> Result<(), DatabaseError> {
    let pool: Option<String> = transaction
        .query_row(
            "SELECT pool.space_id FROM companion_memory_pools pool
              WHERE pool.character_id = ?1
                AND EXISTS(SELECT 1 FROM memory_items item WHERE item.space_id = pool.space_id)",
            [character],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    let Some(pool) = pool else {
        return Ok(());
    };
    let branches: Vec<(String, Option<String>)> = {
        let mut statement = transaction
            .prepare(
                "SELECT branch.id, binding.space_id
                   FROM conversation_branches branch
                   LEFT JOIN group_companion_memory_spaces binding
                     ON binding.conversation_id = branch.conversation_id
                    AND binding.branch_id = branch.id AND binding.character_id = ?2
                  WHERE branch.conversation_id = ?1 AND branch.status <> 'tombstoned'
                  ORDER BY branch.id",
            )
            .map_err(storage)?;
        statement
            .query_map(params![chat.conversation, character], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .map_err(storage)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(storage)?
    };
    for (branch, space) in branches {
        let space = match space {
            Some(space) => space,
            None => {
                let space = perspective_space_id(&chat.conversation, &branch, character);
                transaction
                    .execute(
                        "INSERT INTO memory_spaces (id, revision) VALUES (?1, 1)",
                        [&space],
                    )
                    .map_err(storage)?;
                transaction
                    .execute(
                        "INSERT INTO group_companion_memory_spaces (
                           conversation_id, branch_id, character_id, space_id
                         ) VALUES (?1, ?2, ?3, ?4)",
                        params![chat.conversation, branch, character, space],
                    )
                    .map_err(storage)?;
                space
            }
        };
        copy_items_as(
            transaction,
            &chat.conversation,
            &pool,
            &space,
            &|pool_item| copied_memory_id(&chat.conversation, &branch, character, pool_item),
        )?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use lettuce_companions::{
        CompanionEmotionDelta, CompanionSignalChanges, GroupCompanionCheckpoint,
        GroupCompanionEffect, GroupCompanionEffectReason, GroupCompanionMember,
        GroupCompanionMemberState, GroupCompanionMessageSource, GroupCompanionRelationshipChange,
        GroupMemberRelationship, RelationshipDefaults, group_member_runtime_state,
        group_persona_relationship, initial_group_member_state, initial_group_relationship,
    };
    use lettuce_types::{
        ConversationBranchId, ConversationParticipantId, GroupId, MemoryId, MemorySpaceId,
        MessageId, MessageRevisionId,
    };
    use rusqlite::TransactionBehavior;

    use super::*;
    use crate::Database;
    use crate::conversation::group_companion_older::{
        GroupCompanionAuthor, GroupCompanionEvent, OlderGroupReads, older_relationship_delta,
        older_relationship_turn,
    };
    use crate::group_companion_checkpoints::replace_message_checkpoints_in;

    pub(crate) fn companion(
        database: &Database,
        name: &str,
        config: CompanionSoulConfig,
    ) -> CharacterId {
        let id = CharacterId::new();
        let character = lettuce_characters::Character::new(
            id,
            lettuce_characters::CharacterProfile {
                name: name.into(),
                nickname: None,
                description: None,
                definition: Some("A companion".into()),
                design_description: None,
                scenario: None,
            },
            lettuce_characters::CharacterProvenance::default(),
            lettuce_characters::CharacterDefaults {
                interaction_mode: InteractionMode::Companion,
                companion_soul: Some(config),
                ..Default::default()
            },
            lettuce_characters::CharacterPresentationV1::default(),
            None,
            lettuce_characters::CharacterMedia::default(),
            TimestampMillis::new(1),
        )
        .expect("character");
        lettuce_characters::CharacterRepository::create(
            database,
            lettuce_characters::CreateCharacterPlan {
                character,
                scenes: Vec::new(),
                variants: Vec::new(),
                starters: Vec::new(),
            },
        )
        .expect("create character");
        id
    }

    /// Writes the former memory switch into the stored settings, as an older app version left it.
    fn state_stored_sharing(database: &Database, character: CharacterId, memory: bool) {
        crate::companion_chat_state_migration::write_stored_soul_keys(
            &database.connection().expect("connection"),
            &character.to_string(),
            &format!(r#""shareMemoryAcrossChats":{memory}"#),
        );
    }

    pub(crate) fn warm_config() -> CompanionSoulConfig {
        CompanionSoulConfig {
            relationship_defaults: RelationshipDefaults {
                closeness: 0.3,
                trust: 0.4,
                affection: 0.2,
                tension: 0.1,
            },
            ..CompanionSoulConfig::default()
        }
    }

    pub(crate) struct Chat<'a> {
        database: &'a Database,
        pub(crate) conversation: ConversationId,
        pub(crate) root: ConversationBranchId,
        user: ConversationParticipantId,
        cast: BTreeMap<CharacterId, ConversationParticipantId>,
        ordinal: std::cell::Cell<i64>,
    }

    impl<'a> Chat<'a> {
        /// A group chat as stored rows: the launch persona sits where the group snapshot keeps it.
        pub(crate) fn new(
            database: &'a Database,
            characters: &[CharacterId],
            persona: Option<PersonaId>,
            group: Option<GroupId>,
        ) -> Self {
            let conversation = ConversationId::new();
            let root = ConversationBranchId::new();
            let user = ConversationParticipantId::new();
            let persona = match persona {
                Some(id) => serde_json::json!({"kind": "explicit", "value": {"source_id": id}}),
                None => serde_json::json!({"kind": "disabled"}),
            };
            let kind = serde_json::json!({
                "format_version": 1,
                "value": {"kind": "group", "details": {"group": {
                    "source_id": group, "persona": persona,
                }}},
            });
            let mut guard = database.connection().expect("connection");
            let connection = guard
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("transaction");
            connection
                .execute(
                    "INSERT INTO conversations (
                       id, kind, lifecycle, title, active_branch_id, kind_json,
                       revision, created_at, updated_at
                     ) VALUES (?1, 'group', 'active', 'Group', ?2, ?3, 1, 1, 1)",
                    params![conversation.to_string(), root.to_string(), kind.to_string()],
                )
                .expect("conversation");
            connection
                .execute(
                    "INSERT INTO conversation_branches (
                       conversation_id, id, status, revision, created_at, updated_at
                     ) VALUES (?1, ?2, 'active', 1, 1, 1)",
                    params![conversation.to_string(), root.to_string()],
                )
                .expect("branch");
            connection
                .execute(
                    "INSERT INTO conversation_participants (
                       conversation_id, id, role, ordinal, source_kind, source_id,
                       enabled, muted, display_name, model_selection_json, revision,
                       created_at, updated_at
                     ) VALUES (?1, ?2, 'user', 0, 'user', NULL, 1, 0, 'User',
                               '{\"format_version\":1}', 1, 1, 1)",
                    params![conversation.to_string(), user.to_string()],
                )
                .expect("user participant");
            let mut cast = BTreeMap::new();
            for (index, character) in characters.iter().enumerate() {
                let participant = ConversationParticipantId::new();
                connection
                    .execute(
                        "INSERT INTO conversation_participants (
                           conversation_id, id, role, ordinal, source_kind, source_id,
                           enabled, muted, display_name, model_selection_json, revision,
                           created_at, updated_at
                         ) VALUES (?1, ?2, 'character', ?3, 'character', ?4, 1, 0, 'Member',
                                   '{\"format_version\":1}', 1, 1, 1)",
                        params![
                            conversation.to_string(),
                            participant.to_string(),
                            i64::try_from(index + 1).expect("ordinal"),
                            character.to_string()
                        ],
                    )
                    .expect("character participant");
                cast.insert(*character, participant);
            }
            connection.commit().expect("commit");
            drop(guard);
            Self {
                database,
                conversation,
                root,
                user,
                cast,
                ordinal: std::cell::Cell::new(0),
            }
        }

        /// The same on a chat launched by the app, which a backup can export.
        pub(crate) fn launched(database: &'a Database, characters: &[CharacterId]) -> Self {
            let group = crate::backup::restore_writer::tests::launch_group(database, characters);
            Self {
                database,
                conversation: group.conversation_id,
                root: group.branch_id,
                user: group.user,
                cast: group.cast,
                ordinal: std::cell::Cell::new(0),
            }
        }

        fn settings(&self, columns: &str, values: &str) {
            self.database
                .connection()
                .expect("connection")
                .execute(
                    &format!(
                        "INSERT INTO conversation_settings (
                           conversation_id, revision, author_note_provenance, memory_provenance,
                           model_provenance, voice_provenance, prompt_provenance,
                           lorebooks_provenance, scene_provenance, created_at, updated_at, {columns}
                         ) VALUES (?1, 1, 'launch_inherited', 'launch_inherited',
                                   'launch_inherited', 'launch_inherited', 'launch_inherited',
                                   'launch_inherited', 'launch_inherited', 1, 1, {values})"
                    ),
                    [self.conversation.to_string()],
                )
                .expect("settings");
        }

        pub(crate) fn fork(&self, fork_message: MessageId) -> ConversationBranchId {
            let branch = ConversationBranchId::new();
            self.database
                .connection()
                .expect("connection")
                .execute(
                    "INSERT INTO conversation_branches (
                       conversation_id, id, parent_branch_id, fork_message_id, status, revision,
                       created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, 'active', 1, 1, 1)",
                    params![
                        self.conversation.to_string(),
                        branch.to_string(),
                        self.root.to_string(),
                        fork_message.to_string()
                    ],
                )
                .expect("fork");
            branch
        }

        pub(crate) fn message(
            &self,
            branch: ConversationBranchId,
            parent: Option<MessageId>,
            author: Option<CharacterId>,
            now: i64,
        ) -> MessageId {
            let message = MessageId::new();
            let revision = MessageRevisionId::new();
            let (role, participant) = match author {
                Some(character) => ("assistant", self.cast[&character]),
                None => ("user", self.user),
            };
            self.ordinal.set(self.ordinal.get() + 1);
            let mut connection = self.database.connection().expect("connection");
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("transaction");
            tx.execute(
                "INSERT INTO conversation_messages (
                   conversation_id, id, branch_id, parent_message_id, author_participant_id, role,
                   timeline_ordinal, logical_time, effective_time, visibility, pinned,
                   scene_edited, active_revision_id, revision, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, 'visible', 0, 0, ?9, 1, ?8, ?8)",
                params![
                    self.conversation.to_string(),
                    message.to_string(),
                    branch.to_string(),
                    parent.map(|id| id.to_string()),
                    participant.to_string(),
                    role,
                    self.ordinal.get(),
                    now,
                    revision.to_string()
                ],
            )
            .expect("message");
            tx.execute(
                "UPDATE conversation_branches SET head_message_id = ?3
                  WHERE conversation_id = ?1 AND id = ?2",
                params![
                    self.conversation.to_string(),
                    branch.to_string(),
                    message.to_string()
                ],
            )
            .expect("branch head");
            tx.execute(
                "INSERT INTO conversation_message_revisions (
                   conversation_id, id, message_id, branch_id, sequence, parts_json, authored_at
                 ) VALUES (?1, ?2, ?3, ?4, 1,
                           '{\"format_version\":1,\"value\":[]}', ?5)",
                params![
                    self.conversation.to_string(),
                    revision.to_string(),
                    message.to_string(),
                    branch.to_string(),
                    now
                ],
            )
            .expect("revision");
            tx.commit().expect("commit");
            message
        }

        /// Stores checkpoints the way an install before this step held them: without persona relationships.
        fn store(&self, message: MessageId, checkpoints: &[GroupCompanionCheckpoint]) {
            let mut connection = self.database.connection().expect("connection");
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("transaction");
            replace_message_checkpoints_in(&tx, self.conversation, message, checkpoints)
                .expect("checkpoints");
            // The feelings in the shape an older version stored: ten emotions, drivers and a confidence.
            tx.execute(
                "UPDATE group_companion_checkpoints SET persona_relationships_json = '[]',
                        emotional_state_json = json_object(
                          'felt', json('{\"warmth\":0.8,\"hurt\":0.3}'),
                          'expressed', json('{\"warmth\":0.6}'),
                          'blocked', json('{\"hurt\":0.2}'),
                          'momentum', json('{}'),
                          'active_drivers', json('[\"anger\"]'),
                          'confidence', 0.9,
                          'updated_at', json_extract(emotional_state_json, '$.updated_at'))
                  WHERE conversation_id = ?1 AND message_id = ?2",
                params![self.conversation.to_string(), message.to_string()],
            )
            .expect("older checkpoint");
            tx.commit().expect("commit");
        }

        fn stored(
            &self,
            message: MessageId,
            character: CharacterId,
        ) -> Vec<GroupPersonaRelationship> {
            let stored: String = self
                .database
                .connection()
                .expect("connection")
                .query_row(
                    "SELECT persona_relationships_json FROM group_companion_checkpoints
                      WHERE conversation_id = ?1 AND message_id = ?2 AND character_id = ?3",
                    params![
                        self.conversation.to_string(),
                        message.to_string(),
                        character.to_string()
                    ],
                    |row| row.get(0),
                )
                .expect("stored checkpoint");
            serde_json::from_str(&stored).expect("persona relationships")
        }
    }

    /// The calculation older versions stored checkpoints with: feelings decayed by the time since the member's last message.
    pub(crate) fn stored_group_event(
        members: &[GroupCompanionMember<'_>],
        states: &mut BTreeMap<CharacterId, GroupCompanionMemberState>,
        event: &GroupCompanionEvent,
    ) -> Vec<GroupCompanionCheckpoint> {
        let mut checkpoints = Vec::new();
        for member in members
            .iter()
            .filter(|member| event.present.contains(&member.character_id))
        {
            let (character_id, config) = (member.character_id, member.config);
            let state = states
                .entry(character_id)
                .or_insert_with(|| initial_group_member_state(config));
            let mut effects = Vec::new();
            let speaker = GroupCompanionAuthor::Member { character_id };
            if event.author != speaker {
                let addressed = event.addressed.contains(&character_id);
                let (counterpart, persona, target) = match event.author {
                    GroupCompanionAuthor::Persona { persona_id } => (
                        None,
                        persona_id,
                        GroupCompanionTarget::Persona { persona_id },
                    ),
                    GroupCompanionAuthor::Member { character_id } => (
                        Some(character_id),
                        None,
                        GroupCompanionTarget::Character { character_id },
                    ),
                };
                let before = group_member_runtime_state(state, counterpart, persona, config);
                let input = if addressed {
                    event.relationship_delta.clone()
                } else {
                    RelationshipDelta::default()
                };
                let (relationship, delta) = older_relationship_turn(
                    &decayed_by_time(&before, event.at).relationship_state,
                    &config.relationship_defaults,
                    &input,
                    event.at,
                );
                state.emotional_state.updated_at = event.at;
                match counterpart {
                    _ if !addressed => {}
                    None => lettuce_companions::upsert_group_persona_relationship(
                        &mut state.persona_relationships,
                        persona,
                        relationship,
                    ),
                    Some(target_character_id) => {
                        let list = &mut state.member_relationships;
                        list.retain(|entry| entry.target_character_id != target_character_id);
                        list.push(GroupMemberRelationship {
                            target_character_id,
                            state: relationship,
                        });
                        list.sort_by_key(|entry| entry.target_character_id);
                    }
                }
                effects.push(GroupCompanionEffect {
                    reason: if addressed {
                        GroupCompanionEffectReason::Addressed
                    } else {
                        GroupCompanionEffectReason::Witnessed
                    },
                    social_event: None,
                    emotion_delta: CompanionEmotionDelta::default(),
                    relationship_change: addressed
                        .then_some(GroupCompanionRelationshipChange { target, delta }),
                    signal_changes: CompanionSignalChanges::default(),
                    by_user: false,
                });
            }
            checkpoints.push(GroupCompanionCheckpoint {
                message_id: event.message_id,
                character_id,
                source: event.source.clone(),
                emotional_state: state.emotional_state.clone(),
                member_relationships: state.member_relationships.clone(),
                persona_relationships: state.persona_relationships.clone(),
                effects,
                created_at: event.at,
            });
        }
        checkpoints
    }

    fn decayed_by_time(
        state: &CompanionRuntimeState,
        now: TimestampMillis,
    ) -> CompanionRuntimeState {
        let minutes = if state.updated_at == TimestampMillis::UNIX_EPOCH || now <= state.updated_at
        {
            0.0
        } else {
            (now.get() - state.updated_at.get()) as f64 / 60_000.0
        };
        let mut next = state.clone();
        let relationship = &mut next.relationship_state;
        relationship.tension = (relationship.tension * (-minutes / 90.0).exp()).clamp(0.0, 1.0);
        relationship.stability = (relationship.stability
            + (0.55 - relationship.tension) * 0.02
            + (minutes / 180.0).min(0.05))
        .clamp(0.0, 1.0);
        next
    }

    /// An older chat that owns its relationships, played to learn what each checkpoint must hold.
    pub(crate) struct Play {
        members: Vec<(CharacterId, CompanionSoulConfig)>,
        states: BTreeMap<CharacterId, GroupCompanionMemberState>,
    }

    impl Play {
        fn turn(
            &mut self,
            chat: &Chat<'_>,
            message: MessageId,
            author: GroupCompanionAuthor,
            addressed: &[CharacterId],
            label: &str,
            at: i64,
        ) -> Vec<GroupCompanionCheckpoint> {
            let members: Vec<GroupCompanionMember<'_>> = self
                .members
                .iter()
                .map(|(character_id, config)| GroupCompanionMember {
                    character_id: *character_id,
                    config,
                })
                .collect();
            let checkpoints = stored_group_event(
                &members,
                &mut self.states,
                &GroupCompanionEvent {
                    message_id: message,
                    source: GroupCompanionMessageSource {
                        revision_id: None,
                        candidate_id: None,
                    },
                    author,
                    present: self.members.iter().map(|(id, _)| *id).collect(),
                    addressed: addressed.to_vec(),
                    relationship_delta: older_relationship_delta(label),
                    at: TimestampMillis::new(at),
                },
            );
            chat.store(message, &checkpoints);
            checkpoints
        }
    }

    fn migrate(database: &Database) {
        let mut connection = database.connection().expect("connection");
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("transaction");
        run(&tx).expect("migration");
        run(&tx).expect("a second run changes nothing");
        tx.commit().expect("commit");
    }

    fn assert_same(actual: &[GroupPersonaRelationship], expected: &[GroupPersonaRelationship]) {
        assert_eq!(
            actual.len(),
            expected.len(),
            "{actual:?} against {expected:?}"
        );
        for (actual, expected) in actual.iter().zip(expected) {
            assert_eq!(actual.persona_id, expected.persona_id);
            let (actual, expected) = (&actual.state, &expected.state);
            for (actual, expected) in [
                (actual.closeness, expected.closeness),
                (actual.trust, expected.trust),
                (actual.affection, expected.affection),
                (actual.tension, expected.tension),
                (actual.stability, expected.stability),
            ] {
                assert!(
                    (actual - expected).abs() < 1e-9,
                    "{actual} against {expected}"
                );
            }
            assert_eq!(actual.interaction_count, expected.interaction_count);
            assert_eq!(actual.last_interaction_at, expected.last_interaction_at);
        }
    }

    fn assert_all_same(chat: &Chat<'_>, expected: &[GroupCompanionCheckpoint]) {
        for checkpoint in expected {
            assert_same(
                &chat.stored(checkpoint.message_id, checkpoint.character_id),
                &checkpoint.persona_relationships,
            );
        }
    }

    fn social_effect(delta: RelationshipDelta) -> GroupCompanionEffect {
        GroupCompanionEffect {
            reason: GroupCompanionEffectReason::SocialEvent,
            social_event: Some("apology".into()),
            emotion_delta: CompanionEmotionDelta::default(),
            relationship_change: Some(GroupCompanionRelationshipChange {
                target: GroupCompanionTarget::Persona { persona_id: None },
                delta,
            }),
            signal_changes: CompanionSignalChanges::default(),
            by_user: false,
        }
    }

    fn carrying_checkpoint(
        message: MessageId,
        character: CharacterId,
        effects: Vec<GroupCompanionEffect>,
    ) -> GroupCompanionCheckpoint {
        GroupCompanionCheckpoint {
            message_id: message,
            character_id: character,
            source: GroupCompanionMessageSource {
                revision_id: None,
                candidate_id: None,
            },
            emotional_state: initial_group_member_state(&CompanionSoulConfig::default())
                .emotional_state,
            member_relationships: Vec::new(),
            persona_relationships: Vec::new(),
            effects,
            created_at: TimestampMillis::new(10),
        }
    }

    #[test]
    fn every_checkpoint_gets_the_relationship_the_chats_own_effects_produce() {
        let database = Database::open_in_memory_before_migration(73).expect("database");
        let ada = companion(&database, "Ada", warm_config());
        let bea = companion(&database, "Bea", CompanionSoulConfig::default());
        let first_persona = Some(PersonaId::new());
        let second_persona = Some(PersonaId::new());
        let chat = Chat::new(&database, &[ada, bea], first_persona, None);
        let mut play = Play {
            members: vec![(ada, warm_config()), (bea, CompanionSoulConfig::default())],
            states: BTreeMap::new(),
        };
        let mut expected = Vec::new();
        let mut parent = None;
        let mut path = Vec::new();
        let turns: [(GroupCompanionAuthor, &[CharacterId], &str, i64); 6] = [
            (
                GroupCompanionAuthor::Persona {
                    persona_id: first_persona,
                },
                &[ada],
                "love",
                60_000,
            ),
            (
                GroupCompanionAuthor::Member { character_id: bea },
                &[ada],
                "caring",
                400_000,
            ),
            (
                GroupCompanionAuthor::Persona {
                    persona_id: second_persona,
                },
                &[ada, bea],
                "anger",
                2_000_000,
            ),
            (
                GroupCompanionAuthor::Member { character_id: ada },
                &[bea],
                "love",
                2_100_000,
            ),
            (
                GroupCompanionAuthor::Persona {
                    persona_id: first_persona,
                },
                &[ada],
                "anger",
                9_000_000,
            ),
            (
                GroupCompanionAuthor::Persona {
                    persona_id: first_persona,
                },
                &[bea],
                "love",
                9_500_000,
            ),
        ];
        for (author, addressed, label, at) in turns {
            let speaker = match author {
                GroupCompanionAuthor::Member { character_id } => Some(character_id),
                GroupCompanionAuthor::Persona { .. } => None,
            };
            let message = chat.message(chat.root, parent, speaker, at);
            expected.extend(play.turn(&chat, message, author, addressed, label, at));
            parent = Some(message);
            path.push(message);
        }
        migrate(&database);

        assert_all_same(&chat, &expected);
        let last = |character: CharacterId| {
            expected
                .iter()
                .rev()
                .find(|checkpoint| checkpoint.character_id == character)
                .expect("checkpoint")
        };
        let ada_last = last(ada);
        // Both personas, each with its own turns; the baseline is Ada's own.
        assert_eq!(ada_last.persona_relationships.len(), 2);
        let toward_first =
            group_persona_relationship(&ada_last.persona_relationships, first_persona)
                .expect("first persona");
        assert_eq!(toward_first.interaction_count, 2);
        assert_ne!(toward_first, &initial_group_relationship(&warm_config()));
        assert_eq!(
            group_persona_relationship(&ada_last.persona_relationships, second_persona)
                .expect("second persona")
                .interaction_count,
            1
        );
        let migrated = chat.stored(ada_last.message_id, ada);
        let migrated_first =
            group_persona_relationship(&migrated, first_persona).expect("migrated first persona");
        assert!(migrated_first.trust < 0.9);
        assert_eq!(migrated_first.interaction_count, 2);
        // Bea was addressed by a member in between; that never reaches a persona relationship.
        assert!(chat.stored(path[1], bea).is_empty());
        assert_eq!(chat.stored(path[3], bea).len(), 1);
        // A checkpoint without an effect of its own carries its predecessor's state.
        assert_same(&chat.stored(path[1], ada), &chat.stored(path[0], ada));

        // The runtime reads the migrated state.
        let latest = OlderGroupReads::latest_checkpoints(&database, chat.conversation, &path)
            .expect("latest checkpoints");
        assert_eq!(latest.len(), 2);
        for checkpoint in latest {
            checkpoint.validate().expect("valid checkpoint");
            assert_same(
                &checkpoint.persona_relationships,
                &last(checkpoint.character_id).persona_relationships,
            );
            let state = GroupCompanionMemberState::from(checkpoint.clone());
            let config = if checkpoint.character_id == ada {
                warm_config()
            } else {
                CompanionSoulConfig::default()
            };
            assert_same(
                &[GroupPersonaRelationship {
                    persona_id: first_persona,
                    state: state.persona_relationship(first_persona, &config),
                }],
                &[GroupPersonaRelationship {
                    persona_id: first_persona,
                    state: play.states[&checkpoint.character_id]
                        .persona_relationship(first_persona, &config),
                }],
            );
        }
    }

    #[test]
    fn branches_with_a_common_start_each_get_their_own_continuation() {
        let database = Database::open_in_memory_before_migration(73).expect("database");
        let ada = companion(&database, "Ada", CompanionSoulConfig::default());
        let chat = Chat::new(&database, &[ada], None, None);
        let persona = GroupCompanionAuthor::Persona { persona_id: None };
        let mut play = Play {
            members: vec![(ada, CompanionSoulConfig::default())],
            states: BTreeMap::new(),
        };
        let first = chat.message(chat.root, None, None, 60_000);
        let mut common = play.turn(&chat, first, persona, &[ada], "love", 60_000);
        let second = chat.message(chat.root, Some(first), None, 120_000);
        common.extend(play.turn(&chat, second, persona, &[ada], "love", 120_000));
        let at_fork = play.states.clone();
        let third = chat.message(chat.root, Some(second), None, 600_000);
        let main = play.turn(&chat, third, persona, &[ada], "anger", 600_000);
        let branch = chat.fork(second);
        let mut side_play = Play {
            members: vec![(ada, CompanionSoulConfig::default())],
            states: at_fork,
        };
        let side_first = chat.message(branch, Some(second), None, 700_000);
        let mut side = side_play.turn(&chat, side_first, persona, &[ada], "love", 700_000);
        let side_second = chat.message(branch, Some(side_first), None, 800_000);
        side.extend(side_play.turn(&chat, side_second, persona, &[ada], "love", 800_000));
        // A deleted branch and a deleted message are not on any path.
        let dead = chat.fork(first);
        let dead_message = chat.message(dead, Some(first), None, 900_000);
        chat.store(
            dead_message,
            &[carrying_checkpoint(
                dead_message,
                ada,
                vec![social_effect(RelationshipDelta {
                    trust: 0.5,
                    ..RelationshipDelta::default()
                })],
            )],
        );
        let after_dead = chat.message(dead, Some(dead_message), None, 950_000);
        chat.store(
            after_dead,
            &[carrying_checkpoint(after_dead, ada, Vec::new())],
        );
        {
            let connection = database.connection().expect("connection");
            connection
                .execute(
                    "UPDATE conversation_messages SET visibility = 'tombstoned' WHERE id = ?1",
                    [dead_message.to_string()],
                )
                .expect("deleted message");
            connection
                .execute(
                    "UPDATE conversation_branches SET status = 'tombstoned' WHERE id = ?1",
                    [dead.to_string()],
                )
                .expect("deleted branch");
        }

        migrate(&database);

        assert_all_same(&chat, &common);
        assert_all_same(&chat, &main);
        assert_all_same(&chat, &side);
        assert_eq!(chat.stored(third, ada)[0].state.interaction_count, 3);
        assert_eq!(chat.stored(side_second, ada)[0].state.interaction_count, 4);
        assert_ne!(chat.stored(third, ada), chat.stored(side_first, ada));
        assert!(chat.stored(dead_message, ada).is_empty());
        // What follows a deleted message continues from the last message before it.
        assert_same(&chat.stored(after_dead, ada), &chat.stored(first, ada));
        for (path, expected) in [
            (vec![first, second, third], &main),
            (vec![first, second, side_first, side_second], &side),
        ] {
            let latest = OlderGroupReads::latest_checkpoints(&database, chat.conversation, &path)
                .expect("latest checkpoints");
            assert_same(
                &latest[0].persona_relationships,
                &expected.last().expect("checkpoint").persona_relationships,
            );
        }
    }

    #[test]
    fn a_social_event_without_a_persona_goes_to_the_persona_of_the_chat() {
        let database = Database::open_in_memory_before_migration(73).expect("database");
        let ada = companion(&database, "Ada", CompanionSoulConfig::default());
        let launch_persona = PersonaId::new();
        let current_persona = PersonaId::new();
        let launched = Chat::new(&database, &[ada], Some(launch_persona), None);
        let switched = Chat::new(&database, &[ada], Some(launch_persona), None);
        switched.settings(
            "persona_provenance, persona_json",
            &format!(
                "'current_override', '{}'",
                serde_json::json!({"format_version": 1, "value": {"source_id": current_persona}})
            ),
        );
        let unset = Chat::new(&database, &[ada], Some(launch_persona), None);
        unset.settings("persona_provenance", "'disabled'");
        let delta = RelationshipDelta {
            trust: 0.2,
            tension: -0.5,
            ..RelationshipDelta::default()
        };
        let mut messages = Vec::new();
        for chat in [&launched, &switched, &unset] {
            let first = chat.message(chat.root, None, None, 10);
            chat.store(
                first,
                &[carrying_checkpoint(
                    first,
                    ada,
                    vec![social_effect(delta.clone())],
                )],
            );
            let second = chat.message(chat.root, Some(first), None, 20);
            chat.store(second, &[carrying_checkpoint(second, ada, Vec::new())]);
            messages.push((first, second));
        }

        migrate(&database);

        let baseline = initial_group_relationship(&CompanionSoulConfig::default());
        for (chat, persona, (first, second)) in [
            (&launched, Some(launch_persona), messages[0]),
            (&switched, Some(current_persona), messages[1]),
            (&unset, None, messages[2]),
        ] {
            let expected = [GroupPersonaRelationship {
                persona_id: persona,
                state: RelationshipState {
                    trust: baseline.trust + 0.2,
                    tension: 0.0,
                    ..baseline.clone()
                },
            }];
            assert_same(&chat.stored(first, ada), &expected);
            assert_same(&chat.stored(second, ada), &expected);
        }
    }

    #[test]
    fn unreadable_effects_and_settings_do_not_stop_the_step() {
        let database = Database::open_in_memory_before_migration(73).expect("database");
        let ada = companion(&database, "Ada", CompanionSoulConfig::default());
        let bea = companion(&database, "Bea", warm_config());
        let chat = Chat::new(&database, &[ada, bea], None, None);
        let delta = RelationshipDelta {
            trust: 0.2,
            ..RelationshipDelta::default()
        };
        let first = chat.message(chat.root, None, None, 10);
        chat.store(
            first,
            &[
                carrying_checkpoint(first, ada, vec![social_effect(delta.clone())]),
                carrying_checkpoint(first, bea, vec![social_effect(delta.clone())]),
            ],
        );
        let second = chat.message(chat.root, Some(first), None, 20);
        chat.store(
            second,
            &[
                carrying_checkpoint(second, ada, vec![social_effect(delta.clone())]),
                carrying_checkpoint(second, bea, vec![social_effect(delta.clone())]),
            ],
        );
        {
            let connection = database.connection().expect("connection");
            connection
                .execute(
                    "UPDATE group_companion_effects SET effect_json = '{\"relationship_change\":7}'
                      WHERE message_id = ?1 AND character_id = ?2",
                    params![second.to_string(), ada.to_string()],
                )
                .expect("unreadable effect");
            connection
                .execute(
                    "UPDATE characters SET defaults_json = '{}' WHERE id = ?1",
                    [bea.to_string()],
                )
                .expect("unreadable settings");
            assert!(
                crate::catalog::character_adapter::load_character_details(&connection, bea)
                    .is_err()
            );
        }

        migrate(&database);

        // Ada's history cannot be followed in this chat, so her checkpoints stay as they were.
        assert!(chat.stored(first, ada).is_empty());
        assert!(chat.stored(second, ada).is_empty());
        // Bea is recomputed from the default baseline her unreadable settings stand for.
        let baseline = initial_group_relationship(&CompanionSoulConfig::default());
        assert_same(
            &chat.stored(second, bea),
            &[GroupPersonaRelationship {
                persona_id: None,
                state: RelationshipState {
                    trust: baseline.trust + 0.4,
                    ..baseline
                },
            }],
        );
    }

    #[test]
    fn a_member_without_a_soul_in_the_chat_gets_the_characters_soul() {
        let database = Database::open_in_memory_before_migration(73).expect("database");
        let ada = companion(&database, "Ada", CompanionSoulConfig::default());
        let bea = companion(&database, "Bea", CompanionSoulConfig::default());
        let chat = Chat::new(&database, &[ada, bea], None, None);
        let facts = |scope: &str, character: CharacterId| -> Vec<(String, String)> {
            let connection = database.connection().expect("connection");
            let mut statement = connection
                .prepare(
                    "SELECT id, value FROM companion_soul_facts
                      WHERE character_id = ?1 AND scope = ?2 ORDER BY ordinal",
                )
                .expect("statement");
            statement
                .query_map(params![character.to_string(), scope], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .expect("facts")
                .collect::<Result<Vec<_>, _>>()
                .expect("fact rows")
        };
        {
            let connection = database.connection().expect("connection");
            for character in [ada, bea] {
                connection
                    .execute(
                        "INSERT OR IGNORE INTO companion_soul_states (character_id, scope, revision, created_at, updated_at) VALUES (?1, '', 1, 1, 1)",
                        [character.to_string()],
                    )
                    .expect("character soul");
                connection
                    .execute(
                        "INSERT INTO companion_soul_facts (character_id, scope, id, ordinal, category, value, kind, policy, slot, confidence, evidence_count, weight, valid_from, locked, created_at)
                         VALUES (?1, '', 'grown', 99, 'traits', 'Learned to juggle', 'add', 'current', 'juggling', 0.5, 1, 0.5, 1, 0, 1)",
                        [character.to_string()],
                    )
                    .expect("grown fact");
                connection
                    .execute(
                        "INSERT INTO companion_soul_fact_sources (character_id, scope, fact_id, ordinal, memory_id) VALUES (?1, '', 'grown', 0, 'memory')",
                        [character.to_string()],
                    )
                    .expect("fact source");
                connection
                    .execute(
                        "INSERT INTO companion_soul_fact_supersedes (character_id, scope, fact_id, ordinal, superseded_fact_id) VALUES (?1, '', 'grown', 0, 'older')",
                        [character.to_string()],
                    )
                    .expect("fact supersedes");
            }
            connection
                .execute(
                    "INSERT INTO companion_soul_states (character_id, scope, revision, created_at, updated_at) VALUES (?1, ?2, 3, 1, 1)",
                    params![bea.to_string(), chat.conversation.to_string()],
                )
                .expect("own soul");
            connection
                .execute(
                    "INSERT INTO companion_soul_facts (character_id, scope, id, ordinal, category, value, kind, policy, slot, confidence, evidence_count, weight, valid_from, locked, created_at)
                     VALUES (?1, ?2, 'own', 98, 'traits', 'Whistles here', 'add', 'current', 'whistling', 0.5, 1, 0.5, 1, 0, 1)",
                    params![bea.to_string(), chat.conversation.to_string()],
                )
                .expect("own fact");
        }
        let scope = chat.conversation.to_string();

        migrate(&database);

        assert_eq!(facts(&scope, ada), facts("", ada));
        assert!(facts(&scope, ada).contains(&("grown".to_owned(), "Learned to juggle".to_owned())));
        assert_eq!(
            facts(&scope, bea),
            [("own".to_owned(), "Whistles here".to_owned())]
        );
        let connection = database.connection().expect("connection");
        let count = |table: &str, character: CharacterId| -> i64 {
            connection
                .query_row(
                    &format!("SELECT count(*) FROM {table} WHERE character_id = ?1 AND scope = ?2"),
                    params![character.to_string(), scope],
                    |row| row.get(0),
                )
                .expect("count")
        };
        assert_eq!(count("companion_soul_fact_sources", ada), 1);
        assert_eq!(count("companion_soul_fact_supersedes", ada), 1);
        assert_eq!(count("companion_soul_fact_sources", bea), 0);
        let revision = |character: CharacterId| -> i64 {
            connection
                .query_row(
                    "SELECT revision FROM companion_soul_states WHERE character_id = ?1 AND scope = ?2",
                    params![character.to_string(), scope],
                    |row| row.get(0),
                )
                .expect("revision")
        };
        assert_eq!(revision(ada), 1);
        assert_eq!(revision(bea), 3);
        drop(connection);
        let soul = lettuce_companions::SoulRepository::get(
            &database,
            lettuce_companions::SoulOwner {
                character_id: ada,
                conversation_id: chat.conversation,
            },
        )
        .expect("read soul")
        .expect("chat soul");
        assert!(soul.facts.iter().any(|fact| fact.id == "grown"));
    }

    /// The old app read the character's Soul in a group chat while growth was shared, also when the chat still had a Soul from an unshared period.
    #[test]
    fn an_own_soul_from_an_unshared_period_gives_way_to_newer_shared_growth() {
        let database = Database::open_in_memory_before_migration(73).expect("database");
        let stale = companion(&database, "Ada", CompanionSoulConfig::default());
        let private = companion(&database, "Bea", CompanionSoulConfig::default());
        crate::companion_chat_state_migration::write_stored_soul_keys(
            &database.connection().expect("connection"),
            &private.to_string(),
            r#""shareSoulGrowthAcrossChats":false"#,
        );
        let current = companion(&database, "Cas", CompanionSoulConfig::default());
        let chat = Chat::new(&database, &[stale, private, current], None, None);
        let scope = chat.conversation.to_string();
        let soul = |character: CharacterId, scope: &str, updated_at: i64, fact: &str| {
            let connection = database.connection().expect("connection");
            connection
                .execute(
                    "INSERT INTO companion_soul_states (character_id, scope, revision, created_at, updated_at)
                     VALUES (?1, ?2, 1, 1, ?3)
                     ON CONFLICT(character_id, scope) DO UPDATE SET updated_at = excluded.updated_at",
                    params![character.to_string(), scope, updated_at],
                )
                .expect("soul");
            connection
                .execute(
                    "INSERT INTO companion_soul_facts (character_id, scope, id, ordinal, category, value, kind, policy, slot, confidence, evidence_count, weight, valid_from, locked, created_at)
                     VALUES (?1, ?2, ?3, 90 + ?4, 'traits', ?3, 'add', 'current', ?3, 0.5, 1, 0.5, 1, 0, 1)",
                    params![character.to_string(), scope, fact, updated_at],
                )
                .expect("fact");
        };
        let grown = |character: CharacterId| -> Vec<String> {
            let connection = database.connection().expect("connection");
            let mut statement = connection
                .prepare(
                    "SELECT id FROM companion_soul_facts
                      WHERE character_id = ?1 AND scope = ?2 AND ordinal >= 90 ORDER BY id",
                )
                .expect("statement");
            statement
                .query_map(params![character.to_string(), scope], |row| row.get(0))
                .expect("facts")
                .collect::<Result<_, _>>()
                .expect("fact rows")
        };
        for character in [stale, private, current] {
            soul(character, "", 5, "shared");
        }
        // Each chat Soul stems from a time its character did not share; only Cas' was touched after the shared one.
        soul(stale, &scope, 3, "unshared");
        soul(private, &scope, 3, "unshared");
        soul(current, &scope, 7, "unshared");

        migrate(&database);

        assert_eq!(grown(stale), ["shared"]);
        assert_eq!(grown(private), ["unshared"]);
        assert_eq!(grown(current), ["unshared"]);
        let read = lettuce_companions::SoulRepository::get(
            &database,
            lettuce_companions::SoulOwner {
                character_id: stale,
                conversation_id: chat.conversation,
            },
        )
        .expect("read soul")
        .expect("chat soul");
        assert!(read.facts.iter().any(|fact| fact.id == "shared"));
        assert_eq!(read.revision.get(), 2);

        // What the chat grows after the takeover stays when the step meets the chat again.
        soul(stale, &scope, 9, "later");
        migrate(&database);
        assert_eq!(grown(stale), ["later", "shared"]);
        let mut connection = database.connection().expect("connection");
        let tx = connection.transaction().expect("transaction");
        // A restore or an import calls this only while these switches are staged.
        tx.execute_batch("CREATE TEMP TABLE companion_memory_switches (owner_id TEXT PRIMARY KEY, personal_memories INTEGER)")
            .expect("staged switches");
        adopt_shared_in(&tx, chat.conversation).expect("adopt");
        tx.commit().expect("commit");
        drop(connection);
        assert_eq!(grown(stale), ["later", "shared"]);
    }

    /// A member whose memories cannot be copied keeps its pool from being deleted; the others and the start go on.
    #[test]
    fn a_member_that_cannot_take_its_pool_along_does_not_stop_the_step() {
        let database = Database::open_in_memory_before_migration(73).expect("database");
        let stuck = companion(&database, "Ada", CompanionSoulConfig::default());
        let sound = companion(&database, "Bea", CompanionSoulConfig::default());
        let chat = Chat::new(&database, &[stuck, sound], None, None);
        chat.settings(
            "persona_provenance, companion_mode, companion_personal_memories",
            "'launch_inherited', 1, 1",
        );
        let pools = [(stuck, "Stuck fact"), (sound, "Sound fact")].map(|(character, text)| {
            let pool = MemorySpaceId::new();
            let connection = database.connection().expect("connection");
            connection
                .execute("INSERT INTO memory_spaces (id, revision) VALUES (?1, 1)", [pool.to_string()])
                .expect("pool space");
            connection
                .execute(
                    "INSERT INTO companion_memory_pools (character_id, space_id) VALUES (?1, ?2)",
                    params![character.to_string(), pool.to_string()],
                )
                .expect("pool");
            connection
                .execute(
                    "INSERT INTO memory_items (space_id, id, short_id, ordinal, origin, text, supersedes_json, is_cold, is_pinned, importance, persistence_importance, prompt_importance, volatility, access_count, created_at, last_accessed_at)
                     VALUES (?1, ?2, 7, 0, 'model', ?3, '[1]', 0, 0, 5000, 5000, 5000, 0, 0, 1, 1)",
                    params![pool.to_string(), MemoryId::new().to_string(), text],
                )
                .expect("pool item");
            pool
        });
        let mut connection = database.connection().expect("connection");
        connection
            .execute_batch(
                "CREATE TRIGGER fail_copy BEFORE INSERT ON memory_items WHEN NEW.text = 'Stuck fact'
                 BEGIN SELECT RAISE(ABORT, 'simulated failure'); END",
            )
            .expect("failure");
        let tx = connection.transaction().expect("transaction");

        run(&tx).expect("the start is never blocked");

        let list = |sql: &str| -> Vec<String> {
            tx.prepare(sql)
                .expect("statement")
                .query_map([], |row| row.get(0))
                .expect("rows")
                .collect::<Result<_, _>>()
                .expect("texts")
        };
        assert_eq!(
            list(
                "SELECT item.text || item.supersedes_json FROM memory_items item
                   JOIN group_companion_memory_spaces own ON own.space_id = item.space_id"
            ),
            ["Sound fact[]"]
        );
        assert_eq!(
            list("SELECT space_id FROM temp.companion_memory_kept_pools"),
            [pools[0].to_string()]
        );
    }

    #[test]
    fn the_pool_is_copied_into_the_perspective_space_of_a_member_that_read_it() {
        let database = Database::open_in_memory_before_migration(73).expect("database");
        let ada = companion(&database, "Ada", CompanionSoulConfig::default());
        let private = companion(&database, "Bea", CompanionSoulConfig::default());
        state_stored_sharing(&database, private, false);
        let stated = companion(&database, "Cas", CompanionSoulConfig::default());
        state_stored_sharing(&database, stated, true);
        let unreadable = companion(&database, "Dee", CompanionSoulConfig::default());
        crate::companion_chat_state_migration::write_stored_soul_keys(
            &database.connection().expect("connection"),
            &unreadable.to_string(),
            r#""notAField":1,"shareMemoryAcrossChats":false"#,
        );
        let group = GroupId::new();
        database
            .connection()
            .expect("connection")
            .execute(
                "INSERT INTO groups (id,status,name,normalized_name,chat_mode,persona_selection_kind,speaker_selection,memory_policy,disable_character_lorebooks,presentation_json,revision,created_at,updated_at,companion_mode) VALUES (?1,'active','Cast','cast','roleplay','inherit','heuristic','manual',1,'{\"format_version\":1,\"value\":{}}',1,1,1,1)",
                [group.to_string()],
            )
            .expect("group");
        // Companion mode and personal memories from the group, from the chat, or switched off.
        let by_group = Chat::new(
            &database,
            &[ada, private, stated, unreadable],
            None,
            Some(group),
        );
        let by_chat = Chat::new(&database, &[ada], None, None);
        by_chat.settings(
            "persona_provenance, companion_mode, companion_personal_memories",
            "'launch_inherited', 1, 1",
        );
        let mode_off = Chat::new(&database, &[ada], None, Some(group));
        mode_off.settings(
            "persona_provenance, companion_mode",
            "'launch_inherited', 0",
        );
        let memories_off = Chat::new(&database, &[ada], None, Some(group));
        memories_off.settings(
            "persona_provenance, companion_personal_memories",
            "'launch_inherited', 0",
        );
        let first = by_group.message(by_group.root, None, None, 10);
        let fork = by_group.fork(first);
        let dead = by_group.fork(first);
        let existing = MemorySpaceId::new();
        let mut pool_items = Vec::new();
        {
            let connection = database.connection().expect("connection");
            connection
                .execute(
                    "UPDATE conversation_branches SET status = 'tombstoned' WHERE id = ?1",
                    [dead.to_string()],
                )
                .expect("deleted branch");
            connection
                .execute(
                    "INSERT INTO memory_spaces (id, revision) VALUES (?1, 1)",
                    [existing.to_string()],
                )
                .expect("existing space");
            connection
                .execute(
                    "INSERT INTO group_companion_memory_spaces (conversation_id, branch_id, character_id, space_id) VALUES (?1, ?2, ?3, ?4)",
                    params![by_group.conversation.to_string(), by_group.root.to_string(), ada.to_string(), existing.to_string()],
                )
                .expect("existing perspective space");
            connection
                .execute(
                    "INSERT INTO memory_items (space_id, id, short_id, ordinal, origin, text, supersedes_json, is_cold, is_pinned, importance, persistence_importance, prompt_importance, volatility, access_count, created_at, last_accessed_at)
                     VALUES (?1, ?2, 7, 0, 'model', 'Saw the lake', '[]', 0, 0, 5000, 5000, 5000, 0, 0, 1, 1)",
                    params![existing.to_string(), MemoryId::new().to_string()],
                )
                .expect("perspective item");
            for character in [ada, private, stated, unreadable] {
                let pool = MemorySpaceId::new();
                connection
                    .execute(
                        "INSERT INTO memory_spaces (id, revision) VALUES (?1, 1)",
                        [pool.to_string()],
                    )
                    .expect("pool space");
                connection
                    .execute(
                        "INSERT INTO companion_memory_pools (character_id, space_id) VALUES (?1, ?2)",
                        params![character.to_string(), pool.to_string()],
                    )
                    .expect("pool");
                for (ordinal, text) in ["Likes green tea", "Fears thunder"].into_iter().enumerate()
                {
                    let item = MemoryId::new();
                    connection
                        .execute(
                            "INSERT INTO memory_items (space_id, id, short_id, ordinal, origin, text, supersedes_json, is_cold, is_pinned, importance, persistence_importance, prompt_importance, volatility, access_count, created_at, last_accessed_at)
                             VALUES (?1, ?2, ?3, ?4, 'model', ?5, '[]', 0, 0, 5000, 5000, 5000, 0, 0, 1, 1)",
                            params![pool.to_string(), item.to_string(), 7 + i64::try_from(ordinal).expect("ordinal"), i64::try_from(ordinal).expect("ordinal"), text],
                        )
                        .expect("pool item");
                    if character == ada {
                        pool_items.push(item);
                    }
                }
            }
        }
        let texts = |chat: &Chat<'_>,
                     branch: ConversationBranchId,
                     character: CharacterId|
         -> Option<Vec<String>> {
            let space = lettuce_companions::GroupCompanionRepository::perspective_space(
                &database,
                chat.conversation,
                branch,
                character,
            )
            .expect("perspective space")?;
            let memory = lettuce_memory::MemoryRepository::get(&database, space)
                .expect("read space")
                .expect("space");
            Some(memory.items.into_iter().map(|item| item.text).collect())
        };
        let total = || -> i64 {
            database
                .connection()
                .expect("connection")
                .query_row("SELECT count(*) FROM memory_items", [], |row| row.get(0))
                .expect("count")
        };

        migrate(&database);
        let after_first = total();
        migrate(&database);
        assert_eq!(total(), after_first);

        let pool_texts = vec!["Likes green tea".to_owned(), "Fears thunder".to_owned()];
        let mut with_own = vec!["Saw the lake".to_owned()];
        with_own.extend(pool_texts.clone());
        assert_eq!(texts(&by_group, by_group.root, ada), Some(with_own));
        assert_eq!(texts(&by_group, fork, ada), Some(pool_texts.clone()));
        assert_eq!(texts(&by_group, dead, ada), None);
        assert_eq!(texts(&by_group, by_group.root, private), None);
        // A stated true shares like an unstated switch, and so do settings that cannot be read.
        assert_eq!(
            texts(&by_group, by_group.root, stated),
            Some(pool_texts.clone())
        );
        assert_eq!(
            texts(&by_group, by_group.root, unreadable),
            Some(pool_texts.clone())
        );
        assert_eq!(texts(&by_chat, by_chat.root, ada), Some(pool_texts));
        assert_eq!(texts(&mode_off, mode_off.root, ada), None);
        assert_eq!(texts(&memories_off, memories_off.root, ada), None);
        // The copies carry ids that follow from chat, branch, member and pool item; the pool keeps its own.
        let connection = database.connection().expect("connection");
        for item in &pool_items {
            let copied = copied_memory_id(
                &by_group.conversation.to_string(),
                &fork.to_string(),
                &ada.to_string(),
                &item.to_string(),
            );
            let found: i64 = connection
                .query_row(
                    "SELECT count(*) FROM memory_items WHERE id IN (?1, ?2)",
                    params![copied, item.to_string()],
                    |row| row.get(0),
                )
                .expect("copy and original");
            assert_eq!(found, 2);
        }
    }
}
