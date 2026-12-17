//! Migration 0059: retire the pre-consolidation per-turn companion effect tables
//! by rebuilding the message-keyed `companion_message_effects` log from them, then
//! dropping them.
//!
//! This is a deliberately **standalone, frozen** copy of the reconstruction logic.
//! A migration must keep producing the same result no matter how the live runtime
//! code evolves, so it does not call the runtime backfill helpers (which are being
//! consolidated and will change). The duplication with `conversation::state_adapter`
//! is intentional and must stay contained to this module.
//!
//! Correctness note: the legacy tables store emotion *deltas*, not the absolute
//! post-turn state the log needs, so the rebuild forward-chains each branch through
//! `replay_stored_turn` (decay + delta + clamp) and then pins the active tail to the
//! authoritative session cache (vectors/signals/relationship). Only the character
//! soul and the emotion engine are reused from the stable crates.

use std::collections::HashMap;
use std::str::FromStr;

use lettuce_companions::{
    CompanionEffectSourceWindow, CompanionEmotionDelta, CompanionMemoryChanges,
    CompanionRuntimeState, CompanionSignalChanges, CompanionStateOwner, CompanionTurnEffectSeed,
    EffectActor, EmotionVector, EmotionalState, RelationshipDelta, RelationshipState,
    initial_runtime_state, replay_stored_turn,
};
use lettuce_types::{CharacterId, ConversationId, MemoryId, MessageId, PersonaId, TimestampMillis};
use rusqlite::{OptionalExtension, Transaction, params};

use crate::DatabaseError;

/// Stable identity for the migration ledger; bump only on a deliberate change to
/// what this routine produces.
pub(crate) const TAG: &str = "companion-log-consolidation-v1";

fn data_error(error: impl std::fmt::Debug) -> DatabaseError {
    DatabaseError::DataMigration(format!("{error:?}"))
}

/// Rebuilds every chat; any failure aborts the migration and with it the upgrade.
pub(crate) fn run(transaction: &Transaction<'_>) -> Result<(), DatabaseError> {
    for (conversation_id, character_id, persona_id) in enumerate_owners(transaction)? {
        let owner = build_owner(&conversation_id, &character_id, persona_id)?;
        backfill_conversation(transaction, owner).map_err(|error| {
            DatabaseError::DataMigration(format!(
                "companion log migration failed for conversation {conversation_id}: {error:?}"
            ))
        })?;
    }
    reconstruct_settlement(transaction)?;
    reconstruct_memory_invalidation(transaction)?;
    drop_legacy_tables(transaction)
}

fn enumerate_owners(
    transaction: &Transaction<'_>,
) -> Result<Vec<(String, String, Option<String>)>, DatabaseError> {
    let mut statement = transaction
        .prepare(
            "SELECT conversation_id, character_id, persona_id FROM (
                 SELECT s.conversation_id AS conversation_id,
                        s.character_id AS character_id,
                        s.persona_id AS persona_id
                 FROM companion_session_states s
                 JOIN conversations c ON c.id = s.conversation_id
                 WHERE c.kind = 'direct'
                 UNION
                 SELECT DISTINCT d.conversation_id AS conversation_id,
                        json_extract(c.kind_json, '$.value.details.character.source_id')
                            AS character_id,
                        NULL AS persona_id
                 FROM companion_turn_effect_drafts d
                 JOIN conversations c ON c.id = d.conversation_id
                 WHERE c.kind = 'direct'
                   AND json_extract(c.kind_json, '$.value.details.character.source_id')
                       IS NOT NULL
                   AND NOT EXISTS (
                       SELECT 1 FROM companion_session_states s2
                       WHERE s2.conversation_id = d.conversation_id
                   )
             )
             ORDER BY conversation_id",
        )
        .map_err(data_error)?;
    statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(data_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(data_error)
}

