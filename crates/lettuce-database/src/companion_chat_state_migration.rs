//! Migration 0067: a 1:1 companion chat owns its relationship, its Soul and its memory.
//!
//! Until now a companion could share all three across its chats. This step hands every
//! existing 1:1 chat the state it has at this moment, so nothing is lost when the shared
//! sources stop feeding it: the relationship is pinned on the chat's log, the shared Soul is
//! copied into the chat, and the companion's memory pool is copied into the chat's own
//! memory. Group chats are not touched; the shared rows stay for them.
//!
//! Like migration 0061 this is a standalone, frozen copy: it does not call runtime code that
//! will change, only the character loader and the emotion baseline of the stable crates.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use lettuce_companions::{
    CompanionRuntimeState, CompanionTurnEffectSeed, RelationshipState, initial_runtime_state,
};
use lettuce_types::{
    CharacterId, ConversationBranchId, ConversationId, MemorySpaceId, MessageId, TimestampMillis,
};
use rusqlite::{OptionalExtension, Transaction, params};

use crate::DatabaseError;

/// Stable identity for the migration ledger; bump only on a deliberate change to what this routine produces.
pub(crate) const TAG: &str = "companion-chat-owned-state-v1";

fn storage(error: impl std::fmt::Debug) -> DatabaseError {
    DatabaseError::DataMigration(format!("{error:?}"))
}

fn parse_id<T: FromStr>(value: String) -> Result<T, DatabaseError> {
    value.parse().map_err(|_| storage(value))
}

pub(crate) fn run(transaction: &Transaction<'_>) -> Result<(), DatabaseError> {
    let chats = direct_chats(transaction)?;
    let mut sharing: HashMap<String, Sharing> = HashMap::new();
    for chat in &chats {
        if !sharing.contains_key(&chat.character) {
            let shares = read_sharing(transaction, &chat.character).unwrap_or_else(|error| {
                tracing::warn!(
                    character = chat.character,
                    ?error,
                    "a companion's settings could not be read"
                );
                Sharing {
                    soul: true,
                    memory: true,
                    baseline: None,
                }
            });
            sharing.insert(chat.character.clone(), shares);
        }
    }
    for chat in &chats {
        let shares = &sharing[&chat.character];
        guarded_step(transaction, &chat.conversation, "relationship", || {
            pin_relationship(transaction, chat, shares)
        })?;
        if shares.soul {
            guarded_step(transaction, &chat.conversation, "Soul", || {
                copy_shared_soul(transaction, chat)
            })?;
        }
        if shares.memory
            && !guarded_step(transaction, &chat.conversation, "memories", || {
                copy_pool_memory(transaction, chat)
            })?
        {
            crate::companion_pool_retirement::keep_pools_in(transaction, Some(&chat.conversation))?;
        }
    }
    Ok(())
}

/// Undoes and logs a step that fails for one chat, so the app still starts; says whether the step was done.
pub(crate) fn guarded_step(
    transaction: &Transaction<'_>,
    conversation: &str,
    what: &str,
    step: impl FnOnce() -> Result<(), DatabaseError>,
) -> Result<bool, DatabaseError> {
    transaction
        .execute_batch("SAVEPOINT chat_state_step")
        .map_err(storage)?;
    let outcome = step();
    if let Err(error) = &outcome {
        tracing::warn!(
            conversation,
            what,
            ?error,
            "a chat could not take over what its companion shared"
        );
        transaction
            .execute_batch("ROLLBACK TO chat_state_step")
            .map_err(storage)?;
    }
    transaction
        .execute_batch("RELEASE chat_state_step")
        .map_err(storage)?;
    Ok(outcome.is_ok())
}

