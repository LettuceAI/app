//! Companion state exchanged by sync.
//!
//! Three entities: a chat's Soul of a companion (`companion_soul`, facts only,
//! `<character>:<conversation>`), a companion conversation's registration with
//! its message log and continuity episode (`companion_session`) and scheduled
//! notes. Memory-job state of a log row stays on the device that wrote it, and
//! an episode's index and predecessor are numbered by each device, since two
//! devices may open companion sessions at the same time.

use lettuce_companions::{
    CompanionRuntimeState, CompanionScheduledNote, CompanionStateOwner, CompanionTurnEffectSeed,
    EffectActor, MessageEffectOrigin, SoulFact, SoulOwner, validate_runtime_state,
};
use lettuce_conversations::ConversationRepositoryError;
use lettuce_types::{CharacterId, ConversationId, MessageId, PersonaId, TimestampMillis};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::{companion::soul_adapter, memory::scheduled_note_adapter};

fn storage(error: impl std::fmt::Debug) -> ConversationRepositoryError {
    ConversationRepositoryError::Storage {
        reason: format!("{error:?}"),
    }
}

fn exists(
    transaction: &Transaction<'_>,
    sql: &str,
    value: &str,
) -> Result<bool, ConversationRepositoryError> {
    transaction
        .query_row(sql, [value], |row| row.get(0))
        .map_err(storage)
}

fn require_character(
    transaction: &Transaction<'_>,
    character_id: CharacterId,
) -> Result<(), ConversationRepositoryError> {
    if exists(
        transaction,
        "SELECT EXISTS(SELECT 1 FROM characters WHERE id = ?1)",
        &character_id.to_string(),
    )? {
        Ok(())
    } else {
        Err(ConversationRepositoryError::NotFound)
    }
}

fn ids(connection: &Connection, sql: &str) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare(sql)?
        .query_map([], |row| row.get(0))?
        .collect()
}

fn persona_key(persona_id: Option<PersonaId>) -> String {
    persona_id.map_or_else(|| "__default__".to_owned(), |id| id.to_string())
}

pub(crate) fn sync_soul_ids(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    ids(
        connection,
        "SELECT character_id || ':' || scope FROM companion_soul_states WHERE scope <> '' ORDER BY 1",
    )
}

pub(crate) fn sync_load_soul(
    transaction: &Transaction<'_>,
    owner: SoulOwner,
) -> Result<Option<Vec<SoulFact>>, ConversationRepositoryError> {
    Ok(soul_adapter::get_in(transaction, owner)
        .map_err(storage)?
        .map(|state| state.facts))
}

pub(crate) fn sync_replace_soul(
    transaction: &Transaction<'_>,
    owner: SoulOwner,
    facts: &[SoulFact],
) -> Result<(), ConversationRepositoryError> {
    let character_id = owner.character_id();
    require_character(transaction, character_id)?;
    let present: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?1)",
            [owner.conversation_id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if !present {
        return Err(ConversationRepositoryError::NotFound);
    }
    if sync_load_soul(transaction, owner)?.as_deref() == Some(facts) {
        return Ok(());
    }
    let now = TimestampMillis::now().map_err(storage)?;
    soul_adapter::replace_facts_in(transaction, owner, facts, now).map_err(
        |error| match error {
            lettuce_companions::SoulRepositoryError::Invalid(_) => {
                ConversationRepositoryError::Invalid(
                    lettuce_conversations::ValidationError::InvalidValue { field: "sync.soul" },
                )
            }
            _ => ConversationRepositoryError::Storage {
                reason: "sync replace soul: a stored value is not recognised".to_owned(),
            },
        },
    )?;
    transaction
        .execute(
            "UPDATE companion_soul_states SET revision = revision + 1, updated_at = max(updated_at, ?2) WHERE character_id = ?1 AND scope = ?3",
            params![character_id.to_string(), now.get(), soul_adapter::scope(owner)],
        )
        .map_err(storage)?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyncCompanionSession {
    pub character_id: CharacterId,
    pub persona_id: Option<PersonaId>,
    pub initial_hash: String,
    pub episode_started_at: Option<TimestampMillis>,
    pub episode_ended_at: Option<TimestampMillis>,
}

/// One log row travelling with its message: the state before the message, its delta, the state after.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyncCompanionMessageEffect {
    pub character_id: CharacterId,
    pub persona_id: Option<PersonaId>,
    pub actor: EffectActor,
    #[serde(default, skip_serializing_if = "MessageEffectOrigin::is_default")]
    pub origin: MessageEffectOrigin,
    pub pre_state: CompanionRuntimeState,
    pub draft: CompanionTurnEffectSeed,
    pub calculated_state: CompanionRuntimeState,
    pub created_at: TimestampMillis,
}