fn build_owner(
    conversation_id: &str,
    character_id: &str,
    persona_id: Option<String>,
) -> Result<CompanionStateOwner, DatabaseError> {
    Ok(CompanionStateOwner {
        conversation_id: ConversationId::from_str(conversation_id).map_err(data_error)?,
        character_id: CharacterId::from_str(character_id).map_err(data_error)?,
        persona_id: persona_id
            .map(|value| PersonaId::from_str(&value))
            .transpose()
            .map_err(data_error)?,
    })
}

/// A message in a conversation's branch tree.
struct BackfillMessage {
    id: String,
    parent: Option<String>,
    ordinal: i64,
    tombstoned: bool,
}

/// A stored turn effect ready to replay: the actor, the time, and the delta seed.
struct BackfillDraft {
    actor: EffectActor,
    created_at: TimestampMillis,
    seed: CompanionTurnEffectSeed,
}

fn actor_rank(actor: EffectActor) -> u8 {
    match actor {
        EffectActor::User => 0,
        EffectActor::Companion => 1,
        EffectActor::Member => 2,
    }
}

/// Rebuilds one direct chat's effect log by forward-chaining its stored deltas
/// along every branch of its message tree.
fn backfill_conversation(
    transaction: &Transaction<'_>,
    owner: CompanionStateOwner,
) -> Result<(), DatabaseError> {
    let conversation = owner.conversation_id;
    let details =
        crate::catalog::character_adapter::load_character_details(transaction, owner.character_id)
            .map_err(data_error)?
            .ok_or_else(|| {
                DatabaseError::DataMigration(
                    "the companion state references a missing character".to_owned(),
                )
            })?;
    let config = details.character.defaults.companion_soul.unwrap_or_default();
    let baseline = config.soul.baseline_affect.clone();
    let regulation = config.soul.regulation_style.clone();
    let defaults = config.relationship_defaults.clone();
    let state_0 = initial_runtime_state(&baseline, &regulation, &defaults);

    let messages: Vec<BackfillMessage> = {
        let mut statement = transaction
            .prepare(
                "SELECT id, parent_message_id, timeline_ordinal, visibility
                 FROM conversation_messages WHERE conversation_id = ?1
                 ORDER BY timeline_ordinal",
            )
            .map_err(data_error)?;
        statement
            .query_map([conversation.to_string()], |row| {
                Ok(BackfillMessage {
                    id: row.get::<_, String>(0)?,
                    parent: row.get::<_, Option<String>>(1)?,
                    ordinal: row.get::<_, i64>(2)?,
                    tombstoned: row.get::<_, String>(3)? == "tombstoned",
                })
            })
            .map_err(data_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(data_error)?
    };
    if messages.is_empty() {
        return Ok(());
    }
    let index_of: HashMap<&str, usize> = messages
        .iter()
        .enumerate()
        .map(|(index, message)| (message.id.as_str(), index))
        .collect();
    let mut children = vec![Vec::new(); messages.len()];
    let mut roots = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        match message
            .parent
            .as_deref()
            .and_then(|parent| index_of.get(parent))
        {
            Some(&parent) => children[parent].push(index),
            None => roots.push(index),
        }
    }
    for list in &mut children {
        list.sort_by_key(|&index| messages[index].ordinal);
    }
    roots.sort_by_key(|&index| messages[index].ordinal);

    let drafts_by_message = load_drafts(transaction, conversation)?;

    let persona_key_value = owner
        .persona_id
        .map(|value| value.to_string())
        .unwrap_or_else(|| "__default__".to_owned());
    let persona_id = owner.persona_id.map(|value| value.to_string());
    let character = owner.character_id.to_string();
    let conversation_text = conversation.to_string();

    // Depth-first over the tree: each message's incoming state is its parent's
    // post-turn state; a message without a stored draft passes it through.
    let mut stack: Vec<(usize, CompanionRuntimeState)> = roots
        .iter()
        .rev()
        .map(|&index| (index, state_0.clone()))
        .collect();
    while let Some((index, incoming)) = stack.pop() {
        let mut state = incoming;
        if let Some(drafts) = drafts_by_message.get(&messages[index].id) {
            for draft in drafts {
                let pre = state.clone();
                state = replay_stored_turn(
                    &pre,
                    &baseline,
                    &regulation,
                    &defaults,
                    &draft.seed,
                    draft.created_at,
                );
                let status = if messages[index].tombstoned {
                    "tombstoned"
                } else {
                    "active"
                };
                let pre_json = serde_json::to_string(&pre).map_err(data_error)?;
                let calculated_json = serde_json::to_string(&state).map_err(data_error)?;
                let draft_json = serde_json::to_string(&draft.seed).map_err(data_error)?;
                transaction
                    .execute(
                        "INSERT INTO companion_message_effects (
                           conversation_id, character_id, persona_key, persona_id, message_id, actor,
                           status, pre_state_json, draft_json, calculated_state_json, settle_status,
                           created_at, updated_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'processing', ?11, ?11)",
                        params![
                            conversation_text,
                            character,
                            persona_key_value,
                            persona_id,
                            messages[index].id,
                            draft.actor.as_db_str(),
                            status,
                            pre_json,
                            draft_json,
                            calculated_json,
                            draft.created_at.get()
                        ],
                    )
                    .map_err(data_error)?;
            }
        }
        for &child in children[index].iter().rev() {
            stack.push((child, state.clone()));
        }
    }

    reconcile_active_tail(
        transaction,
        owner,
        &messages,
        &index_of,
        &drafts_by_message,
        &state_0,
    )?;
    Ok(())
}

