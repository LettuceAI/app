//! Backup and restore of the `companion_message_effects` log.

use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;

use lettuce_companions::{
    CompanionRuntimeState, CompanionStateOwner, CompanionTurnEffect,
    CompanionTurnEffectRepositoryError as EffectError, CompanionTurnEffectSeed, EffectActor,
    EffectSource, MessageEffectOrigin,
};
use lettuce_transfer::BackupCompanionMessageEffect;
use lettuce_types::{CharacterId, ConversationId, MessageId, PersonaId, TimestampMillis};
use rusqlite::{OptionalExtension, Transaction, params};

use super::state_adapter::{effect_corrupt, effect_failure, seed_tail_effect_in};

fn parse<T: FromStr>(value: &str) -> Result<T, EffectError>
where
    T::Err: std::fmt::Debug,
{
    value.parse().map_err(effect_corrupt)
}

fn persona_key(persona_id: Option<PersonaId>) -> String {
    persona_id.map_or_else(|| "__default__".to_owned(), |id| id.to_string())
}

struct StoredRow {
    conversation_id: String,
    character_id: String,
    persona_id: Option<String>,
    message_id: String,
    actor: String,
    counterpart_character_id: Option<String>,
    source: String,
    ordinal: i64,
    run_id: Option<String>,
    event_json: Option<String>,
    pre_state_json: String,
    draft_json: String,
    calculated_state_json: String,
    created_at: i64,
    updated_at: i64,
}

/// Reads every log row in log order.
pub(crate) fn read_message_effects_in(
    tx: &Transaction<'_>,
) -> Result<Vec<BackupCompanionMessageEffect>, EffectError> {
    read_rows_in(tx, "ORDER BY id", [])
}

/// Reads the log rows of one message in the order of their key.
pub(crate) fn read_rows_of_message_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
) -> Result<Vec<BackupCompanionMessageEffect>, EffectError> {
    read_rows_in(
        tx,
        "WHERE conversation_id = ?1 AND message_id = ?2
         ORDER BY character_id, persona_key, source, ordinal",
        params![conversation_id.to_string(), message_id.to_string()],
    )
}