/// Hands one imported or restored 1:1 chat the Soul and pool memory its companion shared; a chat that has them keeps them.
pub(crate) fn adopt_shared_in(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<(), DatabaseError> {
    let chat = transaction
        .query_row(
            "SELECT s.conversation_id, s.character_id, s.persona_key, s.persona_id, s.updated_at
               FROM companion_session_states s
               JOIN conversations c ON c.id = s.conversation_id
              WHERE c.kind = 'direct' AND s.conversation_id = ?1",
            [conversation_id.to_string()],
            |row| {
                Ok(DirectChat {
                    conversation: row.get(0)?,
                    character: row.get(1)?,
                    persona_key: row.get(2)?,
                    persona_id: row.get(3)?,
                    private_relationship: false,
                    updated_at: row.get(4)?,
                })
            },
        )
        .optional()
        .map_err(storage)?;
    let Some(chat) = chat else {
        return Ok(());
    };
    let shares = read_sharing(transaction, &chat.character)?;
    if shares.soul {
        copy_shared_soul(transaction, &chat)?;
    }
    if shares.memory {
        copy_pool_memory(transaction, &chat)?;
    }
    Ok(())
}

struct DirectChat {
    conversation: String,
    character: String,
    persona_key: String,
    persona_id: Option<String>,
    private_relationship: bool,
    updated_at: i64,
}

/// What a companion shared across its chats before this step, and its baseline.
struct Sharing {
    soul: bool,
    memory: bool,
    baseline: Option<CompanionRuntimeState>,
}

fn direct_chats(transaction: &Transaction<'_>) -> Result<Vec<DirectChat>, DatabaseError> {
    let mut statement = transaction
        .prepare(
            "SELECT s.conversation_id, s.character_id, s.persona_key, s.persona_id,
                    s.private_relationship, s.updated_at
               FROM companion_session_states s
               JOIN conversations c ON c.id = s.conversation_id
              WHERE c.kind = 'direct'
              ORDER BY s.conversation_id",
        )
        .map_err(storage)?;
    statement
        .query_map([], |row| {
            Ok(DirectChat {
                conversation: row.get(0)?,
                character: row.get(1)?,
                persona_key: row.get(2)?,
                persona_id: row.get(3)?,
                private_relationship: row.get(4)?,
                updated_at: row.get(5)?,
            })
        })
        .map_err(storage)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(storage)
}

fn read_sharing(transaction: &Transaction<'_>, character: &str) -> Result<Sharing, DatabaseError> {
    let character_id = CharacterId::from_str(character).map_err(storage)?;
    // A character whose settings cannot be read shared like the default; the step must never block the start.
    let details =
        crate::catalog::character_adapter::load_character_details(transaction, character_id)
            .ok()
            .flatten();
    let stored = match &details {
        Some(_) => stored_sharing_in(transaction, character),
        None => StoredSharing::SHARED,
    };
    let config = details
        .and_then(|details| details.character.defaults.companion_soul)
        .unwrap_or_default();
    Ok(Sharing {
        soul: stored.soul,
        memory: stored.memory,
        baseline: Some(initial_runtime_state(&config.relationship_defaults)),
    })
}

/// The sharing switches a character's stored settings state.
#[derive(Clone, Copy)]
pub(crate) struct StoredSharing {
    pub(crate) memory: bool,
    pub(crate) soul: bool,
}

impl StoredSharing {
    pub(crate) const SHARED: Self = Self {
        memory: true,
        soul: true,
    };
}

/// The settings type no longer has the switches, so they are read from the stored document; only a stated `false` is not shared.
pub(crate) fn stored_sharing_in(transaction: &Transaction<'_>, character: &str) -> StoredSharing {
    transaction
        .query_row(
            "SELECT json_extract(defaults_json, '$.value.companion_soul.shareMemoryAcrossChats') IS NOT 0,
                    json_extract(defaults_json, '$.value.companion_soul.shareSoulGrowthAcrossChats') IS NOT 0
               FROM characters WHERE id = ?1",
            [character],
            |row| Ok(StoredSharing { memory: row.get(0)?, soul: row.get(1)? }),
        )
        .unwrap_or(StoredSharing::SHARED)
}

/// The switches as this step reads them for a chat: settings that cannot be loaded shared like the default.
pub(crate) fn sharing_in(transaction: &Transaction<'_>, character: &str) -> StoredSharing {
    let readable = CharacterId::from_str(character).ok().is_some_and(|id| {
        crate::catalog::character_adapter::load_character_details(transaction, id)
            .ok()
            .flatten()
            .is_some()
    });
    if readable {
        stored_sharing_in(transaction, character)
    } else {
        StoredSharing::SHARED
    }
}

/// States the switches of an older backup or of the old app on a stored character, for the steps that hand each chat its share.
pub(crate) fn state_sharing_in(
    transaction: &Transaction<'_>,
    character: CharacterId,
    memory: Option<bool>,
    soul: Option<bool>,
) -> Result<(), rusqlite::Error> {
    for (path, stated) in [
        ("$.value.companion_soul.shareMemoryAcrossChats", memory),
        ("$.value.companion_soul.shareSoulGrowthAcrossChats", soul),
    ] {
        let Some(stated) = stated else { continue };
        transaction.execute(
            "UPDATE characters
                SET defaults_json = json_set(defaults_json, ?2, json(?3))
              WHERE id = ?1 AND json_type(defaults_json, '$.value.companion_soul') = 'object'",
            params![
                character.to_string(),
                path,
                if stated { "true" } else { "false" }
            ],
        )?;
    }
    Ok(())
}

/// Removes the stated switches again once every chat has its share.
pub(crate) fn forget_sharing_in(
    transaction: &Transaction<'_>,
    character: CharacterId,
) -> Result<(), rusqlite::Error> {
    transaction.execute(
        "UPDATE characters
            SET defaults_json = json_remove(defaults_json,
                  '$.value.companion_soul.shareMemoryAcrossChats',
                  '$.value.companion_soul.shareSoulGrowthAcrossChats')
          WHERE id = ?1 AND json_type(defaults_json, '$.value.companion_soul') = 'object'",
        [character.to_string()],
    )?;
    Ok(())
}

/// A branch without a log row on its path read its relationship from a table; that state is logged once, on the branch's newest visible message.
fn pin_relationship(
    transaction: &Transaction<'_>,
    chat: &DirectChat,
    sharing: &Sharing,
) -> Result<(), DatabaseError> {
    let Some(baseline) = &sharing.baseline else {
        return Ok(());
    };
    let Some(relationship) = table_relationship(transaction, chat)? else {
        return Ok(());
    };
    if relationship == baseline.relationship_state {
        return Ok(());
    }
    let state = CompanionRuntimeState {
        relationship_state: relationship,
        ..baseline.clone()
    };
    let state_json = serde_json::to_string(&state).map_err(storage)?;
    let draft_json = serde_json::to_string(&CompanionTurnEffectSeed::default()).map_err(storage)?;
    let tails: Vec<Option<String>> = {
        let mut statement = transaction
            .prepare(
                "SELECT COALESCE(
                          (SELECT m.id FROM conversation_messages m
                            WHERE m.conversation_id = b.conversation_id AND m.branch_id = b.id
                              AND m.visibility <> 'tombstoned'
                            ORDER BY m.timeline_ordinal DESC LIMIT 1),
                          b.head_message_id, b.fork_message_id)
                   FROM conversation_branches b
                   JOIN conversations c ON c.id = b.conversation_id
                  WHERE b.conversation_id = ?1 AND b.status <> 'tombstoned'
                  ORDER BY b.id = c.active_branch_id DESC, b.id",
            )
            .map_err(storage)?;
        statement
            .query_map([&chat.conversation], |row| row.get::<_, Option<String>>(0))
            .map_err(storage)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(storage)?
    };
    for tail in tails.into_iter().flatten() {
        // The path from the tail up: is a row on it, and which is its newest visible message.
        let (logged, anchor): (bool, Option<String>) = transaction
            .query_row(
                "WITH RECURSIVE walk(mid, depth) AS (
                     SELECT ?2, 0
                     UNION ALL
                     SELECT m.parent_message_id, walk.depth + 1
                       FROM walk
                       JOIN conversation_messages m ON m.conversation_id = ?1 AND m.id = walk.mid
                      WHERE m.parent_message_id IS NOT NULL
                        AND walk.depth <
                            (SELECT COUNT(*) FROM conversation_messages WHERE conversation_id = ?1)
                 ),
                 visible(mid, depth) AS (
                     SELECT walk.mid, walk.depth FROM walk
                       JOIN conversation_messages v
                         ON v.conversation_id = ?1 AND v.id = walk.mid
                        AND v.visibility <> 'tombstoned'
                 )
                 SELECT EXISTS(
                            SELECT 1 FROM visible
                              JOIN companion_message_effects e
                                ON e.conversation_id = ?1 AND e.message_id = visible.mid
                               AND e.character_id = ?3 AND e.persona_key = ?4),
                        (SELECT mid FROM visible ORDER BY depth LIMIT 1)",
                params![chat.conversation, tail, chat.character, chat.persona_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(storage)?;
        let Some(anchor) = anchor.filter(|_| !logged) else {
            continue;
        };
        transaction
            .execute(
                "INSERT OR IGNORE INTO companion_message_effects (
                   conversation_id, character_id, persona_key, persona_id, message_id, actor,
                   pre_state_json, draft_json, calculated_state_json, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 'companion', ?6, ?7, ?6, ?8, ?8)",
                params![
                    chat.conversation,
                    chat.character,
                    chat.persona_key,
                    chat.persona_id,
                    anchor,
                    state_json,
                    draft_json,
                    chat.updated_at
                ],
            )
            .map_err(storage)?;
    }
    Ok(())
}