/// Loads every rollback-bearing draft of a conversation, keyed by the message it
/// anchors to (null-`message_id` `Continue` placeholders are skipped). Each
/// message's drafts are ordered by time then user-before-companion.
fn load_drafts(
    transaction: &Transaction<'_>,
    conversation: ConversationId,
) -> Result<HashMap<String, Vec<BackfillDraft>>, DatabaseError> {
    let raw: Vec<(String, String, String, f64, f64, f64, f64, f64, i64)> = {
        let mut statement = transaction
            .prepare(
                "SELECT turn_id, actor, message_id, closeness_delta, trust_delta, affection_delta,
                        tension_delta, stability_delta, created_at
                 FROM companion_turn_effect_drafts
                 WHERE conversation_id = ?1 AND message_id IS NOT NULL",
            )
            .map_err(data_error)?;
        statement
            .query_map([conversation.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, f64>(3)?,
                    row.get::<_, f64>(4)?,
                    row.get::<_, f64>(5)?,
                    row.get::<_, f64>(6)?,
                    row.get::<_, f64>(7)?,
                    row.get::<_, i64>(8)?,
                ))
            })
            .map_err(data_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(data_error)?
    };
    let mut map: HashMap<String, Vec<BackfillDraft>> = HashMap::new();
    for (turn_id, actor, message_id, closeness, trust, affection, tension, stability, created_at) in
        raw
    {
        let actor = match actor.as_str() {
            "user" => EffectActor::User,
            "companion" => EffectActor::Companion,
            _ => {
                return Err(DatabaseError::DataMigration(
                    "a stored effect actor is not recognised".to_owned(),
                ));
            }
        };
        let seed = CompanionTurnEffectSeed {
            relationship_delta: RelationshipDelta {
                closeness,
                trust,
                affection,
                tension,
                stability,
            },
            emotion_delta: CompanionEmotionDelta {
                felt: load_delta_vector(transaction, conversation, &turn_id, actor.as_db_str(), "felt")?,
                expressed: load_delta_vector(
                    transaction,
                    conversation,
                    &turn_id,
                    actor.as_db_str(),
                    "expressed",
                )?,
                blocked: load_delta_vector(
                    transaction,
                    conversation,
                    &turn_id,
                    actor.as_db_str(),
                    "blocked",
                )?,
            },
            signal_changes: CompanionSignalChanges {
                added: load_signal_changes(
                    transaction,
                    conversation,
                    &turn_id,
                    actor.as_db_str(),
                    "added",
                )?,
                removed: load_signal_changes(
                    transaction,
                    conversation,
                    &turn_id,
                    actor.as_db_str(),
                    "removed",
                )?,
            },
            actor,
            pre_state: None,
            post_state: None,
        };
        map.entry(message_id).or_default().push(BackfillDraft {
            actor,
            created_at: TimestampMillis::new(created_at),
            seed,
        });
    }
    for drafts in map.values_mut() {
        drafts.sort_by(|a, b| {
            a.created_at
                .get()
                .cmp(&b.created_at.get())
                .then(actor_rank(a.actor).cmp(&actor_rank(b.actor)))
        });
        // A failed-then-retried turn copies its draft to a new turn_id while keeping
        // the same message_id, so one message can carry several drafts. The log is
        // UNIQUE per message and the live state reflects only the surviving (latest)
        // attempt, so keep just that one.
        if drafts.len() > 1 {
            drafts.drain(..drafts.len() - 1);
        }
    }
    Ok(map)
}