fn read_rows_in(
    tx: &Transaction<'_>,
    selection: &str,
    values: impl rusqlite::Params,
) -> Result<Vec<BackupCompanionMessageEffect>, EffectError> {
    let stored = tx
        .prepare(&format!(
            "SELECT conversation_id, character_id, persona_id, message_id, actor,
                    pre_state_json, draft_json, calculated_state_json, created_at, updated_at,
                    counterpart_character_id, source, ordinal, run_id, event_json
             FROM companion_message_effects {selection}"
        ))
        .and_then(|mut statement| {
            statement
                .query_map(values, |row| {
                    Ok(StoredRow {
                        conversation_id: row.get(0)?,
                        character_id: row.get(1)?,
                        persona_id: row.get(2)?,
                        message_id: row.get(3)?,
                        actor: row.get(4)?,
                        pre_state_json: row.get(5)?,
                        draft_json: row.get(6)?,
                        calculated_state_json: row.get(7)?,
                        created_at: row.get(8)?,
                        updated_at: row.get(9)?,
                        counterpart_character_id: row.get(10)?,
                        source: row.get(11)?,
                        ordinal: row.get(12)?,
                        run_id: row.get(13)?,
                        event_json: row.get(14)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(effect_failure)?;
    stored
        .into_iter()
        .map(|row| {
            Ok(BackupCompanionMessageEffect {
                conversation_id: parse(&row.conversation_id)?,
                character_id: parse(&row.character_id)?,
                persona_id: row.persona_id.as_deref().map(parse).transpose()?,
                message_id: parse(&row.message_id)?,
                actor: EffectActor::from_db_str(&row.actor)
                    .ok_or_else(|| effect_corrupt(&row.actor))?,
                origin: MessageEffectOrigin {
                    counterpart_character_id: row
                        .counterpart_character_id
                        .as_deref()
                        .map(parse)
                        .transpose()?,
                    source: EffectSource::from_db_str(&row.source)
                        .ok_or_else(|| effect_corrupt(&row.source))?,
                    ordinal: u32::try_from(row.ordinal).map_err(effect_corrupt)?,
                    run_id: row.run_id.as_deref().map(parse).transpose()?,
                    event_json: row.event_json,
                },
                pre_state: serde_json::from_str(&row.pre_state_json).map_err(effect_corrupt)?,
                draft: serde_json::from_str(&row.draft_json).map_err(effect_corrupt)?,
                calculated_state: serde_json::from_str(&row.calculated_state_json)
                    .map_err(effect_corrupt)?,
                created_at: TimestampMillis::new(row.created_at),
                updated_at: TimestampMillis::new(row.updated_at),
            })
        })
        .collect()
}

/// Writes backed-up log rows verbatim, in the order given.
pub(crate) fn insert_message_effects_in(
    tx: &Transaction<'_>,
    rows: &[BackupCompanionMessageEffect],
) -> Result<(), EffectError> {
    for row in rows {
        tx.execute(
            "INSERT INTO companion_message_effects (
               conversation_id, character_id, persona_key, persona_id, message_id, actor,
               pre_state_json, draft_json, calculated_state_json, created_at, updated_at,
               counterpart_character_id, source, ordinal, run_id, event_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                row.conversation_id.to_string(),
                row.character_id.to_string(),
                persona_key(row.persona_id),
                row.persona_id.map(|id| id.to_string()),
                row.message_id.to_string(),
                row.actor.as_db_str(),
                serde_json::to_string(&row.pre_state).map_err(effect_failure)?,
                serde_json::to_string(&row.draft).map_err(effect_failure)?,
                serde_json::to_string(&row.calculated_state).map_err(effect_failure)?,
                row.created_at.get(),
                row.updated_at.get(),
                row.origin.counterpart_character_id.map(|id| id.to_string()),
                row.origin.source.as_db_str(),
                row.origin.ordinal,
                row.origin.run_id.map(|id| id.to_string()),
                row.origin.event_json,
            ],
        )
        .map_err(effect_failure)?;
    }
    Ok(())
}

struct StoredDraft {
    created_at: TimestampMillis,
    seed: CompanionTurnEffectSeed,
    pre_state: Option<CompanionRuntimeState>,
}

struct TreeMessage {
    id: String,
    parent: Option<String>,
    ordinal: i64,
    tombstoned: bool,
}

fn stored_draft(
    effect: &CompanionTurnEffect,
    actor: EffectActor,
    carries_seed: bool,
) -> StoredDraft {
    let mut seed = if carries_seed {
        effect.seed.clone()
    } else {
        CompanionTurnEffectSeed::default()
    };
    let pre_state = seed.pre_state.take();
    seed.post_state = None;
    seed.actor = actor;
    StoredDraft {
        created_at: effect.created_at,
        seed,
        pre_state,
    }
}

/// The character of a direct chat that has effects but no companion session.
fn session_less_owner_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<Option<CompanionStateOwner>, EffectError> {
    let character: Option<String> = tx
        .query_row(
            "SELECT json_extract(kind_json, '$.value.details.character.source_id')
             FROM conversations WHERE id = ?1 AND kind = 'direct'",
            [conversation_id.to_string()],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(effect_failure)?
        .flatten();
    character
        .map(|character| {
            Ok(CompanionStateOwner {
                conversation_id,
                character_id: parse::<CharacterId>(&character)?,
                persona_id: None,
            })
        })
        .transpose()
}

/// Rebuilds the log from turn effects (pre-v4 backups, legacy imports): chains each chat's deltas, then pins its tail to `live`.
pub(crate) fn rebuild_log_from_turn_effects_in(
    tx: &Transaction<'_>,
    effects: &[CompanionTurnEffect],
    live: &HashMap<ConversationId, (CompanionStateOwner, CompanionRuntimeState)>,
    deleted: &std::collections::HashSet<String>,
) -> Result<(), EffectError> {
    let mut by_conversation = BTreeMap::<ConversationId, Vec<&CompanionTurnEffect>>::new();
    for conversation_id in live.keys() {
        by_conversation.entry(*conversation_id).or_default();
    }
    for effect in effects {
        by_conversation
            .entry(effect.conversation_id)
            .or_default()
            .push(effect);
    }
    for (conversation_id, effects) in by_conversation {
        let current = live.get(&conversation_id);
        let owner = match current {
            Some((owner, _)) => Some(*owner),
            None => session_less_owner_in(tx, conversation_id)?,
        };
        let Some(owner) = owner else {
            tracing::warn!(%conversation_id, "skipped companion effects of a chat without a character");
            continue;
        };
        if !chain_conversation_in(
            tx,
            owner,
            &effects,
            current.map(|(_, state)| state),
            deleted,
        )? {
            tracing::warn!(%conversation_id, "skipped companion effects of a chat whose character is missing");
            continue;
        }
    }
    Ok(())
}

fn chain_conversation_in(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
    effects: &[&CompanionTurnEffect],
    live: Option<&CompanionRuntimeState>,
    deleted: &std::collections::HashSet<String>,
) -> Result<bool, EffectError> {
    let Some(details) =
        crate::catalog::character_adapter::load_character_details(tx, owner.character_id)
            .map_err(effect_failure)?
    else {
        return Ok(false);
    };
    let config = details
        .character
        .defaults
        .companion_soul
        .unwrap_or_default();
    let defaults = config.relationship_defaults.clone();
    let state_0 = lettuce_companions::initial_runtime_state(&defaults);

    let messages: Vec<TreeMessage> = tx
        .prepare(
            "SELECT id, parent_message_id, timeline_ordinal, visibility
             FROM conversation_messages WHERE conversation_id = ?1
             ORDER BY timeline_ordinal",
        )
        .and_then(|mut statement| {
            statement
                .query_map([owner.conversation_id.to_string()], |row| {
                    let id: String = row.get(0)?;
                    // A restore marks its deleted messages last; until then deleted names them.
                    let tombstoned =
                        row.get::<_, String>(3)? == "tombstoned" || deleted.contains(&id);
                    Ok(TreeMessage {
                        id,
                        parent: row.get(1)?,
                        ordinal: row.get(2)?,
                        tombstoned,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(effect_failure)?;
    if messages.is_empty() {
        return Ok(true);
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

    // A retried turn targets the same message again; the newest effect is the one that survived.
    let mut ordered = effects.to_vec();
    ordered.sort_by_key(|effect| (effect.created_at, effect.id));
    let mut drafts = HashMap::<String, StoredDraft>::new();
    for effect in ordered {
        if let Some(user_message_id) = effect.user_message_id {
            drafts.insert(
                user_message_id.to_string(),
                stored_draft(effect, EffectActor::User, true),
            );
        }
        drafts.insert(
            effect.assistant_message_id.to_string(),
            stored_draft(
                effect,
                EffectActor::Companion,
                effect.user_message_id.is_none(),
            ),
        );
    }

    let key = persona_key(owner.persona_id);
    let persona_id = owner.persona_id.map(|id| id.to_string());
    let mut stack: Vec<(usize, CompanionRuntimeState)> = roots
        .iter()
        .rev()
        .map(|&index| (index, state_0.clone()))
        .collect();
    while let Some((index, incoming)) = stack.pop() {
        let mut state = incoming;
        if let Some(draft) = drafts.get(&messages[index].id) {
            let pre = draft.pre_state.clone().unwrap_or(state);
            state = lettuce_companions::replay_stored_turn(
                &pre,
                &defaults,
                &draft.seed,
                draft.created_at,
            );
            tx.execute(
                "INSERT INTO companion_message_effects (
                   conversation_id, character_id, persona_key, persona_id, message_id, actor,
                   pre_state_json, draft_json, calculated_state_json, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
                params![
                    owner.conversation_id.to_string(),
                    owner.character_id.to_string(),
                    key,
                    persona_id,
                    messages[index].id,
                    draft.seed.actor.as_db_str(),
                    serde_json::to_string(&pre).map_err(effect_failure)?,
                    serde_json::to_string(&draft.seed).map_err(effect_failure)?,
                    serde_json::to_string(&state).map_err(effect_failure)?,
                    draft.created_at.get()
                ],
            )
            .map_err(effect_failure)?;
        }
        for &child in children[index].iter().rev() {
            stack.push((child, state.clone()));
        }
    }

    if let Some(live) = live {
        pin_active_tail_in(tx, owner, live, &messages, &index_of, &drafts)?;
    }
    Ok(true)
}

/// Makes the active branch read back `live`, the restored current state.
fn pin_active_tail_in(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
    live: &CompanionRuntimeState,
    messages: &[TreeMessage],
    index_of: &HashMap<&str, usize>,
    drafts: &HashMap<String, StoredDraft>,
) -> Result<(), EffectError> {
    let tail: Option<String> = tx
        .query_row(
            "SELECT COALESCE(
                      (SELECT m.id FROM conversation_messages m
                       WHERE m.conversation_id = c.id AND m.branch_id = c.active_branch_id
                         AND m.visibility <> 'tombstoned'
                       ORDER BY m.timeline_ordinal DESC LIMIT 1),
                      b.head_message_id, b.fork_message_id)
             FROM conversations c
             JOIN conversation_branches b
               ON b.conversation_id = c.id AND b.id = c.active_branch_id
             WHERE c.id = ?1",
            [owner.conversation_id.to_string()],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(effect_corrupt)?
        .flatten();
    // Bounded by the message count so a corrupt parent cycle cannot hang the restore.
    let mut cursor = tail;
    let mut target = None;
    for _ in 0..=messages.len() {
        let Some(&index) = cursor.as_deref().and_then(|id| index_of.get(id)) else {
            break;
        };
        if drafts.contains_key(&messages[index].id) && !messages[index].tombstoned {
            target = Some(messages[index].id.as_str());
            break;
        }
        cursor = messages[index].parent.clone();
    }
    match target {
        Some(target) => tx
            .execute(
                "UPDATE companion_message_effects SET calculated_state_json = ?3
                 WHERE conversation_id = ?1 AND message_id = ?2 AND source = 'turn'",
                params![
                    owner.conversation_id.to_string(),
                    target,
                    serde_json::to_string(live).map_err(effect_failure)?
                ],
            )
            .map(drop)
            .map_err(effect_failure),
        None => seed_tail_effect_in(tx, owner, live, live.updated_at).map_err(effect_failure),
    }
}