/// The relationship a chat read before this step: its private copy, else the companion's shared row.
fn table_relationship(
    transaction: &Transaction<'_>,
    chat: &DirectChat,
) -> Result<Option<RelationshipState>, DatabaseError> {
    let sql = if chat.private_relationship {
        "SELECT closeness, trust, affection, tension, stability, interaction_count, last_interaction_at
           FROM companion_conversation_relationship_states
          WHERE conversation_id = ?1 AND persona_key = ?2"
    } else {
        "SELECT closeness, trust, affection, tension, stability, interaction_count, last_interaction_at
           FROM companion_relationship_states
          WHERE character_id = ?1 AND persona_key = ?2"
    };
    let owner = if chat.private_relationship {
        &chat.conversation
    } else {
        &chat.character
    };
    let relationship = transaction
        .query_row(sql, params![owner, chat.persona_key], |row| {
            Ok(RelationshipState {
                closeness: row.get(0)?,
                trust: row.get(1)?,
                affection: row.get(2)?,
                tension: row.get(3)?,
                stability: row.get(4)?,
                interaction_count: row.get(5)?,
                last_interaction_at: TimestampMillis::new(row.get(6)?),
            })
        })
        .optional()
        .map_err(storage)?;
    Ok(relationship)
}

/// A chat that grew the companion's shared Soul starts its own Soul as a copy of it.
fn copy_shared_soul(transaction: &Transaction<'_>, chat: &DirectChat) -> Result<(), DatabaseError> {
    copy_shared_soul_in(transaction, &chat.character, &chat.conversation)
}