/// One emotion-delta vector of a stored draft, defaulting to the zero vector when
/// the child row is absent (an old draft without that kind recorded).
fn load_delta_vector(
    transaction: &Transaction<'_>,
    conversation: ConversationId,
    turn_id: &str,
    actor: &str,
    kind: &str,
) -> Result<EmotionVector, DatabaseError> {
    transaction
        .query_row(
            "SELECT warmth, trust, calm, vulnerability, longing, hurt, tension,
                    irritation, affection_intensity, reassurance_need
             FROM companion_turn_effect_emotion_deltas
             WHERE conversation_id = ?1 AND turn_id = ?2 AND actor = ?3 AND kind = ?4",
            params![conversation.to_string(), turn_id, actor, kind],
            |row| {
                Ok(EmotionVector {
                    warmth: row.get(0)?,
                    trust: row.get(1)?,
                    calm: row.get(2)?,
                    vulnerability: row.get(3)?,
                    longing: row.get(4)?,
                    hurt: row.get(5)?,
                    tension: row.get(6)?,
                    irritation: row.get(7)?,
                    affection_intensity: row.get(8)?,
                    reassurance_need: row.get(9)?,
                })
            },
        )
        .optional()
        .map_err(data_error)
        .map(Option::unwrap_or_default)
}