pub(crate) fn load_message_effects(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
) -> Result<Vec<SyncCompanionMessageEffect>, ConversationRepositoryError> {
    let rows = crate::conversation::companion_log_transfer::read_rows_of_message_in(
        transaction,
        conversation_id,
        message_id,
    )
    .map_err(storage)?;
    Ok(rows
        .into_iter()
        .map(|row| SyncCompanionMessageEffect {
            character_id: row.character_id,
            persona_id: row.persona_id,
            actor: row.actor,
            origin: row.origin,
            pre_state: row.pre_state,
            draft: row.draft,
            calculated_state: row.calculated_state,
            created_at: row.created_at,
        })
        .collect())
}

/// Replaces the message's log rows with the incoming ones; a row whose character has not arrived yet waits.
pub(crate) fn replace_message_effects(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
    effects: &[SyncCompanionMessageEffect],
) -> Result<(), ConversationRepositoryError> {
    let conversation = conversation_id.to_string();
    let message = message_id.to_string();
    for effect in effects {
        require_character(transaction, effect.character_id)?;
        if effect.origin.validate(effect.character_id).is_err()
            || effect.draft.validate().is_err()
            || validate_runtime_state(&effect.pre_state).is_err()
            || validate_runtime_state(&effect.calculated_state).is_err()
        {
            return Err(ConversationRepositoryError::Invalid(
                lettuce_conversations::ValidationError::InvalidValue {
                    field: "sync.companion_effect",
                },
            ));
        }
    }
    let kept = serde_json::to_string(
        &effects
            .iter()
            .map(|effect| {
                format!(
                    "{}:{}:{}:{}",
                    effect.character_id,
                    persona_key(effect.persona_id),
                    effect.origin.source.as_db_str(),
                    effect.origin.ordinal
                )
            })
            .collect::<Vec<_>>(),
    )
    .map_err(storage)?;
    transaction
        .execute(
            "DELETE FROM companion_message_effects
              WHERE conversation_id = ?1 AND message_id = ?2
                AND character_id || ':' || persona_key || ':' || source || ':' || ordinal NOT IN (SELECT value FROM json_each(?3))",
            params![conversation, message, kept],
        )
        .map_err(storage)?;
    for effect in effects {
        transaction
            .execute(
                "INSERT INTO companion_message_effects (
                   conversation_id, character_id, persona_key, persona_id, message_id, actor,
                   pre_state_json, draft_json, calculated_state_json, created_at, updated_at,
                   counterpart_character_id, source, ordinal, run_id, event_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?11, ?12, ?13, ?14, ?15)
                 ON CONFLICT (message_id, character_id, persona_key, source, ordinal) DO UPDATE SET
                   conversation_id = excluded.conversation_id,
                   actor = excluded.actor,
                   counterpart_character_id = excluded.counterpart_character_id,
                   run_id = excluded.run_id,
                   event_json = excluded.event_json,
                   pre_state_json = excluded.pre_state_json,
                   draft_json = excluded.draft_json,
                   calculated_state_json = excluded.calculated_state_json,
                   created_at = excluded.created_at,
                   updated_at = max(companion_message_effects.updated_at, excluded.created_at)",
                params![
                    conversation,
                    effect.character_id.to_string(),
                    persona_key(effect.persona_id),
                    effect.persona_id.map(|id| id.to_string()),
                    message,
                    effect.actor.as_db_str(),
                    serde_json::to_string(&effect.pre_state).map_err(storage)?,
                    serde_json::to_string(&effect.draft).map_err(storage)?,
                    serde_json::to_string(&effect.calculated_state).map_err(storage)?,
                    effect.created_at.get(),
                    effect
                        .origin
                        .counterpart_character_id
                        .map(|id| id.to_string()),
                    effect.origin.source.as_db_str(),
                    effect.origin.ordinal,
                    effect.origin.run_id.map(|id| id.to_string()),
                    effect.origin.event_json,
                ],
            )
            .map_err(storage)?;
    }
    Ok(())
}