/// The same copy for any chat of the companion, named by its ids.
pub(crate) fn copy_shared_soul_in(
    transaction: &Transaction<'_>,
    character: &str,
    conversation: &str,
) -> Result<(), DatabaseError> {
    let shared: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM companion_soul_states WHERE character_id = ?1 AND scope = '')",
            [character],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if !shared {
        return Ok(());
    }
    let inserted = transaction
        .execute(
            "INSERT OR IGNORE INTO companion_soul_states (character_id, scope, revision, created_at, updated_at)
             SELECT character_id, ?2, 1, created_at, updated_at
               FROM companion_soul_states WHERE character_id = ?1 AND scope = ''",
            params![character, conversation],
        )
        .map_err(storage)?;
    if inserted == 0 {
        // An own Soul left from an earlier unshared period was not the one in use: the shared growth replaces it.
        for table in [
            "companion_soul_fact_supersedes",
            "companion_soul_fact_sources",
            "companion_soul_facts",
        ] {
            transaction
                .execute(
                    &format!("DELETE FROM {table} WHERE character_id = ?1 AND scope = ?2"),
                    params![character, conversation],
                )
                .map_err(storage)?;
        }
        transaction
            .execute(
                "UPDATE companion_soul_states SET revision = revision + 1
                  WHERE character_id = ?1 AND scope = ?2",
                params![character, conversation],
            )
            .map_err(storage)?;
    }
    transaction
        .execute(
            "INSERT INTO companion_soul_facts (
               character_id, scope, id, ordinal, category, value, kind, policy, slot, confidence,
               evidence_count, weight, valid_from, valid_until, locked, created_at,
               superseded_by, superseded_at)
             SELECT character_id, ?2, id, ordinal, category, value, kind, policy, slot, confidence,
                    evidence_count, weight, valid_from, valid_until, locked, created_at,
                    superseded_by, superseded_at
               FROM companion_soul_facts WHERE character_id = ?1 AND scope = ''",
            params![character, conversation],
        )
        .map_err(storage)?;
    transaction
        .execute(
            "INSERT INTO companion_soul_fact_sources (character_id, scope, fact_id, ordinal, memory_id)
             SELECT character_id, ?2, fact_id, ordinal, memory_id
               FROM companion_soul_fact_sources WHERE character_id = ?1 AND scope = ''",
            params![character, conversation],
        )
        .map_err(storage)?;
    transaction
        .execute(
            "INSERT INTO companion_soul_fact_supersedes (character_id, scope, fact_id, ordinal, superseded_fact_id)
             SELECT character_id, ?2, fact_id, ordinal, superseded_fact_id
               FROM companion_soul_fact_supersedes WHERE character_id = ?1 AND scope = ''",
            params![character, conversation],
        )
        .map_err(storage)?;
    Ok(())
}