/// The added or removed signals of a stored draft, in order.
fn load_signal_changes(
    transaction: &Transaction<'_>,
    conversation: ConversationId,
    turn_id: &str,
    actor: &str,
    change_kind: &str,
) -> Result<Vec<String>, DatabaseError> {
    let mut statement = transaction
        .prepare(
            "SELECT value FROM companion_turn_effect_signal_changes
             WHERE conversation_id = ?1 AND turn_id = ?2 AND actor = ?3 AND change_kind = ?4
             ORDER BY ordinal",
        )
        .map_err(data_error)?;
    statement
        .query_map(
            params![conversation.to_string(), turn_id, actor, change_kind],
            |row| row.get(0),
        )
        .map_err(data_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(data_error)
}

/// Overwrites the active branch tail's calculated state with the authoritative live
/// state from the session cache. The chain reconstructs the seeds exactly, but
/// momentum and confidence are not in a seed; pinning the tail makes the current
/// state the live read sees exact.
fn reconcile_active_tail(
    transaction: &Transaction<'_>,
    owner: CompanionStateOwner,
    messages: &[BackfillMessage],
    index_of: &HashMap<&str, usize>,
    drafts_by_message: &HashMap<String, Vec<BackfillDraft>>,
    baseline: &CompanionRuntimeState,
) -> Result<(), DatabaseError> {
    let live = match read_live_state(transaction, owner, baseline)? {
        Some(state) => state,
        None => return Ok(()),
    };
    let tail: Option<String> = transaction
        .query_row(
            "SELECT COALESCE(b.head_message_id, b.fork_message_id)
             FROM conversations c
             JOIN conversation_branches b
               ON b.conversation_id = c.id AND b.id = c.active_branch_id
             WHERE c.id = ?1",
            [owner.conversation_id.to_string()],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(data_error)?
        .flatten();
    let Some(tail) = tail else {
        return Ok(());
    };
    let mut cursor = Some(tail.clone());
    let mut target: Option<&str> = None;
    let mut remaining = messages.len() + 1;
    while let Some(id) = cursor {
        if remaining == 0 {
            break;
        }
        remaining -= 1;
        let Some(&index) = index_of.get(id.as_str()) else {
            break;
        };
        if drafts_by_message.contains_key(&messages[index].id) {
            target = Some(messages[index].id.as_str());
            break;
        }
        cursor = messages[index].parent.clone();
    }
    if let Some(target) = target {
        anchor_relationship_to_live(transaction, owner, target, &live)?;
        let calculated_json = serde_json::to_string(&live).map_err(data_error)?;
        transaction
            .execute(
                "UPDATE companion_message_effects SET calculated_state_json = ?3
                 WHERE id = (
                   SELECT id FROM companion_message_effects
                   WHERE conversation_id = ?1 AND message_id = ?2
                   ORDER BY id DESC LIMIT 1
                 )",
                params![owner.conversation_id.to_string(), target, calculated_json],
            )
            .map_err(data_error)?;
    } else if index_of.contains_key(tail.as_str()) {
        // A chat that ran without dynamic memory stored no deltas: its live state is logged once, on its tail.
        let state_json = serde_json::to_string(&live).map_err(data_error)?;
        let draft_json =
            serde_json::to_string(&CompanionTurnEffectSeed::default()).map_err(data_error)?;
        transaction
            .execute(
                "INSERT INTO companion_message_effects (
                   conversation_id, character_id, persona_key, persona_id, message_id, actor,
                   status, pre_state_json, draft_json, calculated_state_json, settle_status,
                   created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 'companion', 'active', ?6, ?7, ?6, 'processing', ?8, ?8)",
                params![
                    owner.conversation_id.to_string(),
                    owner.character_id.to_string(),
                    owner
                        .persona_id
                        .map_or_else(|| "__default__".to_owned(), |value| value.to_string()),
                    owner.persona_id.map(|value| value.to_string()),
                    tail,
                    state_json,
                    draft_json,
                    live.updated_at.get()
                ],
            )
            .map_err(data_error)?;
    }
    Ok(())
}

/// The chain starts from the character defaults because the real starting relationship is
/// not stored. Shifting every row by the gap between the chained tail and the live state
/// makes the rows count back from the live state, so undoing a message loses only its delta.
fn anchor_relationship_to_live(
    transaction: &Transaction<'_>,
    owner: CompanionStateOwner,
    target: &str,
    live: &CompanionRuntimeState,
) -> Result<(), DatabaseError> {
    let conversation = owner.conversation_id.to_string();
    let chained: Option<String> = transaction
        .query_row(
            "SELECT calculated_state_json FROM companion_message_effects
             WHERE conversation_id = ?1 AND message_id = ?2 ORDER BY id DESC LIMIT 1",
            params![conversation, target],
            |row| row.get(0),
        )
        .optional()
        .map_err(data_error)?;
    let Some(chained) = chained else {
        return Ok(());
    };
    let chained: CompanionRuntimeState = serde_json::from_str(&chained).map_err(data_error)?;
    let from = &chained.relationship_state;
    let to = &live.relationship_state;
    let gap = RelationshipDelta {
        closeness: to.closeness - from.closeness,
        trust: to.trust - from.trust,
        affection: to.affection - from.affection,
        tension: to.tension - from.tension,
        stability: to.stability - from.stability,
    };
    let interactions = i64::from(to.interaction_count) - i64::from(from.interaction_count);
    let shift = |json: String| -> Result<String, DatabaseError> {
        let mut state: CompanionRuntimeState = serde_json::from_str(&json).map_err(data_error)?;
        let relationship = &mut state.relationship_state;
        relationship.closeness = (relationship.closeness + gap.closeness).clamp(-1.0, 1.0);
        relationship.trust = (relationship.trust + gap.trust).clamp(-1.0, 1.0);
        relationship.affection = (relationship.affection + gap.affection).clamp(-1.0, 1.0);
        relationship.tension = (relationship.tension + gap.tension).clamp(0.0, 1.0);
        relationship.stability = (relationship.stability + gap.stability).clamp(0.0, 1.0);
        relationship.interaction_count =
            u32::try_from((i64::from(relationship.interaction_count) + interactions).max(0))
                .unwrap_or(u32::MAX);
        serde_json::to_string(&state).map_err(data_error)
    };
    let rows: Vec<(i64, String, String)> = {
        let mut statement = transaction
            .prepare(
                "SELECT id, pre_state_json, calculated_state_json
                 FROM companion_message_effects WHERE conversation_id = ?1",
            )
            .map_err(data_error)?;
        statement
            .query_map([&conversation], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(data_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(data_error)?
    };
    for (id, pre, calculated) in rows {
        transaction
            .execute(
                "UPDATE companion_message_effects
                    SET pre_state_json = ?2, calculated_state_json = ?3 WHERE id = ?1",
                params![id, shift(pre)?, shift(calculated)?],
            )
            .map_err(data_error)?;
    }
    Ok(())
}

/// The authoritative per-conversation runtime state from the session cache
/// (session row + emotion vectors/signals + relationship). `None` when the chat has
/// no session row (a session-less effect-only chat), which simply leaves the chained
/// tail in place.
fn read_live_state(
    transaction: &Transaction<'_>,
    owner: CompanionStateOwner,
    baseline: &CompanionRuntimeState,
) -> Result<Option<CompanionRuntimeState>, DatabaseError> {
    let row = transaction
        .query_row(
            "SELECT character_id, persona_id, confidence, emotional_updated_at, state_updated_at
             FROM companion_session_states WHERE conversation_id = ?1",
            [owner.conversation_id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, f64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()
        .map_err(data_error)?;
    let Some((_character, persona, confidence, emotional_at, state_at)) = row else {
        return Ok(None);
    };
    let stored_persona = persona
        .map(|value| PersonaId::from_str(&value).map_err(data_error))
        .transpose()?;
    // A chat whose cache rows are missing falls back to the soul baseline for that part.
    let relationship = read_owner_relationship(transaction, owner, stored_persona)?
        .unwrap_or_else(|| baseline.relationship_state.clone());
    let vector = |kind: &str, fallback: &EmotionVector| {
        read_vector(transaction, owner.conversation_id, kind)
            .map(|stored| stored.unwrap_or_else(|| fallback.clone()))
    };
    let base = &baseline.emotional_state;
    Ok(Some(CompanionRuntimeState {
        emotional_state: EmotionalState {
            felt: vector("felt", &base.felt)?,
            expressed: vector("expressed", &base.expressed)?,
            blocked: vector("blocked", &base.blocked)?,
            momentum: vector("momentum", &base.momentum)?,
            active_drivers: read_signals(transaction, owner.conversation_id, "driver")?,
            confidence,
            updated_at: TimestampMillis::new(emotional_at),
        },
        relationship_state: relationship,
        active_signals: read_signals(transaction, owner.conversation_id, "active")?,
        updated_at: TimestampMillis::new(state_at),
    }))
}

fn read_vector(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    kind: &str,
) -> Result<Option<EmotionVector>, DatabaseError> {
    transaction
        .query_row(
            "SELECT warmth, trust, calm, vulnerability, longing, hurt, tension,
                    irritation, affection_intensity, reassurance_need
             FROM companion_emotion_vectors WHERE conversation_id = ?1 AND kind = ?2",
            params![conversation_id.to_string(), kind],
            |row| {
                Ok(EmotionVector {
                    warmth: row.get(0)?,
                    trust: row.get(1)?,
                    calm: row.get(2)?,
                    vulnerability: row.get(3)?,
                    longing: row.get(4)?,
                    hurt: row.get(5)?,
                    tension: row.get(6)?,
                    irritation: row.get(7)?,
                    affection_intensity: row.get(8)?,
                    reassurance_need: row.get(9)?,
                })
            },
        )
        .optional()
        .map_err(data_error)
}

fn read_signals(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    scope: &str,
) -> Result<Vec<String>, DatabaseError> {
    let mut statement = transaction
        .prepare(
            "SELECT value FROM companion_state_signals
             WHERE conversation_id = ?1 AND scope = ?2 ORDER BY ordinal",
        )
        .map_err(data_error)?;
    statement
        .query_map(params![conversation_id.to_string(), scope], |row| row.get(0))
        .map_err(data_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(data_error)
}

fn read_owner_relationship(
    transaction: &Transaction<'_>,
    owner: CompanionStateOwner,
    stored_persona: Option<PersonaId>,
) -> Result<Option<RelationshipState>, DatabaseError> {
    match read_relationship(transaction, owner)? {
        Some(relationship) => Ok(Some(relationship)),
        None if stored_persona != owner.persona_id => read_relationship(
            transaction,
            CompanionStateOwner {
                persona_id: stored_persona,
                ..owner
            },
        ),
        None => Ok(None),
    }
}

fn read_relationship(
    transaction: &Transaction<'_>,
    owner: CompanionStateOwner,
) -> Result<Option<RelationshipState>, DatabaseError> {
    let key = owner
        .persona_id
        .map(|value| value.to_string())
        .unwrap_or_else(|| "__default__".to_owned());
    let private: bool = transaction
        .query_row(
            "SELECT private_relationship FROM companion_session_states WHERE conversation_id = ?1",
            [owner.conversation_id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(data_error)?
        .unwrap_or(false);
    let sql = if private {
        "SELECT closeness, trust, affection, tension, stability, interaction_count,
                last_interaction_at
         FROM companion_conversation_relationship_states
         WHERE conversation_id = ?1 AND persona_key = ?2"
    } else {
        "SELECT closeness, trust, affection, tension, stability, interaction_count,
                last_interaction_at
         FROM companion_relationship_states
         WHERE character_id = ?1 AND persona_key = ?2"
    };
    transaction
        .query_row(
            sql,
            params![
                if private {
                    owner.conversation_id.to_string()
                } else {
                    owner.character_id.to_string()
                },
                key
            ],
            |row| {
                Ok(RelationshipState {
                    closeness: row.get(0)?,
                    trust: row.get(1)?,
                    affection: row.get(2)?,
                    tension: row.get(3)?,
                    stability: row.get(4)?,
                    interaction_count: row.get(5)?,
                    last_interaction_at: TimestampMillis::new(row.get(6)?),
                })
            },
        )
        .optional()
        .map_err(data_error)
}

/// Mirrors the settlement of already-settled legacy effects onto the log, so the
/// upgraded install keeps its memory settlement instead of re-settling every turn.
fn reconstruct_settlement(transaction: &Transaction<'_>) -> Result<(), DatabaseError> {
    let heads: Vec<(String, String, String, Option<String>, Option<i64>)> = {
        let mut statement = transaction
            .prepare(
                "SELECT e.id, e.assistant_message_id, e.status, e.summary, e.enqueued_at
                 FROM companion_turn_effects e
                 JOIN companion_message_effects c
                   ON c.conversation_id = e.conversation_id
                  AND c.message_id = e.assistant_message_id AND c.actor = 'companion'
                 WHERE e.status IN ('ready', 'failed') AND c.settle_status = 'processing'",
            )
            .map_err(data_error)?;
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                ))
            })
            .map_err(data_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(data_error)?
    };
    for (effect_id, assistant_message_id, status, summary, enqueued_at) in heads {
        let memory_ids = |kind: &str| -> Result<Vec<MemoryId>, DatabaseError> {
            let mut statement = transaction
                .prepare(
                    "SELECT memory_id FROM companion_turn_effect_memory_changes
                     WHERE effect_id = ?1 AND change_kind = ?2 ORDER BY ordinal",
                )
                .map_err(data_error)?;
            let ids = statement
                .query_map(params![effect_id, kind], |row| row.get::<_, String>(0))
                .map_err(data_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(data_error)?;
            ids.into_iter()
                .map(|id| MemoryId::from_str(&id).map_err(data_error))
                .collect()
        };
        let (memory_changes_json, source_window_json) = if status == "ready" {
            let memory_changes = CompanionMemoryChanges {
                added: memory_ids("added")?,
                updated: memory_ids("updated")?,
                superseded: memory_ids("superseded")?,
            };
            let message_ids: Vec<MessageId> = {
                let mut statement = transaction
                    .prepare(
                        "SELECT message_id FROM companion_turn_effect_source_messages
                         WHERE effect_id = ?1 ORDER BY ordinal",
                    )
                    .map_err(data_error)?;
                statement
                    .query_map([&effect_id], |row| row.get::<_, String>(0))
                    .map_err(data_error)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(data_error)?
                    .into_iter()
                    .map(|id| MessageId::from_str(&id).map_err(data_error))
                    .collect::<Result<Vec<_>, _>>()?
            };
            let source_window = CompanionEffectSourceWindow {
                message_ids,
                enqueued_at: TimestampMillis::new(enqueued_at.ok_or_else(|| {
                    DatabaseError::DataMigration("a ready legacy effect has no enqueued_at".to_owned())
                })?),
            };
            (
                Some(serde_json::to_string(&memory_changes).map_err(data_error)?),
                Some(serde_json::to_string(&source_window).map_err(data_error)?),
            )
        } else {
            (None, None)
        };
        transaction
            .execute(
                "UPDATE companion_message_effects
                    SET settle_status = ?2, summary = ?3, enqueued_at = ?4,
                        memory_changes_json = ?5, source_messages_json = ?6
                  WHERE message_id = ?1 AND actor = 'companion' AND settle_status = 'processing'",
                params![
                    assistant_message_id,
                    status,
                    summary,
                    enqueued_at,
                    memory_changes_json,
                    source_window_json
                ],
            )
            .map_err(data_error)?;
    }
    Ok(())
}

/// Reconstructs the live memory-invalidation stop signal on the log from the
/// dynamic-memory suffix rewind records.
fn reconstruct_memory_invalidation(transaction: &Transaction<'_>) -> Result<(), DatabaseError> {
    let rewinds: Vec<(String, i64)> = {
        let mut statement = transaction
            .prepare(
                "SELECT invalidated_effect_ids_json, applied_at
                 FROM dynamic_memory_suffix_rewinds
                 WHERE invalidated_effect_ids_json IS NOT NULL",
            )
            .map_err(data_error)?;
        statement
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
            .map_err(data_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(data_error)?
    };
    for (json, applied_at) in rewinds {
        let message_ids: Vec<String> = serde_json::from_str(&json).map_err(data_error)?;
        for message_id in message_ids {
            transaction
                .execute(
                    "UPDATE companion_message_effects
                        SET memory_invalidated_at = ?2, updated_at = max(updated_at, ?2)
                      WHERE message_id = ?1 AND actor = 'companion'
                        AND memory_invalidated_at IS NULL",
                    params![message_id, applied_at],
                )
                .map_err(data_error)?;
        }
    }
    Ok(())
}

/// Retires the pre-consolidation tables. They reference one another, so the order
/// is children-before-parents — `invalidations`/`memory_changes`/`source_messages`
/// reference `companion_turn_effects`, which together with `emotion_deltas`/
/// `signal_changes` references `companion_turn_effect_drafts`. Dropping in this
/// order keeps every `DROP TABLE` valid with foreign keys still enforced, so the
/// migration needs no special foreign-key handling.
fn drop_legacy_tables(transaction: &Transaction<'_>) -> Result<(), DatabaseError> {
    transaction
        .execute_batch(
            "DROP TABLE IF EXISTS companion_turn_effect_invalidations;
             DROP TABLE IF EXISTS companion_turn_effect_memory_changes;
             DROP TABLE IF EXISTS companion_turn_effect_source_messages;
             DROP TABLE IF EXISTS companion_turn_effects;
             DROP TABLE IF EXISTS companion_turn_effect_emotion_deltas;
             DROP TABLE IF EXISTS companion_turn_effect_signal_changes;
             DROP TABLE IF EXISTS companion_turn_effect_drafts;
             DROP TABLE IF EXISTS companion_emotion_vectors;
             DROP TABLE IF EXISTS companion_state_signals;",
        )
        .map_err(data_error)
}