pub(crate) fn sync_session_ids(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    ids(
        connection,
        "SELECT conversation_id FROM companion_session_states ORDER BY conversation_id",
    )
}

type SessionRow = (String, Option<String>, Vec<u8>);

pub(crate) fn sync_load_session(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<Option<SyncCompanionSession>, ConversationRepositoryError> {
    let row: Option<SessionRow> = transaction
        .query_row(
            "SELECT character_id, persona_id, initial_hash
               FROM companion_session_states WHERE conversation_id = ?1",
            [conversation_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(storage)?;
    let Some((character, persona, initial_hash)) = row else {
        return Ok(None);
    };
    let character_id: CharacterId = character.parse().map_err(storage)?;
    let persona_id: Option<PersonaId> =
        persona.map(|id| id.parse()).transpose().map_err(storage)?;
    let episode: Option<(i64, Option<i64>)> = transaction
        .query_row(
            "SELECT started_at, ended_at FROM companion_continuity_episodes WHERE conversation_id = ?1",
            [conversation_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(storage)?;
    Ok(Some(SyncCompanionSession {
        character_id,
        persona_id,
        initial_hash: blake3::Hash::from_slice(&initial_hash)
            .map_err(storage)?
            .to_hex()
            .to_string(),
        episode_started_at: episode.map(|(started, _)| TimestampMillis::new(started)),
        episode_ended_at: episode
            .and_then(|(_, ended)| ended)
            .map(TimestampMillis::new),
    }))
}

/// Writes a synced companion session once its conversation and character exist. A new continuity episode takes the next local index after the
/// latest episode of the same character and persona.
pub(crate) fn sync_replace_session(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    session: &SyncCompanionSession,
) -> Result<(), ConversationRepositoryError> {
    if !exists(
        transaction,
        "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?1)",
        &conversation_id.to_string(),
    )? || !exists(
        transaction,
        "SELECT EXISTS(SELECT 1 FROM characters WHERE id = ?1)",
        &session.character_id.to_string(),
    )? {
        return Err(ConversationRepositoryError::NotFound);
    }
    if !crate::conversation::state_adapter::conversation_has_direct_character_in(
        transaction,
        conversation_id,
        session.character_id,
    )
    .map_err(storage)?
    {
        return Err(ConversationRepositoryError::Invalid(
            lettuce_conversations::ValidationError::InvalidValue {
                field: "sync.companion_session",
            },
        ));
    }
    let key = persona_key(session.persona_id);
    if session.episode_started_at.is_some()
        && sync_load_session(transaction, conversation_id)?.as_ref() == Some(session)
    {
        return Ok(());
    }
    let initial_hash = blake3::Hash::from_hex(&session.initial_hash).map_err(storage)?;
    let now = TimestampMillis::now().map_err(storage)?;
    transaction
        .execute(
            "INSERT INTO companion_session_states (
               conversation_id, character_id, persona_key, persona_id, initial_hash,
               created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT (conversation_id) DO UPDATE SET
               persona_key = excluded.persona_key,
               persona_id = excluded.persona_id,
               updated_at = max(companion_session_states.updated_at, excluded.updated_at)
             WHERE companion_session_states.persona_key <> excluded.persona_key",
            params![
                conversation_id.to_string(),
                session.character_id.to_string(),
                key,
                session.persona_id.map(|id| id.to_string()),
                initial_hash.as_bytes().as_slice(),
                now.get(),
            ],
        )
        .map_err(storage)?;
    let Some(started_at) = session.episode_started_at else {
        let owner = CompanionStateOwner {
            conversation_id,
            character_id: session.character_id,
            persona_id: session.persona_id,
        };
        crate::conversation::state_adapter::ensure_continuity_episode_in(transaction, owner, now)
            .map_err(storage)?;
        return Ok(());
    };
    let ended_at = session.episode_ended_at.map(|ended| ended.max(started_at));
    let updated_at = ended_at.unwrap_or(started_at);
    if exists(
        transaction,
        "SELECT EXISTS(SELECT 1 FROM companion_continuity_episodes WHERE conversation_id = ?1)",
        &conversation_id.to_string(),
    )? {
        transaction
            .execute(
                "UPDATE companion_continuity_episodes
                    SET ended_at = CASE WHEN ?2 IS NULL THEN NULL ELSE max(started_at, ?2) END,
                        updated_at = max(updated_at, started_at, COALESCE(?2, started_at), ?3)
                  WHERE conversation_id = ?1",
                params![
                    conversation_id.to_string(),
                    ended_at.map(TimestampMillis::get),
                    updated_at.get(),
                ],
            )
            .map_err(storage)?;
        return Ok(());
    }
    let previous: Option<String> = transaction
        .query_row(
            "SELECT conversation_id FROM companion_continuity_episodes
              WHERE character_id = ?1 AND persona_key = ?2 AND started_at <= ?3
              ORDER BY started_at DESC, episode_index DESC LIMIT 1",
            params![session.character_id.to_string(), key, started_at.get()],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    let index: i64 = transaction
        .query_row(
            "SELECT COALESCE(MAX(episode_index), 0) + 1 FROM companion_continuity_episodes
              WHERE character_id = ?1 AND persona_key = ?2",
            params![session.character_id.to_string(), key],
            |row| row.get(0),
        )
        .map_err(storage)?;
    transaction
        .execute(
            "INSERT INTO companion_continuity_episodes (
               conversation_id, character_id, persona_key, persona_id, episode_index,
               previous_conversation_id, started_at, ended_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                conversation_id.to_string(),
                session.character_id.to_string(),
                key,
                session.persona_id.map(|id| id.to_string()),
                index,
                previous,
                started_at.get(),
                ended_at.map(TimestampMillis::get),
                updated_at.get(),
            ],
        )
        .map_err(storage)?;
    Ok(())
}

pub(crate) fn sync_note_ids(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    ids(
        connection,
        "SELECT id FROM companion_scheduled_notes ORDER BY id",
    )
}

pub(crate) fn sync_load_note(
    transaction: &Transaction<'_>,
    id: uuid::Uuid,
) -> Result<Option<CompanionScheduledNote>, ConversationRepositoryError> {
    scheduled_note_adapter::load_in(transaction, id).map_err(storage)
}

pub(crate) fn sync_replace_note(
    transaction: &Transaction<'_>,
    note: &CompanionScheduledNote,
) -> Result<(), ConversationRepositoryError> {
    require_character(transaction, note.character_id)?;
    note.validate().map_err(|_| {
        ConversationRepositoryError::Invalid(lettuce_conversations::ValidationError::InvalidValue {
            field: "sync.scheduled_note",
        })
    })?;
    transaction
        .execute(
            "DELETE FROM companion_scheduled_notes WHERE id = ?1",
            [note.id.to_string()],
        )
        .map_err(storage)?;
    scheduled_note_adapter::insert_restored_note_in(transaction, note).map_err(storage)
}

pub(crate) fn sync_delete_note(
    transaction: &Transaction<'_>,
    id: &str,
) -> Result<bool, ConversationRepositoryError> {
    transaction
        .execute("DELETE FROM companion_scheduled_notes WHERE id = ?1", [id])
        .map_err(storage)?;
    Ok(true)
}