/// A chat that used the companion's memory pool gets the pool's memories in the own space of each of its branches, and continues extracting where it stood.
fn copy_pool_memory(transaction: &Transaction<'_>, chat: &DirectChat) -> Result<(), DatabaseError> {
    let pool: Option<String> = transaction
        .query_row(
            "SELECT binding.space_id FROM conversation_memory_spaces binding
               JOIN companion_memory_pools pool ON pool.space_id = binding.space_id
              WHERE binding.conversation_id = ?1 AND binding.pooled = 1",
            [&chat.conversation],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    let Some(pool) = pool else {
        return Ok(());
    };
    let branches: Vec<(String, String)> = {
        let mut statement = transaction
            .prepare(
                "SELECT binding.branch_id, binding.space_id
                   FROM conversation_memory_spaces binding
                   JOIN conversation_branches branch
                     ON branch.conversation_id = binding.conversation_id
                    AND branch.id = binding.branch_id AND branch.status <> 'tombstoned'
                  WHERE binding.conversation_id = ?1 AND binding.pooled = 0
                  ORDER BY binding.branch_id",
            )
            .map_err(storage)?;
        statement
            .query_map([&chat.conversation], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(storage)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(storage)?
    };
    for (branch, space) in branches {
        copy_pool_branch(transaction, &chat.conversation, &branch, &pool, &space)?;
    }
    Ok(())
}

/// One branch of a chat takes the pool's memories, summary and progress into its own space.
pub(crate) fn copy_pool_branch(
    transaction: &Transaction<'_>,
    conversation: &str,
    branch: &str,
    pool: &str,
    space: &str,
) -> Result<(), DatabaseError> {
    let pool_id: MemorySpaceId = parse_id(pool.to_owned())?;
    let conversation_id: ConversationId = parse_id(conversation.to_owned())?;
    let branch_id: ConversationBranchId = parse_id(branch.to_owned())?;
    let cursor = summary_cursor_in(transaction, pool_id, conversation_id, branch_id)?;
    copy_items(transaction, conversation, branch, pool, space)?;
    copy_summary(transaction, conversation, branch, pool, space)?;
    if cursor > 0 {
        transaction
            .execute(
                "INSERT INTO memory_synced_cursors (conversation_id, branch_id, window_end)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(conversation_id, branch_id)
                 DO UPDATE SET window_end = max(window_end, excluded.window_end)",
                params![
                    conversation,
                    branch,
                    i64::try_from(cursor).map_err(storage)?
                ],
            )
            .map_err(storage)?;
    }
    Ok(())
}

/// The copy's id follows from its origin, so two devices that migrate the same chat produce the same memory.
pub(crate) fn copied_memory_id(conversation: &str, branch: &str, pool_item: &str) -> String {
    let name = format!("lettuce/chat-owned-memory/{conversation}/{branch}/{pool_item}");
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, name.as_bytes()).to_string()
}

struct PoolItem {
    id: String,
    short_id: i64,
    text: String,
    source_message_id: Option<String>,
    superseded_by: Option<String>,
    supersedes_json: String,
}

fn copy_items(
    transaction: &Transaction<'_>,
    conversation: &str,
    branch: &str,
    pool: &str,
    space: &str,
) -> Result<(), DatabaseError> {
    copy_items_as(transaction, conversation, pool, space, &|pool_item| {
        copied_memory_id(conversation, branch, pool_item)
    })
}

/// The same copy into any space of the chat; `copied_id` names the copy of a pool item.
pub(crate) fn copy_items_as(
    transaction: &Transaction<'_>,
    conversation: &str,
    pool: &str,
    space: &str,
    copied_id: &dyn Fn(&str) -> String,
) -> Result<(), DatabaseError> {
    let items: Vec<PoolItem> = {
        let mut statement = transaction
            .prepare(
                "SELECT id, short_id, text, source_message_id, superseded_by, supersedes_json
                   FROM memory_items WHERE space_id = ?1 ORDER BY ordinal",
            )
            .map_err(storage)?;
        statement
            .query_map([pool], |row| {
                Ok(PoolItem {
                    id: row.get(0)?,
                    short_id: row.get(1)?,
                    text: row.get(2)?,
                    source_message_id: row.get(3)?,
                    superseded_by: row.get(4)?,
                    supersedes_json: row.get(5)?,
                })
            })
            .map_err(storage)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(storage)?
    };
    if items.is_empty() {
        return Ok(());
    }
    // What the chat's own space already holds: an identical text is not copied a second time.
    let mut own_by_text: HashMap<String, String> = HashMap::new();
    let mut used_short_ids: HashSet<i64> = HashSet::new();
    let mut next_ordinal: i64 = 0;
    {
        let mut statement = transaction
            .prepare("SELECT id, short_id, ordinal, text FROM memory_items WHERE space_id = ?1")
            .map_err(storage)?;
        let rows = statement
            .query_map([space], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(storage)?;
        for row in rows {
            let (id, short_id, ordinal, text) = row.map_err(storage)?;
            own_by_text.insert(text, id);
            used_short_ids.insert(short_id);
            next_ordinal = next_ordinal.max(ordinal + 1);
        }
    }
    let mut mapped: HashMap<String, String> = HashMap::new();
    let mut fresh: Vec<&PoolItem> = Vec::new();
    for item in &items {
        match own_by_text.get(&item.text) {
            Some(existing) => {
                mapped.insert(item.id.clone(), existing.clone());
            }
            None => {
                mapped.insert(item.id.clone(), copied_id(&item.id));
                fresh.push(item);
            }
        }
    }
    if fresh.is_empty() {
        return Ok(());
    }
    let mut free_short_id: i64 = 0;
    for item in fresh {
        let short_id = if used_short_ids.insert(item.short_id) {
            item.short_id
        } else {
            while !used_short_ids.insert(free_short_id) {
                free_short_id += 1;
            }
            free_short_id
        };
        let superseded_by = item
            .superseded_by
            .as_ref()
            .and_then(|id| mapped.get(id))
            .cloned();
        // A reference that is no id of a copied memory is dropped; the memory itself stays.
        let supersedes: Vec<String> =
            serde_json::from_str::<Vec<serde_json::Value>>(&item.supersedes_json)
                .unwrap_or_default()
                .iter()
                .filter_map(|id| mapped.get(id.as_str()?).cloned())
                .collect();
        // A memory taken from another chat's message keeps its text but not the pointer to that message.
        let own_source: bool = match &item.source_message_id {
            Some(message) => transaction
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM conversation_messages
                                    WHERE conversation_id = ?1 AND id = ?2)",
                    params![conversation, message],
                    |row| row.get(0),
                )
                .map_err(storage)?,
            None => true,
        };
        transaction
            .execute(
                "INSERT INTO memory_items (
                   space_id, id, short_id, ordinal, origin, text, category, source_message_id,
                   source_role, observed_at, observed_time_precision, superseded_by, superseded_at,
                   supersedes_json, token_count, is_cold, is_pinned, importance,
                   persistence_importance, prompt_importance, volatility, access_count,
                   created_at, last_accessed_at)
                 SELECT ?3, ?4, ?5, ?6, origin, text, category,
                        CASE WHEN ?7 THEN source_message_id END,
                        CASE WHEN ?7 THEN source_role END,
                        CASE WHEN ?7 OR observed_time_precision = 'user' THEN observed_at END,
                        CASE WHEN ?7 OR observed_time_precision = 'user' THEN observed_time_precision END,
                        ?8, CASE WHEN ?8 IS NOT NULL THEN superseded_at END,
                        ?9, token_count, is_cold, is_pinned, importance,
                        persistence_importance, prompt_importance, volatility, access_count,
                        created_at, last_accessed_at
                   FROM memory_items WHERE space_id = ?1 AND id = ?2",
                params![
                    pool,
                    item.id,
                    space,
                    mapped[&item.id],
                    short_id,
                    next_ordinal,
                    own_source,
                    superseded_by,
                    serde_json::to_string(&supersedes).map_err(storage)?
                ],
            )
            .map_err(storage)?;
        transaction
            .execute(
                "INSERT OR IGNORE INTO memory_embedding_projections (
                   space_id, memory_id, source_revision, dimensions, source_text, status, vector, updated_at)
                 SELECT ?3, ?4, source_revision, dimensions, source_text, status, vector, updated_at
                   FROM memory_embedding_projections WHERE space_id = ?1 AND memory_id = ?2",
                params![pool, item.id, space, mapped[&item.id]],
            )
            .map_err(storage)?;
        next_ordinal += 1;
    }
    transaction
        .execute(
            "UPDATE memory_spaces SET revision = revision + 1 WHERE id = ?1",
            [space],
        )
        .map_err(storage)?;
    Ok(())
}

/// The pool's summary belongs to the one chat and branch that wrote it; only that one takes it along.
fn copy_summary(
    transaction: &Transaction<'_>,
    conversation: &str,
    branch: &str,
    pool: &str,
    space: &str,
) -> Result<(), DatabaseError> {
    let inserted = transaction
        .execute(
            "INSERT OR IGNORE INTO memory_summaries (
               space_id, conversation_id, branch_id, origin, text, token_count,
               window_start, window_end, updated_at)
             SELECT ?4, conversation_id, branch_id, origin, text, token_count,
                    window_start, window_end, updated_at
               FROM memory_summaries
              WHERE space_id = ?1 AND conversation_id = ?2 AND branch_id = ?3",
            params![pool, conversation, branch, space],
        )
        .map_err(storage)?;
    if inserted == 0 {
        return Ok(());
    }
    transaction
        .execute(
            "INSERT INTO memory_summary_source_messages (space_id, conversation_id, message_id, ordinal)
             SELECT ?3, conversation_id, message_id, ordinal
               FROM memory_summary_source_messages
              WHERE space_id = ?1 AND conversation_id = ?2",
            params![pool, conversation, space],
        )
        .map_err(storage)?;
    Ok(())
}

// Frozen copies of the cursor resolution the pool had at the time of this step.

/// The end of this conversation's latest succeeded run in the space that no
/// rewind undid.
fn run_cursor_in(
    transaction: &Transaction<'_>,
    space_id: MemorySpaceId,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
) -> Result<u64, DatabaseError> {
    let cursor = transaction
        .query_row(
            "SELECT MAX(run.summary_window_end)
               FROM dynamic_memory_runs run
               JOIN dynamic_memory_summary_checkpoints checkpoint ON checkpoint.run_id = run.id
              WHERE run.space_id = ?1 AND run.conversation_id = ?2 AND run.branch_id = ?3
                AND EXISTS (
                    SELECT 1 FROM dynamic_memory_run_attempts attempt
                     WHERE attempt.run_id = run.id AND attempt.status = 'succeeded'
                )
                AND NOT EXISTS (
                    SELECT 1 FROM dynamic_memory_cycle_reverts revert WHERE revert.run_id = run.id
                )
                AND NOT EXISTS (
                    SELECT 1 FROM dynamic_memory_suffix_rewinds rewind
                      JOIN dynamic_memory_runs invalid ON invalid.id = rewind.invalid_run_id
                     WHERE invalid.branch_id = run.branch_id
                       AND invalid.created_at <= run.created_at
                       AND rewind.conversation_id = run.conversation_id
                       AND rewind.space_id = run.space_id
                       AND rewind.applied_at >= checkpoint.settled_at
                )",
            params![
                space_id.to_string(),
                conversation_id.to_string(),
                branch_id.to_string()
            ],
            |row| row.get::<_, Option<i64>>(0),
        )
        .map_err(storage)?
        .unwrap_or(0);
    u64::try_from(cursor).map_err(storage)
}

/// The window start of the run that wrote the space's current summary when
/// that run has checkpointed its summary but no attempt of it succeeded.
fn failed_summary_run_start_in(
    transaction: &Transaction<'_>,
    space_id: MemorySpaceId,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
    window_end: i64,
) -> Result<Option<u64>, DatabaseError> {
    transaction
        .query_row(
            "SELECT run.summary_window_start
               FROM memory_summaries summary
               JOIN dynamic_memory_runs run
                 ON run.space_id = summary.space_id
                AND run.conversation_id = ?2
                AND run.branch_id = ?4
                AND run.summary_window_end = summary.window_end
               JOIN dynamic_memory_summary_checkpoints checkpoint
                 ON checkpoint.run_id = run.id AND checkpoint.settled_at = summary.updated_at
              WHERE summary.space_id = ?1 AND summary.window_end = ?3
                AND (
                    NOT EXISTS (
                        SELECT 1 FROM dynamic_memory_run_attempts attempt
                         WHERE attempt.run_id = run.id AND attempt.status = 'succeeded'
                    )
                    OR EXISTS (
                        SELECT 1 FROM dynamic_memory_cycle_reverts revert WHERE revert.run_id = run.id
                    )
                    OR EXISTS (
                        SELECT 1 FROM dynamic_memory_suffix_rewinds rewind
                        JOIN dynamic_memory_runs invalid ON invalid.id = rewind.invalid_run_id
                        WHERE invalid.branch_id = run.branch_id
                          AND invalid.created_at <= run.created_at
                          AND rewind.conversation_id = run.conversation_id
                          AND rewind.space_id = run.space_id
                          AND rewind.applied_at >= checkpoint.settled_at
                    )
                )
              ORDER BY checkpoint.settled_at DESC
              LIMIT 1",
            params![
                space_id.to_string(),
                conversation_id.to_string(),
                window_end,
                branch_id.to_string(),
            ],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(storage)?
        .map(|start| u64::try_from(start).map_err(storage))
        .transpose()
}

/// Where a conversation's next dynamic-memory window starts: the summary
/// window's end for the conversation that owns the space's summary, otherwise
/// the local run cursor, or the one another device reported when that is
/// further.
fn summary_cursor_in(
    transaction: &Transaction<'_>,
    space_id: MemorySpaceId,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
) -> Result<u64, DatabaseError> {
    let summary_owner = transaction
        .query_row(
            "SELECT conversation_id, window_end, branch_id FROM memory_summaries WHERE space_id = ?1 AND origin <> 'user'",
            [space_id.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?)),
        )
        .optional()
        .map_err(storage)?;
    match summary_owner {
        Some((owner, window_end, summary_branch))
            if owner == conversation_id.to_string() && summary_branch == branch_id.to_string() =>
        {
            match failed_summary_run_start_in(
                transaction,
                space_id,
                conversation_id,
                branch_id,
                window_end,
            )? {
                None => u64::try_from(window_end).map_err(storage),
                Some(start) => {
                    let succeeded =
                        run_cursor_in(transaction, space_id, conversation_id, branch_id)?;
                    Ok(if succeeded > 0 { succeeded } else { start })
                }
            }
        }
        None | Some(_) => {
            let synced = transaction
                .query_row(
                    "SELECT window_end FROM memory_synced_cursors WHERE conversation_id = ?1 AND branch_id = ?2",
                    params![conversation_id.to_string(), branch_id.to_string()],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .map_err(storage)?
                .map(u64::try_from)
                .transpose()
                .map_err(storage)?
                .unwrap_or(0);
            let cursor =
                run_cursor_in(transaction, space_id, conversation_id, branch_id)?.max(synced);
            if cursor > 0 {
                return Ok(cursor);
            }
            inherited_pool_cursor_in(transaction, space_id, conversation_id, branch_id)
        }
    }
}

/// A forked branch of a pooled conversation that has no pool cursor of its
/// own continues where its parent was at the fork message.
fn inherited_pool_cursor_in(
    transaction: &Transaction<'_>,
    space_id: MemorySpaceId,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
) -> Result<u64, DatabaseError> {
    let pooled: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM companion_memory_pools WHERE space_id = ?1)",
            [space_id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if !pooled {
        return Ok(0);
    }
    let fork: Option<(Option<String>, Option<String>)> = transaction
        .query_row(
            "SELECT parent_branch_id, fork_message_id FROM conversation_branches
              WHERE conversation_id = ?1 AND id = ?2",
            params![conversation_id.to_string(), branch_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(storage)?;
    let Some((Some(parent), Some(fork_message))) = fork else {
        return Ok(0);
    };
    let position = message_position_in(transaction, conversation_id, parse_id(fork_message)?)?;
    Ok(summary_cursor_in(transaction, space_id, conversation_id, parse_id(parent)?)?.min(position))
}

fn message_position_in(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
) -> Result<u64, DatabaseError> {
    let position: i64 = transaction.query_row(
        "WITH RECURSIVE prefix(id) AS (
            SELECT ?2 UNION ALL SELECT message.parent_message_id
              FROM conversation_messages message JOIN prefix ON message.id = prefix.id
             WHERE message.conversation_id = ?1 AND message.parent_message_id IS NOT NULL
         ) SELECT count(*) FROM conversation_messages message JOIN prefix ON message.id = prefix.id
            WHERE message.conversation_id = ?1 AND message.role IN ('user','assistant') AND message.visibility = 'visible'",
        params![conversation_id.to_string(), message_id.to_string()],
        |row| row.get(0),
    ).map_err(storage)?;
    u64::try_from(position).map_err(storage)
}

/// Writes keys into a stored companion config at the place an older app version serialized them.
#[cfg(test)]
pub(crate) fn write_stored_soul_keys(
    connection: &rusqlite::Connection,
    character: &str,
    keys: &str,
) {
    let changed = connection
        .execute(
            "UPDATE characters
                SET defaults_json = replace(defaults_json, '\"companion_soul\":{', '\"companion_soul\":{' || ?2 || ',')
              WHERE id = ?1 AND instr(defaults_json, '\"value\":{') > 0
                AND instr(defaults_json, '\"companion_soul\":{') > 0",
            params![character, keys],
        )
        .expect("write stored keys");
    assert_eq!(changed, 1, "the stored settings carry a companion config");
}

#[cfg(test)]
mod tests {
    use rusqlite::TransactionBehavior;

    use super::*;
    use crate::Database;

    fn companion(database: &Database) -> CharacterId {
        let id = CharacterId::new();
        let character = lettuce_characters::Character::new(
            id,
            lettuce_characters::CharacterProfile {
                name: "Ada".into(),
                nickname: None,
                description: None,
                definition: Some("A companion".into()),
                design_description: None,
                scenario: None,
            },
            lettuce_characters::CharacterProvenance::default(),
            lettuce_characters::CharacterDefaults {
                interaction_mode: lettuce_characters::InteractionMode::Companion,
                companion_soul: Some(Default::default()),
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

    #[test]
    fn the_stored_switches_are_read_where_older_versions_wrote_them() {
        let database = Database::open_in_memory().expect("database");
        for (keys, memory, soul) in [
            (None, true, true),
            (
                Some(r#""shareMemoryAcrossChats":true,"shareSoulGrowthAcrossChats":true"#),
                true,
                true,
            ),
            (Some(r#""shareMemoryAcrossChats":false"#), false, true),
            (Some(r#""shareSoulGrowthAcrossChats":false"#), true, false),
            (
                Some(r#""shareMemoryAcrossChats":false,"shareSoulGrowthAcrossChats":false"#),
                false,
                false,
            ),
        ] {
            let character = companion(&database);
            let mut connection = database.connection().expect("connection");
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("transaction");
            if let Some(keys) = keys {
                write_stored_soul_keys(&transaction, &character.to_string(), keys);
            }
            // The settings still load with the old keys in place, so the routine reads them.
            assert!(
                crate::catalog::character_adapter::load_character_details(&transaction, character)
                    .expect("load")
                    .is_some()
            );
            let stored = stored_sharing_in(&transaction, &character.to_string());
            assert_eq!((stored.memory, stored.soul), (memory, soul), "{keys:?}");
            let sharing = read_sharing(&transaction, &character.to_string()).expect("sharing");
            assert_eq!((sharing.memory, sharing.soul), (memory, soul), "{keys:?}");
        }
    }

    #[test]
    fn settings_that_cannot_be_read_share_like_the_default() {
        let database = Database::open_in_memory().expect("database");
        let character = companion(&database);
        let mut connection = database.connection().expect("connection");
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("transaction");
        write_stored_soul_keys(
            &transaction,
            &character.to_string(),
            r#""notAField":1,"shareMemoryAcrossChats":false,"shareSoulGrowthAcrossChats":false"#,
        );
        assert!(
            crate::catalog::character_adapter::load_character_details(&transaction, character)
                .is_err()
        );
        let sharing = read_sharing(&transaction, &character.to_string()).expect("sharing");
        assert!(sharing.memory && sharing.soul);
        let unknown = read_sharing(&transaction, &CharacterId::new().to_string()).expect("sharing");
        assert!(unknown.memory && unknown.soul);
    }

    #[test]
    fn stated_switches_match_the_old_layout_and_leave_no_trace_when_forgotten() {
        let database = Database::open_in_memory().expect("database");
        let (stated, written) = (companion(&database), companion(&database));
        let mut connection = database.connection().expect("connection");
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("transaction");
        let text = |character: CharacterId| -> String {
            transaction
                .query_row(
                    "SELECT defaults_json FROM characters WHERE id = ?1",
                    [character.to_string()],
                    |row| row.get(0),
                )
                .expect("defaults")
        };
        let before = text(stated);
        state_sharing_in(&transaction, stated, Some(false), Some(true)).expect("state");
        write_stored_soul_keys(
            &transaction,
            &written.to_string(),
            r#""shareMemoryAcrossChats":false,"shareSoulGrowthAcrossChats":true"#,
        );
        let value =
            |character| serde_json::from_str::<serde_json::Value>(&text(character)).expect("json");
        assert_eq!(
            value(stated)["value"]["companion_soul"],
            value(written)["value"]["companion_soul"]
        );
        let sharing = stored_sharing_in(&transaction, &stated.to_string());
        assert!(!sharing.memory && sharing.soul);
        forget_sharing_in(&transaction, stated).expect("forget");
        assert_eq!(text(stated), before);
        // A character without a companion config has nowhere to state a switch.
        transaction
            .execute(
                "UPDATE characters SET defaults_json = json_set(defaults_json, '$.value.companion_soul', json('null')) WHERE id = ?1",
                [written.to_string()],
            )
            .expect("no config");
        let without = text(written);
        state_sharing_in(&transaction, written, Some(false), Some(false)).expect("state nothing");
        assert_eq!(text(written), without);
    }
}
