use std::str::FromStr;

use blake3::Hasher;
use lettuce_companions::{
    CompanionContinueRepositoryError, CompanionContinuityEpisode, CompanionConversationContinuer,
    CompanionConversationCreator, CompanionConversationEditor, CompanionConversationFinalizer,
    CompanionConversationSender, CompanionEditRepositoryError, CompanionFinalizeRepositoryError,
    PreparedCompanionEdit, PreparedCompanionReply, CompanionEffectSourceWindow,
    CompanionEmotionDelta, CompanionLaunchRepositoryError, CompanionMemoryChanges,
    CompanionRuntimeState, CompanionSendRepositoryError, CompanionSignalChanges,
    CompanionStateApplyReceipt, CompanionStateOwner, CompanionStateReplacement,
    CompanionStateRepository, CompanionStateRepositoryError, CompanionStateSnapshot,
    CompanionTurnEffect, CompanionTurnEffectOutcome, CompanionTurnEffectRepository,
    CompanionTurnEffectRepositoryError, CompanionTurnEffectSeed, CompanionTurnEffectStatus,
    EffectActor, EmotionVector, EmotionalState, PreparedCompanionContinue, PreparedCompanionLaunch,
    PreparedCompanionSend, RelationshipDelta, RelationshipState, validate_runtime_state,
};
use lettuce_types::{
    CharacterId, CompanionEffectId, ConversationId, GenerationAttemptId, GenerationTurnId, MemoryId,
    MessageId, OperationRecordId, PersonaId, Revision, TimestampMillis, UsageEventId,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::Database;

type Error = CompanionStateRepositoryError;

pub(crate) fn conversation_state_error(
    error: Error,
) -> lettuce_conversations::ConversationRepositoryError {
    match error {
        Error::AlreadyExists | Error::Conflict | Error::OperationMismatch => {
            lettuce_conversations::ConversationRepositoryError::Conflict
        }
        Error::Invalid { reason } | Error::Corrupt { reason } | Error::Failure { reason } => {
            lettuce_conversations::ConversationRepositoryError::Storage { reason }
        }
        _ => lettuce_conversations::ConversationRepositoryError::Storage {
            reason: "conversation state error: a stored value is not recognised".to_owned(),
        },
    }
}

fn failure(error: impl std::fmt::Debug) -> Error {
    Error::Failure {
        reason: format!("{error:?}"),
    }
}

fn corrupt(error: impl std::fmt::Debug) -> Error {
    Error::Corrupt {
        reason: format!("{error:?}"),
    }
}

fn persona_key(owner: CompanionStateOwner) -> String {
    owner
        .persona_id
        .map(|value| value.to_string())
        .unwrap_or_else(|| "__default__".to_owned())
}

fn parse_companion_id<T: FromStr>(value: String) -> Result<T, Error> {
    value.parse().map_err(|_| Error::Corrupt {
        reason: "a stored companion id could not be parsed".to_owned(),
    })
}

fn sql_revision(value: Revision) -> Result<i64, Error> {
    i64::try_from(value.get()).map_err(corrupt)
}

fn parse_revision(value: i64) -> Result<Revision, Error> {
    let value = u64::try_from(value).map_err(corrupt)?;
    (value > 0)
        .then(|| Revision::new(value))
        .ok_or_else(|| Error::Corrupt {
            reason: "a stored companion revision is zero".to_owned(),
        })
}

fn vector_values(vector: &EmotionVector) -> [f64; 10] {
    [
        vector.warmth,
        vector.trust,
        vector.calm,
        vector.vulnerability,
        vector.longing,
        vector.hurt,
        vector.tension,
        vector.irritation,
        vector.affection_intensity,
        vector.reassurance_need,
    ]
}

fn insert_vector(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    kind: &str,
    vector: &EmotionVector,
) -> Result<(), Error> {
    let values = vector_values(vector);
    tx.execute(
        "INSERT INTO companion_emotion_vectors (
           conversation_id, kind, warmth, trust, calm, vulnerability, longing,
           hurt, tension, irritation, affection_intensity, reassurance_need
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            conversation_id.to_string(),
            kind,
            values[0],
            values[1],
            values[2],
            values[3],
            values[4],
            values[5],
            values[6],
            values[7],
            values[8],
            values[9]
        ],
    )
    .map_err(failure)?;
    Ok(())
}

pub(crate) fn replace_vectors(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    emotional: &EmotionalState,
) -> Result<(), Error> {
    tx.execute(
        "DELETE FROM companion_emotion_vectors WHERE conversation_id = ?1",
        [conversation_id.to_string()],
    )
    .map_err(failure)?;
    for (kind, vector) in [
        ("felt", &emotional.felt),
        ("expressed", &emotional.expressed),
        ("blocked", &emotional.blocked),
        ("momentum", &emotional.momentum),
    ] {
        insert_vector(tx, conversation_id, kind, vector)?;
    }
    Ok(())
}

pub(crate) fn replace_signals(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    emotional: &EmotionalState,
    active_signals: &[String],
) -> Result<(), Error> {
    tx.execute(
        "DELETE FROM companion_state_signals WHERE conversation_id = ?1",
        [conversation_id.to_string()],
    )
    .map_err(failure)?;
    for (scope, values) in [
        ("driver", emotional.active_drivers.as_slice()),
        ("active", active_signals),
    ] {
        for (ordinal, value) in values.iter().enumerate() {
            tx.execute(
                "INSERT INTO companion_state_signals (conversation_id, scope, ordinal, value)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    conversation_id.to_string(),
                    scope,
                    i64::try_from(ordinal).map_err(corrupt)?,
                    value
                ],
            )
            .map_err(failure)?;
        }
    }
    Ok(())
}

pub(crate) fn read_vector(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    kind: &str,
) -> Result<EmotionVector, Error> {
    tx.query_row(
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
    .map_err(corrupt)
}

pub(crate) fn read_signals(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    scope: &str,
) -> Result<Vec<String>, Error> {
    let mut statement = tx
        .prepare(
            "SELECT value FROM companion_state_signals
             WHERE conversation_id = ?1 AND scope = ?2 ORDER BY ordinal",
        )
        .map_err(corrupt)?;
    statement
        .query_map(params![conversation_id.to_string(), scope], |row| {
            row.get(0)
        })
        .map_err(corrupt)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(corrupt)
}

/// The conversation's state with the relationship of the owner's persona. A
/// persona the conversation switched to that has no stored relationship reads
/// the conversation's current one, which the next write stores under it.
pub(crate) fn get_in(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
) -> Result<Option<CompanionStateSnapshot>, Error> {
    let row = tx
        .query_row(
            "SELECT character_id, persona_id, confidence, emotional_updated_at,
                    state_updated_at, revision
             FROM companion_session_states WHERE conversation_id = ?1",
            [owner.conversation_id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, f64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            },
        )
        .optional()
        .map_err(corrupt)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let stored_character = CharacterId::from_str(&row.0).map_err(corrupt)?;
    let stored_persona = row
        .1
        .map(|value| PersonaId::from_str(&value).map_err(corrupt))
        .transpose()?;
    if stored_character != owner.character_id {
        return Err(Error::Corrupt {
            reason: "the stored companion state belongs to another character".to_owned(),
        });
    }
    let relationship = read_relationship(tx, owner)?;
    let relationship = match relationship {
        Some(relationship) => relationship,
        None if stored_persona != owner.persona_id => read_relationship(
            tx,
            CompanionStateOwner {
                persona_id: stored_persona,
                ..owner
            },
        )?
        .ok_or_else(|| Error::Corrupt {
            reason: "the relationship of the stored persona is missing".to_owned(),
        })?,
        None => {
            return Err(Error::Corrupt {
                reason: "the relationship state of the companion is missing".to_owned(),
            });
        }
    };
    let state = CompanionRuntimeState {
        emotional_state: EmotionalState {
            felt: read_vector(tx, owner.conversation_id, "felt")?,
            expressed: read_vector(tx, owner.conversation_id, "expressed")?,
            blocked: read_vector(tx, owner.conversation_id, "blocked")?,
            momentum: read_vector(tx, owner.conversation_id, "momentum")?,
            active_drivers: read_signals(tx, owner.conversation_id, "driver")?,
            confidence: row.2,
            updated_at: TimestampMillis::new(row.3),
        },
        relationship_state: relationship.0,
        active_signals: read_signals(tx, owner.conversation_id, "active")?,
        updated_at: TimestampMillis::new(row.4),
    };
    validate_runtime_state(&state).map_err(|error| Error::Corrupt {
        reason: format!("the stored runtime state is invalid: {error:?}"),
    })?;
    Ok(Some(CompanionStateSnapshot {
        owner,
        session_revision: parse_revision(row.5)?,
        relationship_revision: parse_revision(relationship.1)?,
        state,
    }))
}

pub(crate) fn read_private_relationships_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<Option<Vec<lettuce_transfer::BackupCompanionRelationship>>, Error> {
    if !uses_private_relationship(tx, conversation_id)? {
        return Ok(None);
    }
    let mut statement = tx.prepare("SELECT character_id, persona_id, closeness, trust, affection, tension, stability, interaction_count, last_interaction_at, revision, created_at, updated_at FROM companion_conversation_relationship_states WHERE conversation_id = ?1 ORDER BY persona_key").map_err(corrupt)?;
    let rows = statement
        .query_map([conversation_id.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                RelationshipState {
                    closeness: row.get(2)?,
                    trust: row.get(3)?,
                    affection: row.get(4)?,
                    tension: row.get(5)?,
                    stability: row.get(6)?,
                    interaction_count: row.get(7)?,
                    last_interaction_at: TimestampMillis::new(row.get(8)?),
                },
                row.get::<_, i64>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, i64>(11)?,
            ))
        })
        .map_err(corrupt)?;
    let mut values = Vec::new();
    for row in rows {
        let (character, persona, state, revision, created, updated) = row.map_err(corrupt)?;
        values.push(lettuce_transfer::BackupCompanionRelationship {
            character_id: character.parse().map_err(corrupt)?,
            persona_id: persona.map(|id| id.parse()).transpose().map_err(corrupt)?,
            state,
            revision: parse_revision(revision)?,
            created_at: TimestampMillis::new(created),
            updated_at: TimestampMillis::new(updated),
        });
    }
    if values.is_empty() {
        return Err(Error::Corrupt {
            reason: "the conversation has no stored relationship rows".to_owned(),
        });
    }
    Ok(Some(values))
}

pub(crate) fn write_private_relationships_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    values: &[lettuce_transfer::BackupCompanionRelationship],
) -> Result<(), Error> {
    if values.is_empty() {
        return Err(Error::Invalid {
            reason: "the relationship backup has no values".to_owned(),
        });
    }
    tx.execute(
        "UPDATE companion_session_states SET private_relationship = 1 WHERE conversation_id = ?1",
        [conversation_id.to_string()],
    )
    .map_err(failure)?;
    for value in values {
        let state = &value.state;
        tx.execute("INSERT INTO companion_conversation_relationship_states (conversation_id, character_id, persona_key, persona_id, closeness, trust, affection, tension, stability, interaction_count, last_interaction_at, revision, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14) ON CONFLICT(conversation_id, persona_key) DO UPDATE SET closeness = excluded.closeness, trust = excluded.trust, affection = excluded.affection, tension = excluded.tension, stability = excluded.stability, interaction_count = excluded.interaction_count, last_interaction_at = excluded.last_interaction_at, revision = companion_conversation_relationship_states.revision + 1, updated_at = max(companion_conversation_relationship_states.updated_at, excluded.updated_at)", params![conversation_id.to_string(), value.character_id.to_string(), value.persona_id.map(|id| id.to_string()).unwrap_or_else(|| "__default__".into()), value.persona_id.map(|id| id.to_string()), state.closeness, state.trust, state.affection, state.tension, state.stability, i64::from(state.interaction_count), state.last_interaction_at.get(), sql_revision(value.revision)?, value.created_at.get(), value.updated_at.get()]).map_err(failure)?;
    }
    Ok(())
}

pub(crate) fn copy_state_in(
    tx: &Transaction<'_>,
    source: CompanionStateOwner,
    target: CompanionStateOwner,
    now: TimestampMillis,
) -> Result<(), Error> {
    let stored = get_in(tx, source)?.ok_or(Error::NotFound)?;
    create_in(tx, target, &stored.state, now)?;
    let mut relationships = read_private_relationships_in(tx, source.conversation_id)?
        .unwrap_or_else(|| {
            vec![lettuce_transfer::BackupCompanionRelationship {
                character_id: source.character_id,
                persona_id: source.persona_id,
                state: stored.state.relationship_state.clone(),
                revision: Revision::INITIAL,
                created_at: now,
                updated_at: now,
            }]
        });
    for value in &mut relationships {
        value.revision = Revision::INITIAL;
        value.created_at = now;
        value.updated_at = now;
    }
    if !relationships
        .iter()
        .any(|value| value.persona_id == target.persona_id)
    {
        relationships.push(lettuce_transfer::BackupCompanionRelationship {
            character_id: target.character_id,
            persona_id: target.persona_id,
            state: stored.state.relationship_state,
            revision: Revision::INITIAL,
            created_at: now,
            updated_at: now,
        });
    }
    write_private_relationships_in(tx, target.conversation_id, &relationships)?;
    let episode: (i64, Option<i64>, i64, Option<String>) = tx.query_row("SELECT started_at, ended_at, updated_at, previous_conversation_id FROM companion_continuity_episodes WHERE conversation_id = ?1", [source.conversation_id.to_string()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))).map_err(corrupt)?;
    let index: i64 = tx.query_row("SELECT coalesce(max(episode_index), 0) + 1 FROM companion_continuity_episodes WHERE character_id = ?1 AND persona_key = ?2", params![target.character_id.to_string(), persona_key(target)], |row| row.get(0)).map_err(corrupt)?;
    tx.execute("INSERT INTO companion_continuity_episodes (conversation_id, character_id, persona_key, persona_id, episode_index, previous_conversation_id, started_at, ended_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)", params![target.conversation_id.to_string(), target.character_id.to_string(), persona_key(target), target.persona_id.map(|id| id.to_string()), index, episode.3, episode.0, episode.1, episode.2]).map_err(failure)?;
    Ok(())
}

fn uses_private_relationship(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<bool, Error> {
    tx.query_row(
        "SELECT private_relationship FROM companion_session_states WHERE conversation_id = ?1",
        [conversation_id.to_string()],
        |row| row.get(0),
    )
    .optional()
    .map_err(corrupt)
    .map(|value| value.unwrap_or(false))
}

/// The relationship stored for the owner's character and persona.
fn read_relationship(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
) -> Result<Option<(RelationshipState, i64)>, Error> {
    let key = persona_key(owner);
    let private = uses_private_relationship(tx, owner.conversation_id)?;
    let sql = if private {
        "SELECT closeness, trust, affection, tension, stability, interaction_count, last_interaction_at, revision FROM companion_conversation_relationship_states WHERE conversation_id = ?1 AND persona_key = ?2"
    } else {
        "SELECT closeness, trust, affection, tension, stability, interaction_count,
                    last_interaction_at, revision
             FROM companion_relationship_states
             WHERE character_id = ?1 AND persona_key = ?2"
    };
    tx.query_row(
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
            Ok((
                RelationshipState {
                    closeness: row.get(0)?,
                    trust: row.get(1)?,
                    affection: row.get(2)?,
                    tension: row.get(3)?,
                    stability: row.get(4)?,
                    interaction_count: row.get(5)?,
                    last_interaction_at: TimestampMillis::new(row.get(6)?),
                },
                row.get::<_, i64>(7)?,
            ))
        },
    )
    .optional()
    .map_err(corrupt)
}

fn put_hash_part(hasher: &mut Hasher, value: &[u8]) {
    hasher.update(&(value.len() as u64).to_le_bytes());
    hasher.update(value);
}

fn state_hash(state: &CompanionRuntimeState) -> [u8; 32] {
    let mut hasher = Hasher::new();
    for vector in [
        &state.emotional_state.felt,
        &state.emotional_state.expressed,
        &state.emotional_state.blocked,
        &state.emotional_state.momentum,
    ] {
        for value in vector_values(vector) {
            hasher.update(&value.to_bits().to_le_bytes());
        }
    }
    for values in [
        state.emotional_state.active_drivers.as_slice(),
        state.active_signals.as_slice(),
    ] {
        hasher.update(&(values.len() as u64).to_le_bytes());
        for value in values {
            put_hash_part(&mut hasher, value.as_bytes());
        }
    }
    hasher.update(&state.emotional_state.confidence.to_bits().to_le_bytes());
    hasher.update(&state.emotional_state.updated_at.get().to_le_bytes());
    let relationship = &state.relationship_state;
    for value in [
        relationship.closeness,
        relationship.trust,
        relationship.affection,
        relationship.tension,
        relationship.stability,
    ] {
        hasher.update(&value.to_bits().to_le_bytes());
    }
    hasher.update(&relationship.interaction_count.to_le_bytes());
    hasher.update(&relationship.last_interaction_at.get().to_le_bytes());
    hasher.update(&state.updated_at.get().to_le_bytes());
    *hasher.finalize().as_bytes()
}

fn replacement_hash(replacement: &CompanionStateReplacement) -> [u8; 32] {
    let mut hasher = Hasher::new();
    hasher.update(&replacement.expected_session_revision.get().to_le_bytes());
    hasher.update(
        &replacement
            .expected_relationship_revision
            .get()
            .to_le_bytes(),
    );
    hasher.update(&replacement.applied_at.get().to_le_bytes());
    hasher.update(&state_hash(&replacement.state));
    *hasher.finalize().as_bytes()
}

fn load_receipt(
    tx: &Transaction<'_>,
    operation_id: OperationRecordId,
) -> Result<Option<(CompanionStateApplyReceipt, Vec<u8>)>, Error> {
    tx.query_row(
        "SELECT conversation_id, character_id, persona_key, expected_session_revision,
                resulting_session_revision, expected_relationship_revision,
                resulting_relationship_revision, applied_at, change_hash
         FROM companion_state_apply_receipts WHERE operation_id = ?1",
        [operation_id.to_string()],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, Vec<u8>>(8)?,
            ))
        },
    )
    .optional()
    .map_err(corrupt)?
    .map(|row| {
        let persona_id = (row.2 != "__default__")
            .then(|| PersonaId::from_str(&row.2).map_err(corrupt))
            .transpose()?;
        let receipt = CompanionStateApplyReceipt {
            operation_id,
            owner: CompanionStateOwner {
                conversation_id: ConversationId::from_str(&row.0).map_err(corrupt)?,
                character_id: CharacterId::from_str(&row.1).map_err(corrupt)?,
                persona_id,
            },
            expected_session_revision: parse_revision(row.3)?,
            resulting_session_revision: parse_revision(row.4)?,
            expected_relationship_revision: parse_revision(row.5)?,
            resulting_relationship_revision: parse_revision(row.6)?,
            applied_at: TimestampMillis::new(row.7),
        };
        if receipt.resulting_session_revision
            != receipt.expected_session_revision.next().map_err(corrupt)?
            || receipt.resulting_relationship_revision
                != receipt
                    .expected_relationship_revision
                    .next()
                    .map_err(corrupt)?
            || row.8.len() != 32
        {
            return Err(Error::Corrupt {
                reason: "a stored receipt has a non-consecutive revision or a bad digest length"
                    .to_owned(),
            });
        }
        Ok((receipt, row.8))
    })
    .transpose()
}

pub(crate) fn create_in(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
    initial: &CompanionRuntimeState,
    now: TimestampMillis,
) -> Result<CompanionStateSnapshot, Error> {
    validate_runtime_state(initial)?;
    let initial_hash = state_hash(initial);
    let valid_owner = tx
        .query_row(
            "SELECT EXISTS(
               SELECT 1 FROM conversations AS conversation
               JOIN conversation_participants AS participant
                 ON participant.conversation_id = conversation.id
               WHERE conversation.id = ?1 AND conversation.kind = 'direct'
                 AND participant.role = 'character'
                 AND participant.source_kind = 'character' AND participant.source_id = ?2
             )",
            params![
                owner.conversation_id.to_string(),
                owner.character_id.to_string()
            ],
            |row| row.get::<_, bool>(0),
        )
        .map_err(corrupt)?;
    if !valid_owner {
        return Err(Error::Invalid {
            reason: "the state owner does not match a stored conversation".to_owned(),
        });
    }
    if let Some(existing) = get_in(tx, owner)? {
        let stored_hash = tx
            .query_row(
                "SELECT initial_hash FROM companion_session_states WHERE conversation_id = ?1",
                [owner.conversation_id.to_string()],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .map_err(corrupt)?;
        return if stored_hash.as_slice() == initial_hash {
            Ok(existing)
        } else {
            Err(Error::AlreadyExists)
        };
    }
    let key = persona_key(owner);
    let relationship = &initial.relationship_state;
    tx.execute(
        "INSERT OR IGNORE INTO companion_relationship_states (
           character_id, persona_key, persona_id, closeness, trust, affection, tension,
           stability, interaction_count, last_interaction_at, revision, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1, ?11, ?11)",
        params![
            owner.character_id.to_string(),
            key,
            owner.persona_id.map(|id| id.to_string()),
            relationship.closeness,
            relationship.trust,
            relationship.affection,
            relationship.tension,
            relationship.stability,
            i64::from(relationship.interaction_count),
            relationship.last_interaction_at.get(),
            now.get()
        ],
    )
    .map_err(failure)?;
    let emotional = &initial.emotional_state;
    tx.execute(
        "INSERT INTO companion_session_states (
           conversation_id, character_id, persona_key, persona_id, initial_hash, confidence,
           emotional_updated_at, state_updated_at, revision, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9, ?9)",
        params![
            owner.conversation_id.to_string(),
            owner.character_id.to_string(),
            key,
            owner.persona_id.map(|id| id.to_string()),
            initial_hash.as_slice(),
            emotional.confidence,
            emotional.updated_at.get(),
            initial.updated_at.get(),
            now.get()
        ],
    )
    .map_err(failure)?;
    replace_vectors(tx, owner.conversation_id, emotional)?;
    replace_signals(
        tx,
        owner.conversation_id,
        emotional,
        &initial.active_signals,
    )?;
    get_in(tx, owner)?.ok_or_else(|| Error::Corrupt {
        reason: "the created companion state could not be read back".to_owned(),
    })
}

pub(crate) fn ensure_continuity_episode_in(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
    now: TimestampMillis,
) -> Result<(), Error> {
    let conversation_id = owner.conversation_id.to_string();
    let exists = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM companion_continuity_episodes WHERE conversation_id = ?1)",
            [&conversation_id],
            |row| row.get::<_, bool>(0),
        )
        .map_err(failure)?;
    if exists {
        return Ok(());
    }

    let key = persona_key(owner);
    let previous = tx
        .query_row(
            "SELECT conversation_id, episode_index
             FROM companion_continuity_episodes
             WHERE character_id = ?1 AND persona_key = ?2
               AND NOT EXISTS (SELECT 1 FROM companion_session_states session WHERE session.conversation_id = companion_continuity_episodes.conversation_id AND session.private_relationship = 1)
             ORDER BY started_at DESC, episode_index DESC
             LIMIT 1",
            params![owner.character_id.to_string(), key],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()
        .map_err(failure)?;
    let next_index: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(episode_index), 0) + 1 FROM companion_continuity_episodes
             WHERE character_id = ?1 AND persona_key = ?2",
            params![owner.character_id.to_string(), key],
            |row| row.get(0),
        )
        .map_err(failure)?;
    let (previous_conversation_id, episode_index) = match previous {
        Some((previous_conversation_id, _)) => {
            tx.execute(
                "UPDATE companion_continuity_episodes
                 SET ended_at = ?1, updated_at = max(updated_at, ?1)
                 WHERE conversation_id = ?2 AND ended_at IS NULL",
                params![now.get(), previous_conversation_id],
            )
            .map_err(failure)?;
            (Some(previous_conversation_id), next_index)
        }
        None => (None, next_index),
    };
    tx.execute(
        "INSERT INTO companion_continuity_episodes (
           conversation_id, character_id, persona_key, persona_id, episode_index,
           previous_conversation_id, started_at, ended_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?7)",
        params![
            conversation_id,
            owner.character_id.to_string(),
            key,
            owner.persona_id.map(|id| id.to_string()),
            episode_index,
            previous_conversation_id,
            now.get(),
        ],
    )
    .map_err(failure)?;
    Ok(())
}

/// Writes one imported continuity episode exactly as it was stored.
pub(crate) fn insert_continuity_episode_in(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
    episode: &lettuce_transfer::LegacyCompanionEpisodeRecord,
) -> Result<(), Error> {
    tx.execute(
        "INSERT INTO companion_continuity_episodes (
           conversation_id, character_id, persona_key, persona_id, episode_index,
           previous_conversation_id, started_at, ended_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            owner.conversation_id.to_string(),
            owner.character_id.to_string(),
            persona_key(owner),
            owner.persona_id.map(|id| id.to_string()),
            i64::from(episode.episode_index),
            episode.previous_conversation_id.map(|id| id.to_string()),
            episode.started_at.get(),
            episode.ended_at.map(TimestampMillis::get),
            episode.updated_at.get(),
        ],
    )
    .map_err(failure)?;
    Ok(())
}

pub(crate) fn replace_in(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
    replacement: &CompanionStateReplacement,
) -> Result<(Revision, Revision), Error> {
    validate_runtime_state(&replacement.state)?;
    let current = get_in(tx, owner)?.ok_or(Error::NotFound)?;
    if current.session_revision != replacement.expected_session_revision
        || current.relationship_revision != replacement.expected_relationship_revision
    {
        return Err(Error::Conflict);
    }
    let next_session = current.session_revision.next().map_err(corrupt)?;
    let next_relationship = current.relationship_revision.next().map_err(corrupt)?;
    let relationship = &replacement.state.relationship_state;
    let key = persona_key(owner);
    let private = uses_private_relationship(tx, owner.conversation_id)?;
    if !private && read_relationship(tx, owner)?.is_none() {
        tx.execute(
            "INSERT INTO companion_relationship_states (
               character_id, persona_key, persona_id, closeness, trust, affection, tension,
               stability, interaction_count, last_interaction_at, revision, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)",
            params![
                owner.character_id.to_string(),
                key,
                owner.persona_id.map(|id| id.to_string()),
                relationship.closeness,
                relationship.trust,
                relationship.affection,
                relationship.tension,
                relationship.stability,
                i64::from(relationship.interaction_count),
                relationship.last_interaction_at.get(),
                sql_revision(current.relationship_revision)?,
                replacement.applied_at.get()
            ],
        )
        .map_err(failure)?;
    }
    if private {
        let config =
            crate::catalog::character_adapter::load_character_details(tx, owner.character_id)
                .map_err(failure)?
                .ok_or(Error::NotFound)?
                .character
                .defaults
                .companion_soul
                .unwrap_or_default();
        let initial = lettuce_companions::initial_runtime_state(
            &config.soul.baseline_affect,
            &config.soul.regulation_style,
            &config.relationship_defaults,
        )
        .relationship_state;
        tx.execute(
            "INSERT OR IGNORE INTO companion_relationship_states (
               character_id, persona_key, persona_id, closeness, trust, affection, tension,
               stability, interaction_count, last_interaction_at, revision, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1, ?11, ?11)",
            params![
                owner.character_id.to_string(),
                key,
                owner.persona_id.map(|id| id.to_string()),
                initial.closeness,
                initial.trust,
                initial.affection,
                initial.tension,
                initial.stability,
                i64::from(initial.interaction_count),
                initial.last_interaction_at.get(),
                replacement.applied_at.get()
            ],
        )
        .map_err(failure)?;
    }
    tx.execute(
        "UPDATE companion_session_states SET persona_key = ?2, persona_id = ?3
         WHERE conversation_id = ?1 AND persona_key <> ?2",
        params![
            owner.conversation_id.to_string(),
            key,
            owner.persona_id.map(|id| id.to_string())
        ],
    )
    .map_err(failure)?;
    if private {
        tx.execute("INSERT OR IGNORE INTO companion_conversation_relationship_states (conversation_id, character_id, persona_key, persona_id, closeness, trust, affection, tension, stability, interaction_count, last_interaction_at, revision, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13)", params![owner.conversation_id.to_string(), owner.character_id.to_string(), key, owner.persona_id.map(|id| id.to_string()), relationship.closeness, relationship.trust, relationship.affection, relationship.tension, relationship.stability, i64::from(relationship.interaction_count), relationship.last_interaction_at.get(), sql_revision(current.relationship_revision)?, replacement.applied_at.get()]).map_err(failure)?;
    }
    let relationship_sql = if private {
        "UPDATE companion_conversation_relationship_states SET closeness = ?3, trust = ?4, affection = ?5, tension = ?6, stability = ?7, interaction_count = ?8, last_interaction_at = ?9, revision = ?10, updated_at = ?11 WHERE conversation_id = ?1 AND persona_key = ?2 AND revision = ?12"
    } else {
        "UPDATE companion_relationship_states SET closeness = ?3, trust = ?4, affection = ?5, tension = ?6, stability = ?7, interaction_count = ?8, last_interaction_at = ?9, revision = ?10, updated_at = ?11 WHERE character_id = ?1 AND persona_key = ?2 AND revision = ?12"
    };
    let relationship_updated = tx
        .execute(
            relationship_sql,
            params![
                if private {
                    owner.conversation_id.to_string()
                } else {
                    owner.character_id.to_string()
                },
                key,
                relationship.closeness,
                relationship.trust,
                relationship.affection,
                relationship.tension,
                relationship.stability,
                i64::from(relationship.interaction_count),
                relationship.last_interaction_at.get(),
                sql_revision(next_relationship)?,
                replacement.applied_at.get(),
                sql_revision(current.relationship_revision)?
            ],
        )
        .map_err(failure)?;
    let emotional = &replacement.state.emotional_state;
    let session_updated = tx
        .execute(
            "UPDATE companion_session_states SET confidence = ?2, emotional_updated_at = ?3,
               state_updated_at = ?4, revision = ?5, updated_at = ?6
             WHERE conversation_id = ?1 AND revision = ?7",
            params![
                owner.conversation_id.to_string(),
                emotional.confidence,
                emotional.updated_at.get(),
                replacement.state.updated_at.get(),
                sql_revision(next_session)?,
                replacement.applied_at.get(),
                sql_revision(current.session_revision)?
            ],
        )
        .map_err(failure)?;
    if relationship_updated != 1 || session_updated != 1 {
        return Err(Error::Conflict);
    }
    replace_vectors(tx, owner.conversation_id, emotional)?;
    replace_signals(
        tx,
        owner.conversation_id,
        emotional,
        &replacement.state.active_signals,
    )?;
    Ok((next_session, next_relationship))
}

/// Restores only the per-conversation session half of a companion state — the
/// emotion vectors, signals and session row — and leaves the shared relationship
/// row untouched. Used as the non-destructive fallback when a revert's pre-state
/// checkpoint is no longer the shared relationship's latest write (a second
/// conversation of the same character has advanced the shared row since this
/// turn): rolling the shared half back to the checkpoint would discard that
/// other conversation's progress. CAS covers only the session revision.
pub(crate) fn replace_session_only_in(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
    replacement: &CompanionStateReplacement,
) -> Result<Revision, Error> {
    validate_runtime_state(&replacement.state)?;
    let current = get_in(tx, owner)?.ok_or(Error::NotFound)?;
    if current.session_revision != replacement.expected_session_revision {
        return Err(Error::Conflict);
    }
    let next_session = current.session_revision.next().map_err(corrupt)?;
    let emotional = &replacement.state.emotional_state;
    let session_updated = tx
        .execute(
            "UPDATE companion_session_states SET confidence = ?2, emotional_updated_at = ?3,
               state_updated_at = ?4, revision = ?5, updated_at = ?6
             WHERE conversation_id = ?1 AND revision = ?7",
            params![
                owner.conversation_id.to_string(),
                emotional.confidence,
                emotional.updated_at.get(),
                replacement.state.updated_at.get(),
                sql_revision(next_session)?,
                replacement.applied_at.get(),
                sql_revision(current.session_revision)?
            ],
        )
        .map_err(failure)?;
    if session_updated != 1 {
        return Err(Error::Conflict);
    }
    replace_vectors(tx, owner.conversation_id, emotional)?;
    replace_signals(
        tx,
        owner.conversation_id,
        emotional,
        &replacement.state.active_signals,
    )?;
    Ok(next_session)
}

impl CompanionStateRepository for Database {
    fn create(
        &self,
        owner: CompanionStateOwner,
        initial: CompanionRuntimeState,
        now: TimestampMillis,
    ) -> Result<CompanionStateSnapshot, Error> {
        let mut connection = self.connection().map_err(failure)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failure)?;
        let snapshot = create_in(&tx, owner, &initial, now)?;
        ensure_continuity_episode_in(&tx, owner, now)?;
        tx.commit().map_err(failure)?;
        Ok(snapshot)
    }

    fn get(&self, owner: CompanionStateOwner) -> Result<Option<CompanionStateSnapshot>, Error> {
        let mut connection = self.connection().map_err(failure)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(failure)?;
        let state = get_in(&tx, owner)?;
        tx.commit().map_err(failure)?;
        Ok(state)
    }

    fn get_continuity_episode(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<CompanionContinuityEpisode>, Error> {
        let connection = self.connection().map_err(failure)?;
        let row = connection
            .query_row(
                "SELECT conversation_id, character_id, persona_id, episode_index,
                        previous_conversation_id, started_at, ended_at, updated_at
                 FROM companion_continuity_episodes WHERE conversation_id = ?1",
                [conversation_id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, Option<i64>>(6)?,
                        row.get::<_, i64>(7)?,
                    ))
                },
            )
            .optional()
            .map_err(failure)?;
        row.map(
            |(
                conversation_id,
                character_id,
                persona_id,
                episode_index,
                previous_conversation_id,
                started_at,
                ended_at,
                updated_at,
            )| {
                Ok(CompanionContinuityEpisode {
                    conversation_id: parse_companion_id(conversation_id)?,
                    character_id: parse_companion_id(character_id)?,
                    persona_id: persona_id.map(parse_companion_id).transpose()?,
                    episode_index: u32::try_from(episode_index).map_err(corrupt)?,
                    previous_conversation_id: previous_conversation_id
                        .map(parse_companion_id)
                        .transpose()?,
                    started_at: TimestampMillis::new(started_at),
                    ended_at: ended_at.map(TimestampMillis::new),
                    updated_at: TimestampMillis::new(updated_at),
                })
            },
        )
        .transpose()
    }

    fn replace(
        &self,
        owner: CompanionStateOwner,
        operation_id: OperationRecordId,
        replacement: CompanionStateReplacement,
    ) -> Result<CompanionStateApplyReceipt, Error> {
        validate_runtime_state(&replacement.state)?;
        let hash = replacement_hash(&replacement);
        let mut connection = self.connection().map_err(failure)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failure)?;
        if let Some((receipt, stored_hash)) = load_receipt(&tx, operation_id)? {
            if receipt.owner == owner
                && receipt.expected_session_revision == replacement.expected_session_revision
                && receipt.expected_relationship_revision
                    == replacement.expected_relationship_revision
                && receipt.applied_at == replacement.applied_at
                && stored_hash.as_slice() == hash
            {
                tx.commit().map_err(failure)?;
                return Ok(receipt);
            }
            return Err(Error::OperationMismatch);
        }
        let (next_session, next_relationship) = replace_in(&tx, owner, &replacement)?;
        let key = persona_key(owner);
        tx.execute(
            "INSERT INTO companion_state_apply_receipts (
               operation_id, conversation_id, character_id, persona_key,
               expected_session_revision, resulting_session_revision,
               expected_relationship_revision, resulting_relationship_revision,
               applied_at, change_hash
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                operation_id.to_string(),
                owner.conversation_id.to_string(),
                owner.character_id.to_string(),
                key,
                sql_revision(replacement.expected_session_revision)?,
                sql_revision(next_session)?,
                sql_revision(replacement.expected_relationship_revision)?,
                sql_revision(next_relationship)?,
                replacement.applied_at.get(),
                hash.as_slice()
            ],
        )
        .map_err(failure)?;
        let receipt = CompanionStateApplyReceipt {
            operation_id,
            owner,
            expected_session_revision: replacement.expected_session_revision,
            resulting_session_revision: next_session,
            expected_relationship_revision: replacement.expected_relationship_revision,
            resulting_relationship_revision: next_relationship,
            applied_at: replacement.applied_at,
        };
        tx.commit().map_err(failure)?;
        Ok(receipt)
    }
}

impl CompanionConversationCreator for Database {
    fn create_companion_conversation(
        &self,
        launch: PreparedCompanionLaunch,
        now: TimestampMillis,
    ) -> Result<lettuce_conversations::CreateConversationResult, CompanionLaunchRepositoryError>
    {
        let time_awareness = launch.time_awareness();
        let (conversation, owner, initial) = launch.into_parts();
        let memory = crate::conversation::conversation_creator::MemoryBinding::CompanionPool(
            owner.character_id,
        );
        crate::conversation::conversation_creator::create_with_hook(
            self,
            conversation,
            now,
            memory,
            |tx, _| {
                create_in(tx, owner, &initial, now).map_err(conversation_state_error)?;
                ensure_continuity_episode_in(tx, owner, now).map_err(conversation_state_error)?;
                crate::catalog::character_adapter::ensure_companion_soul_in(
                    tx,
                    owner.character_id,
                    now,
                )
                .map_err(|error| {
                    lettuce_conversations::ConversationRepositoryError::Storage {
                        reason: error.to_string(),
                    }
                })?;
                if !crate::catalog::character_adapter::companion_soul_shared_in(
                    tx,
                    owner.character_id,
                )
                .map_err(|error| {
                    lettuce_conversations::ConversationRepositoryError::Storage {
                        reason: error.to_string(),
                    }
                })? {
                    crate::companion::soul_adapter::seed_conversation_soul_in(
                        tx,
                        owner.character_id,
                        owner.conversation_id,
                        now,
                    )
                    .map_err(|error| {
                        lettuce_conversations::ConversationRepositoryError::Storage {
                            reason: format!("{error:?}"),
                        }
                    })?;
                }
                if time_awareness {
                    let settings = lettuce_conversations::CurrentConversationSettingsPatch {
                        companion_clock: lettuce_conversations::PatchValue::Set(
                            lettuce_conversations::ConversationClockSettings {
                                time_awareness_enabled: true,
                                ..Default::default()
                            },
                        ),
                        ..Default::default()
                    }
                    .apply(None, None)
                    .map_err(lettuce_conversations::ConversationRepositoryError::Invalid)?;
                    crate::conversation::conversation_mutations::write_settings(
                        tx,
                        owner.conversation_id,
                        &settings,
                        true,
                        now,
                    )?;
                }
                Ok(())
            },
        )
        .map_err(CompanionLaunchRepositoryError::Conversation)
    }
}

impl CompanionConversationSender for Database {
    fn begin_companion_send(
        &self,
        prepared: PreparedCompanionSend,
        now: TimestampMillis,
    ) -> Result<lettuce_conversations::SendConversationResult, CompanionSendRepositoryError> {
        let (command, owner, replacement, effect_seed) = prepared.into_parts();
        crate::conversation::conversation_mutations::begin_send_with_hook(
            self,
            &command,
            now,
            |tx, turn_id, user_message_id| {
                let (_, next_relationship) =
                    replace_in(tx, owner, &replacement).map_err(conversation_state_error)?;
                if let Some(effect_seed) = &effect_seed {
                    insert_effect_draft_in(
                        tx,
                        owner.conversation_id,
                        turn_id,
                        Some(user_message_id),
                        effect_seed,
                        Some(next_relationship),
                        now,
                    )
                    .map_err(effect_conversation_error)?;
                }
                Ok(())
            },
        )
        .map_err(CompanionSendRepositoryError::Conversation)
    }
}

impl CompanionConversationFinalizer for Database {
    fn finalize_companion_generation(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        expected_conversation_revision: Revision,
        expected_turn_revision: Revision,
        operation: &lettuce_conversations::OperationToken,
        draft: lettuce_conversations::FinalizationDraft,
        usage_event_id: UsageEventId,
        prepared: PreparedCompanionReply,
        now: TimestampMillis,
    ) -> Result<lettuce_conversations::GenerationFinalizationResult, CompanionFinalizeRepositoryError>
    {
        let (owner, replacement, effect_seed) = prepared.into_parts();
        self.finalize_generation_with_hook(
            turn_id,
            attempt_id,
            expected_conversation_revision,
            expected_turn_revision,
            operation,
            draft,
            usage_event_id,
            now,
            |tx, turn_id, assistant_message_id| {
                let (_, next_relationship) =
                    replace_in(tx, owner, &replacement).map_err(conversation_state_error)?;
                insert_effect_draft_in(
                    tx,
                    owner.conversation_id,
                    turn_id,
                    Some(assistant_message_id),
                    &effect_seed,
                    Some(next_relationship),
                    now,
                )
                .map_err(effect_conversation_error)
            },
        )
        .map_err(CompanionFinalizeRepositoryError::Conversation)
    }
}

impl CompanionConversationEditor for Database {
    fn edit_message_with_companion(
        &self,
        command: &lettuce_conversations::EditMessage,
        prepared: PreparedCompanionEdit,
        now: TimestampMillis,
    ) -> Result<lettuce_conversations::EditMessageResult, CompanionEditRepositoryError> {
        let (owner, replacement, effect_seed, turn_id) = prepared.into_parts();
        crate::conversation::conversation_mutations::edit_message_with_hook(
            self,
            command,
            now,
            |tx, message_id| {
                let (_, next_relationship) =
                    replace_in(tx, owner, &replacement).map_err(conversation_state_error)?;
                rewrite_companion_effect_draft_in(
                    tx,
                    owner.conversation_id,
                    turn_id,
                    Some(message_id),
                    &effect_seed,
                    Some(next_relationship),
                    now,
                )
                .map_err(effect_conversation_error)
            },
        )
        .map_err(CompanionEditRepositoryError::Conversation)
    }

    fn choose_candidate_with_companion(
        &self,
        command: &lettuce_conversations::ChooseCandidate,
        prepared: PreparedCompanionEdit,
        now: TimestampMillis,
    ) -> Result<lettuce_conversations::ChooseCandidateResult, CompanionEditRepositoryError> {
        let (owner, replacement, effect_seed, turn_id) = prepared.into_parts();
        crate::conversation::conversation_mutations::choose_candidate_with_hook(
            self,
            command,
            now,
            |tx, message_id| {
                let (_, next_relationship) =
                    replace_in(tx, owner, &replacement).map_err(conversation_state_error)?;
                rewrite_companion_effect_draft_in(
                    tx,
                    owner.conversation_id,
                    turn_id,
                    Some(message_id),
                    &effect_seed,
                    Some(next_relationship),
                    now,
                )
                .map_err(effect_conversation_error)
            },
        )
        .map_err(CompanionEditRepositoryError::Conversation)
    }
}

impl CompanionConversationContinuer for Database {
    fn begin_companion_continue(
        &self,
        prepared: PreparedCompanionContinue,
        now: TimestampMillis,
    ) -> Result<lettuce_conversations::ContinueConversationResult, CompanionContinueRepositoryError>
    {
        let command = prepared.into_command();
        crate::conversation::conversation_mutations::begin_continue_with_hook(
            self,
            &command,
            now,
            |tx, turn_id| {
                insert_effect_draft_in(
                    tx,
                    command.conversation_id,
                    turn_id,
                    None,
                    &CompanionTurnEffectSeed::default(),
                    None,
                    now,
                )
                .map_err(effect_conversation_error)
            },
        )
        .map_err(CompanionContinueRepositoryError::Conversation)
    }
}

fn effect_failure(error: impl std::fmt::Debug) -> CompanionTurnEffectRepositoryError {
    CompanionTurnEffectRepositoryError::Failure {
        reason: format!("{error:?}"),
    }
}

fn effect_corrupt(error: impl std::fmt::Debug) -> CompanionTurnEffectRepositoryError {
    CompanionTurnEffectRepositoryError::Corrupt {
        reason: format!("{error:?}"),
    }
}

fn effect_conversation_error(
    error: CompanionTurnEffectRepositoryError,
) -> lettuce_conversations::ConversationRepositoryError {
    match error {
        CompanionTurnEffectRepositoryError::Conflict => {
            lettuce_conversations::ConversationRepositoryError::Conflict
        }
        _ => lettuce_conversations::ConversationRepositoryError::Storage {
            reason: "effect conversation error: a stored value is not recognised".to_owned(),
        },
    }
}

fn insert_effect_vector(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    actor: &str,
    kind: &str,
    vector: &EmotionVector,
) -> Result<(), CompanionTurnEffectRepositoryError> {
    let values = vector_values(vector);
    tx.execute(
        "INSERT INTO companion_turn_effect_emotion_deltas (
           conversation_id, turn_id, actor, kind, warmth, trust, calm, vulnerability, longing,
           hurt, tension, irritation, affection_intensity, reassurance_need
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            conversation_id.to_string(),
            turn_id.to_string(),
            actor,
            kind,
            values[0],
            values[1],
            values[2],
            values[3],
            values[4],
            values[5],
            values[6],
            values[7],
            values[8],
            values[9]
        ],
    )
    .map_err(effect_failure)?;
    Ok(())
}

/// Serialises the seed's pre-turn checkpoint for `pre_state_json`.
fn encode_pre_state(
    seed: &CompanionTurnEffectSeed,
) -> Result<Option<String>, CompanionTurnEffectRepositoryError> {
    seed.pre_state
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(effect_failure)
}

/// Parses a stored `pre_state_json` checkpoint back into a runtime state.
fn decode_pre_state(
    json: Option<String>,
) -> Result<Option<CompanionRuntimeState>, CompanionTurnEffectRepositoryError> {
    json.map(|value| serde_json::from_str(&value))
        .transpose()
        .map_err(effect_corrupt)
}

/// Serialises the seed's post-turn checkpoint for `post_state_json`.
fn encode_post_state(
    seed: &CompanionTurnEffectSeed,
) -> Result<Option<String>, CompanionTurnEffectRepositoryError> {
    seed.post_state
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(effect_failure)
}

/// The shared relationship revision a turn's own write produced, for storage.
fn encode_applied_relationship_revision(
    revision: Option<Revision>,
) -> Result<Option<i64>, CompanionTurnEffectRepositoryError> {
    revision
        .map(|revision| i64::try_from(revision.get()).map_err(effect_corrupt))
        .transpose()
}

/// Parses a stored `applied_relationship_revision` back into a revision.
fn decode_applied_relationship_revision(
    value: Option<i64>,
) -> Result<Option<Revision>, CompanionTurnEffectRepositoryError> {
    value
        .map(|value| {
            u64::try_from(value)
                .ok()
                .filter(|value| *value > 0)
                .map(Revision::new)
                .ok_or_else(|| {
                    effect_corrupt("a stored companion relationship revision is not positive")
                })
        })
        .transpose()
}

pub(crate) fn insert_effect_draft_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    message_id: Option<MessageId>,
    seed: &CompanionTurnEffectSeed,
    applied_relationship_revision: Option<Revision>,
    now: TimestampMillis,
) -> Result<(), CompanionTurnEffectRepositoryError> {
    seed.validate()?;
    let effect_id = CompanionEffectId::new();
    let delta = &seed.relationship_delta;
    let pre_state_json = encode_pre_state(seed)?;
    let post_state_json = encode_post_state(seed)?;
    let applied_relationship_revision = encode_applied_relationship_revision(applied_relationship_revision)?;
    tx.execute(
        "INSERT INTO companion_turn_effect_drafts (
           conversation_id, turn_id, effect_id, message_id, actor, pre_state_json, closeness_delta,
           trust_delta, affection_delta, tension_delta, stability_delta, created_at,
           applied_relationship_revision, post_state_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            conversation_id.to_string(),
            turn_id.to_string(),
            effect_id.to_string(),
            message_id.map(|value| value.to_string()),
            seed.actor.as_db_str(),
            pre_state_json,
            delta.closeness,
            delta.trust,
            delta.affection,
            delta.tension,
            delta.stability,
            now.get(),
            applied_relationship_revision,
            post_state_json
        ],
    )
    .map_err(effect_failure)?;
    let actor = seed.actor.as_db_str();
    for (kind, vector) in [
        ("felt", &seed.emotion_delta.felt),
        ("expressed", &seed.emotion_delta.expressed),
        ("blocked", &seed.emotion_delta.blocked),
    ] {
        insert_effect_vector(tx, conversation_id, turn_id, actor, kind, vector)?;
    }
    for (change_kind, values) in [
        ("added", &seed.signal_changes.added),
        ("removed", &seed.signal_changes.removed),
    ] {
        for (ordinal, value) in values.iter().enumerate() {
            tx.execute(
                "INSERT INTO companion_turn_effect_signal_changes
                   (conversation_id, turn_id, actor, change_kind, ordinal, value)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    conversation_id.to_string(),
                    turn_id.to_string(),
                    actor,
                    change_kind,
                    i64::try_from(ordinal).map_err(effect_corrupt)?,
                    value
                ],
            )
            .map_err(effect_failure)?;
        }
    }
    Ok(())
}

/// Replaces a turn's companion draft with a freshly computed one (its delta
/// child rows cascade away on delete), used when the companion reply changes and
/// its effect is recomputed from the fixed pre-state. The user draft and any head
/// are untouched (the companion draft is never promoted, so no RESTRICT applies).
pub(crate) fn rewrite_companion_effect_draft_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    message_id: Option<MessageId>,
    seed: &CompanionTurnEffectSeed,
    applied_relationship_revision: Option<Revision>,
    now: TimestampMillis,
) -> Result<(), CompanionTurnEffectRepositoryError> {
    tx.execute(
        "DELETE FROM companion_turn_effect_drafts
         WHERE conversation_id = ?1 AND turn_id = ?2 AND actor = 'companion'",
        params![conversation_id.to_string(), turn_id.to_string()],
    )
    .map_err(effect_failure)?;
    insert_effect_draft_in(
        tx,
        conversation_id,
        turn_id,
        message_id,
        seed,
        applied_relationship_revision,
        now,
    )
}

/// Writes a backed-up companion turn effect: its draft, the effect while
/// processing with its memory changes and source window, then its settled
/// status. An effect still processing at backup time stays processing; an
/// invalidated effect keeps the settled status its source window implies.
pub(crate) fn insert_restored_effect_in(
    tx: &Transaction<'_>,
    effect: &CompanionTurnEffect,
) -> Result<(), CompanionTurnEffectRepositoryError> {
    let seed = &effect.seed;
    let delta = &seed.relationship_delta;
    let pre_state_json = encode_pre_state(seed)?;
    tx.execute(
        "INSERT INTO companion_turn_effect_drafts (
           conversation_id, turn_id, effect_id, message_id, actor, pre_state_json, closeness_delta,
           trust_delta, affection_delta, tension_delta, stability_delta, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            effect.conversation_id.to_string(),
            effect.turn_id.to_string(),
            effect.id.to_string(),
            effect.user_message_id.map(|value| value.to_string()),
            seed.actor.as_db_str(),
            pre_state_json,
            delta.closeness,
            delta.trust,
            delta.affection,
            delta.tension,
            delta.stability,
            effect.created_at.get()
        ],
    )
    .map_err(effect_failure)?;
    let actor = seed.actor.as_db_str();
    for (kind, vector) in [
        ("felt", &seed.emotion_delta.felt),
        ("expressed", &seed.emotion_delta.expressed),
        ("blocked", &seed.emotion_delta.blocked),
    ] {
        insert_effect_vector(tx, effect.conversation_id, effect.turn_id, actor, kind, vector)?;
    }
    for (change_kind, values) in [
        ("added", &seed.signal_changes.added),
        ("removed", &seed.signal_changes.removed),
    ] {
        for (ordinal, value) in values.iter().enumerate() {
            tx.execute(
                "INSERT INTO companion_turn_effect_signal_changes
                   (conversation_id, turn_id, actor, change_kind, ordinal, value)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    effect.conversation_id.to_string(),
                    effect.turn_id.to_string(),
                    actor,
                    change_kind,
                    i64::try_from(ordinal).map_err(effect_corrupt)?,
                    value
                ],
            )
            .map_err(effect_failure)?;
        }
    }
    tx.execute(
        "INSERT INTO companion_turn_effects (
           id, conversation_id, turn_id, user_message_id, assistant_message_id,
           status, summary, enqueued_at, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, 'processing', NULL, NULL, ?6, ?7)",
        params![
            effect.id.to_string(),
            effect.conversation_id.to_string(),
            effect.turn_id.to_string(),
            effect.user_message_id.map(|value| value.to_string()),
            effect.assistant_message_id.to_string(),
            effect.created_at.get(),
            effect.updated_at.get()
        ],
    )
    .map_err(effect_failure)?;
    for (kind, values) in [
        ("added", &effect.memory_changes.added),
        ("updated", &effect.memory_changes.updated),
        ("superseded", &effect.memory_changes.superseded),
    ] {
        for (ordinal, memory_id) in values.iter().enumerate() {
            tx.execute(
                "INSERT INTO companion_turn_effect_memory_changes
                   (effect_id, change_kind, ordinal, memory_id) VALUES (?1, ?2, ?3, ?4)",
                params![
                    effect.id.to_string(),
                    kind,
                    i64::try_from(ordinal).map_err(effect_corrupt)?,
                    memory_id.to_string()
                ],
            )
            .map_err(effect_failure)?;
        }
    }
    if let Some(window) = &effect.source_window {
        for (ordinal, message_id) in window.message_ids.iter().enumerate() {
            tx.execute(
                "INSERT INTO companion_turn_effect_source_messages
                   (effect_id, ordinal, message_id) VALUES (?1, ?2, ?3)",
                params![
                    effect.id.to_string(),
                    i64::try_from(ordinal).map_err(effect_corrupt)?,
                    message_id.to_string()
                ],
            )
            .map_err(effect_failure)?;
        }
    }
    let enqueued_at = effect
        .source_window
        .as_ref()
        .map(|window| window.enqueued_at.get());
    let status = match (effect.status, enqueued_at, effect.summary.is_some()) {
        (CompanionTurnEffectStatus::Processing, _, _)
        | (CompanionTurnEffectStatus::Invalidated, None, false) => return Ok(()),
        (CompanionTurnEffectStatus::Ready | CompanionTurnEffectStatus::Invalidated, Some(_), _) => {
            "ready"
        }
        _ => "failed",
    };
    tx.execute(
        "UPDATE companion_turn_effects
         SET status = ?2, summary = ?3, enqueued_at = ?4, updated_at = ?5
         WHERE id = ?1 AND status = 'processing'",
        params![
            effect.id.to_string(),
            status,
            effect.summary,
            enqueued_at,
            effect.updated_at.get()
        ],
    )
    .map_err(effect_failure)?;
    Ok(())
}

pub(crate) fn finalize_turn_effect_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    assistant_message_id: MessageId,
    now: TimestampMillis,
) -> Result<(), lettuce_conversations::ConversationRepositoryError> {
    let draft = tx
        .query_row(
            "SELECT effect_id, message_id FROM companion_turn_effect_drafts
             WHERE conversation_id = ?1 AND turn_id = ?2 AND actor = 'user'",
            params![conversation_id.to_string(), turn_id.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .optional()
        .map_err(
            |error| lettuce_conversations::ConversationRepositoryError::Storage {
                reason: error.to_string(),
            },
        )?;
    let Some((effect_id, user_message_id)) = draft else {
        return Ok(());
    };
    tx.execute(
        "INSERT INTO companion_turn_effects (
           id, conversation_id, turn_id, user_message_id, assistant_message_id,
           status, summary, enqueued_at, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, 'processing', NULL, NULL, ?6, ?6)",
        params![
            effect_id,
            conversation_id.to_string(),
            turn_id.to_string(),
            user_message_id,
            assistant_message_id.to_string(),
            now.get()
        ],
    )
    .map_err(
        |error| lettuce_conversations::ConversationRepositoryError::Storage {
            reason: format!("{error:?}"),
        },
    )?;
    Ok(())
}

pub(crate) fn retry_turn_effect_draft_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    source_turn_id: GenerationTurnId,
    retry_turn_id: GenerationTurnId,
    now: TimestampMillis,
) -> Result<(), lettuce_conversations::ConversationRepositoryError> {
    let storage =
        |error: rusqlite::Error| lettuce_conversations::ConversationRepositoryError::Storage {
            reason: error.to_string(),
        };
    tx.execute("INSERT INTO companion_turn_effect_drafts (conversation_id, turn_id, effect_id, message_id, actor, pre_state_json, closeness_delta, trust_delta, affection_delta, tension_delta, stability_delta, created_at, applied_relationship_revision, post_state_json) SELECT conversation_id, ?3, ?4, message_id, actor, pre_state_json, closeness_delta, trust_delta, affection_delta, tension_delta, stability_delta, ?5, applied_relationship_revision, post_state_json FROM companion_turn_effect_drafts WHERE conversation_id = ?1 AND turn_id = ?2", params![conversation_id.to_string(), source_turn_id.to_string(), retry_turn_id.to_string(), CompanionEffectId::new().to_string(), now.get()]).map_err(storage)?;
    tx.execute("INSERT INTO companion_turn_effect_emotion_deltas (conversation_id, turn_id, actor, kind, warmth, trust, calm, vulnerability, longing, hurt, tension, irritation, affection_intensity, reassurance_need) SELECT conversation_id, ?3, actor, kind, warmth, trust, calm, vulnerability, longing, hurt, tension, irritation, affection_intensity, reassurance_need FROM companion_turn_effect_emotion_deltas WHERE conversation_id = ?1 AND turn_id = ?2", params![conversation_id.to_string(), source_turn_id.to_string(), retry_turn_id.to_string()]).map_err(storage)?;
    tx.execute("INSERT INTO companion_turn_effect_signal_changes (conversation_id, turn_id, actor, change_kind, ordinal, value) SELECT conversation_id, ?3, actor, change_kind, ordinal, value FROM companion_turn_effect_signal_changes WHERE conversation_id = ?1 AND turn_id = ?2", params![conversation_id.to_string(), source_turn_id.to_string(), retry_turn_id.to_string()]).map_err(storage)?;
    Ok(())
}

fn cancel_storage(error: impl std::fmt::Debug) -> lettuce_conversations::ConversationRepositoryError {
    lettuce_conversations::ConversationRepositoryError::Storage {
        reason: format!("{error:?}"),
    }
}

/// Reverts the conversation's companion state to the aborted turn's pre-turn
/// checkpoint, so a fully cancelled turn leaves no emotional trace. A no-op when
/// there is no checkpoint (non-dynamic chat) or no companion state.
///
/// KNOWN LIMITATION (shared relationship): this restores the whole snapshot,
/// including the relationship half, which lives in `companion_relationship_states`
/// keyed by character+persona and is **shared across every conversation** of that
/// character. With one active chat at a time this is exact — the send moved the
/// shared row, the cancel restores it. But if a *second* conversation with the
/// same character writes the shared relationship between this turn's send and its
/// cancel, the restore overwrites that concurrent progress, because the revision
/// CAS is taken within this transaction and always matches. That window needs two
/// parallel chats of one character, so it does not occur in the single-active-chat
/// UX. The proper fix (CAS against the send-time relationship revision, falling
/// back instead of clobbering) belongs to the relationship recompute step; see the
/// "Known limitation" note in `lettuce-companions`' README.
/// Whether the owner's conversation is the sole user of its character's shared
/// relationship — a private relationship (its own per-conversation row) or the
/// only non-private conversation of this character. When true, a revert can
/// restore the whole checkpoint freely: no other conversation has ever written
/// any shared relationship row of this character, so a rollback cannot clobber
/// another conversation's progress. The count is keyed by character alone, not
/// character+persona, on purpose: a conversation that advanced a shared row under
/// one persona and then switched personas keeps its session row (under the new
/// persona) and its old shared row's values, so counting only the current persona
/// could miss it and clobber. Keying by character over-counts (it also sees
/// different-persona and archived-but-not-purged conversations of the character,
/// which then fall to the conservative revision guard), but it never clobbers.
fn shared_relationship_sole_owner_in(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
) -> Result<bool, lettuce_conversations::ConversationRepositoryError> {
    if uses_private_relationship(tx, owner.conversation_id).map_err(cancel_storage)? {
        return Ok(true);
    }
    let sharers: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM companion_session_states
             WHERE character_id = ?1 AND private_relationship = 0",
            params![owner.character_id.to_string()],
            |row| row.get(0),
        )
        .map_err(cancel_storage)?;
    Ok(sharers <= 1)
}

/// Restores a companion state to a pre-turn checkpoint, guarding the shared
/// relationship half. A full restore happens when the rollback cannot clobber
/// another conversation — either this conversation is the sole user of the
/// shared relationship (`shared_relationship_sole_owner_in`, the common
/// single-chat case, which lets even a multi-turn rewind roll the relationship
/// back), or the shared row is still exactly where this turn's own write left it
/// (`applied_relationship_revision` equals the current shared revision, or is
/// absent for a legacy draft). Otherwise the relationship is genuinely shared and
/// has moved since this turn, so the restore is session-only: the per-conversation
/// emotion is rolled back and the shared relationship (with the other
/// conversation's progress) is left intact.
fn revert_companion_state_to_checkpoint_in(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
    pre_state: CompanionRuntimeState,
    applied_relationship_revision: Option<Revision>,
    now: TimestampMillis,
) -> Result<(), lettuce_conversations::ConversationRepositoryError> {
    // No companion state (reset/deleted since send) → nothing to revert.
    let Some(current) = get_in(tx, owner).map_err(cancel_storage)? else {
        return Ok(());
    };
    // When this conversation is the only user of the shared relationship row,
    // there is no other conversation's progress a rollback could clobber, so the
    // whole checkpoint restores freely — this covers multi-turn rewinds in the
    // common single-chat case, which no per-turn revision could. The revision
    // guard only matters when the relationship is genuinely shared by two or more
    // conversations: then roll the shared half back only if it is still exactly
    // where this turn's write left it, otherwise leave it (session-only).
    let shared_untouched = shared_relationship_sole_owner_in(tx, owner)?
        || applied_relationship_revision
            .map_or(true, |revision| revision == current.relationship_revision);
    let replacement = CompanionStateReplacement {
        expected_session_revision: current.session_revision,
        expected_relationship_revision: current.relationship_revision,
        state: pre_state,
        applied_at: now,
    };
    if shared_untouched {
        replace_in(tx, owner, &replacement).map_err(cancel_storage)?;
    } else {
        replace_session_only_in(tx, owner, &replacement).map_err(cancel_storage)?;
    }
    Ok(())
}

/// Reads the owning character and persona of a conversation's companion state.
fn companion_state_owner_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<Option<CompanionStateOwner>, lettuce_conversations::ConversationRepositoryError> {
    let owner: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT character_id, persona_id FROM companion_session_states
             WHERE conversation_id = ?1",
            params![conversation_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(cancel_storage)?;
    let Some((character_id, persona_id)) = owner else {
        return Ok(None);
    };
    Ok(Some(CompanionStateOwner {
        conversation_id,
        character_id: CharacterId::from_str(&character_id).map_err(cancel_storage)?,
        persona_id: persona_id
            .map(|id| PersonaId::from_str(&id))
            .transpose()
            .map_err(cancel_storage)?,
    }))
}

pub(crate) fn revert_companion_state_to_pre_turn_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    now: TimestampMillis,
) -> Result<(), lettuce_conversations::ConversationRepositoryError> {
    let draft: Option<(Option<String>, Option<i64>)> = tx
        .query_row(
            "SELECT pre_state_json, applied_relationship_revision
             FROM companion_turn_effect_drafts
             WHERE conversation_id = ?1 AND turn_id = ?2 AND actor = 'user'",
            params![conversation_id.to_string(), turn_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(cancel_storage)?;
    let Some((Some(json), applied)) = draft else {
        return Ok(());
    };
    let pre_state: CompanionRuntimeState = serde_json::from_str(&json).map_err(cancel_storage)?;
    let applied = decode_applied_relationship_revision(applied).map_err(cancel_storage)?;
    let Some(owner) = companion_state_owner_in(tx, conversation_id)? else {
        return Ok(());
    };
    revert_companion_state_to_checkpoint_in(tx, owner, pre_state, applied, now)
}

/// Reverts the conversation's companion state to the checkpoint stored with a
/// message's effect draft — the state as it stood before that message's turn.
/// Used when the message is deleted as the branch tail: the companion effect of
/// the removed reply (or user turn) is undone by restoring its pre-state. A
/// no-op when the message has no draft/checkpoint (older or non-companion chats)
/// or the companion state is gone — then the current state simply stays. Shares
/// the known shared-relationship limitation of `revert_companion_state_to_pre_turn_in`.
pub(crate) fn revert_companion_state_to_message_pre_state_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
    now: TimestampMillis,
) -> Result<(), lettuce_conversations::ConversationRepositoryError> {
    let draft: Option<(String, Option<i64>)> = tx
        .query_row(
            "SELECT pre_state_json, applied_relationship_revision
             FROM companion_turn_effect_drafts
             WHERE conversation_id = ?1 AND message_id = ?2 AND pre_state_json IS NOT NULL
             ORDER BY created_at LIMIT 1",
            params![conversation_id.to_string(), message_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(cancel_storage)?;
    let Some((json, applied)) = draft else {
        return Ok(());
    };
    let pre_state: CompanionRuntimeState = serde_json::from_str(&json).map_err(cancel_storage)?;
    let applied = decode_applied_relationship_revision(applied).map_err(cancel_storage)?;
    let Some(owner) = companion_state_owner_in(tx, conversation_id)? else {
        return Ok(());
    };
    revert_companion_state_to_checkpoint_in(tx, owner, pre_state, applied, now)
}

/// Restores the conversation's companion state to the post-turn state recorded
/// with a message's effect draft — the state as it stood right after that
/// message's turn. Used when a branch is selected or forked: the single
/// per-conversation session state does not follow the newly active branch on its
/// own, so it is pointed at that branch tail's post-state here. A no-op when the
/// message has no post-state checkpoint (older/non-companion chats or a copied
/// branch), when the companion state is gone, or when the state already matches
/// (plain navigation back onto the current tail, which also avoids churning the
/// shared relationship revision). Shares the shared-relationship guard of
/// `revert_companion_state_to_checkpoint_in`.
pub(crate) fn restore_companion_state_to_message_post_state_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
    now: TimestampMillis,
) -> Result<(), lettuce_conversations::ConversationRepositoryError> {
    // A tombstoned tail is a deleted turn whose effect was already reverted;
    // never resurrect its post-state (guards an orphaned child branch whose fork
    // message was deleted but whose draft row survives the soft delete).
    let draft: Option<(String, Option<i64>)> = tx
        .query_row(
            "SELECT d.post_state_json, d.applied_relationship_revision
             FROM companion_turn_effect_drafts d
             WHERE d.conversation_id = ?1 AND d.message_id = ?2 AND d.post_state_json IS NOT NULL
               AND EXISTS (
                 SELECT 1 FROM conversation_messages m
                 WHERE m.conversation_id = ?1 AND m.id = ?2 AND m.visibility <> 'tombstoned'
               )
             ORDER BY d.created_at LIMIT 1",
            params![conversation_id.to_string(), message_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(cancel_storage)?;
    let Some((json, applied)) = draft else {
        return Ok(());
    };
    let post_state: CompanionRuntimeState = serde_json::from_str(&json).map_err(cancel_storage)?;
    let applied = decode_applied_relationship_revision(applied).map_err(cancel_storage)?;
    let Some(owner) = companion_state_owner_in(tx, conversation_id)? else {
        return Ok(());
    };
    if get_in(tx, owner)
        .map_err(cancel_storage)?
        .is_some_and(|current| current.state == post_state)
    {
        return Ok(());
    }
    revert_companion_state_to_checkpoint_in(tx, owner, post_state, applied, now)
}

pub(crate) fn discard_turn_effect_draft_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
) -> Result<(), lettuce_conversations::ConversationRepositoryError> {
    tx.execute(
        "DELETE FROM companion_turn_effect_drafts
         WHERE conversation_id = ?1 AND turn_id = ?2
           AND NOT EXISTS (
             SELECT 1 FROM companion_turn_effects
             WHERE conversation_id = ?1 AND turn_id = ?2
           )",
        params![conversation_id.to_string(), turn_id.to_string()],
    )
    .map_err(
        |error| lettuce_conversations::ConversationRepositoryError::Storage {
            reason: error.to_string(),
        },
    )?;
    Ok(())
}

/// Invalidates every still-processing companion turn effect whose user or
/// assistant source message is among `message_ids`. A plain message delete
/// tombstones a message off the branch without a memory rewind, so without this
/// a post-turn memory batch stays wedged forever on a source it can never
/// resolve. Already-invalidated effects are left untouched.
pub(crate) fn invalidate_processing_effects_for_messages_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    message_ids: &[MessageId],
) -> Result<(), lettuce_conversations::ConversationRepositoryError> {
    let storage =
        |error: rusqlite::Error| lettuce_conversations::ConversationRepositoryError::Storage {
            reason: error.to_string(),
        };
    if message_ids.is_empty() {
        return Ok(());
    }
    let ids_json = serde_json::to_string(
        &message_ids.iter().map(ToString::to_string).collect::<Vec<_>>(),
    )
    .map_err(
        |error| lettuce_conversations::ConversationRepositoryError::Storage {
            reason: error.to_string(),
        },
    )?;
    let effect_ids = {
        let mut statement = tx
            .prepare(
                "SELECT id FROM companion_turn_effects
                 WHERE conversation_id = ?1 AND status = 'processing'
                   AND (assistant_message_id IN (SELECT value FROM json_each(?2))
                        OR user_message_id IN (SELECT value FROM json_each(?2)))
                   AND NOT EXISTS (
                       SELECT 1 FROM companion_turn_effect_invalidations invalidation
                       WHERE invalidation.effect_id = companion_turn_effects.id
                   )
                 ORDER BY created_at, id",
            )
            .map_err(storage)?;
        statement
            .query_map(params![conversation_id.to_string(), ids_json], |row| {
                row.get::<_, String>(0)
            })
            .map_err(storage)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(storage)?
    };
    for effect_id in &effect_ids {
        let operation_id = OperationRecordId::new();
        tx.execute(
            "INSERT INTO companion_turn_effect_invalidations
               (operation_id, conversation_id, effect_id, ordinal) VALUES (?1, ?2, ?3, 0)",
            params![
                operation_id.to_string(),
                conversation_id.to_string(),
                effect_id
            ],
        )
        .map_err(storage)?;
    }
    Ok(())
}

impl Database {
    /// Invalidates processing companion turn effects whose user or assistant
    /// source message is tombstoned, i.e. a plain message delete orphaned them
    /// off the branch and left a post-turn memory batch wedged forever. Returns
    /// the conversations it touched so their stuck memory jobs can be cancelled
    /// and rebuilt. Idempotent: effects that already carry an invalidation are
    /// skipped.
    pub fn backfill_orphaned_effect_invalidations(
        &self,
    ) -> Result<Vec<ConversationId>, CompanionTurnEffectRepositoryError> {
        let mut connection = self.connection().map_err(effect_failure)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(effect_failure)?;
        let rows: Vec<(String, String)> = {
            let mut statement = tx
                .prepare(
                    "SELECT e.conversation_id, e.id
                     FROM companion_turn_effects e
                     JOIN conversation_messages m
                       ON m.conversation_id = e.conversation_id
                      AND m.id IN (e.assistant_message_id, e.user_message_id)
                     WHERE e.status = 'processing'
                       AND m.visibility = 'tombstoned'
                       AND NOT EXISTS (
                           SELECT 1 FROM companion_turn_effect_invalidations invalidation
                           WHERE invalidation.effect_id = e.id
                       )
                     GROUP BY e.id
                     ORDER BY e.conversation_id, e.created_at, e.id",
                )
                .map_err(effect_failure)?;
            statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(effect_failure)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(effect_failure)?
        };
        for (conversation_id, effect_id) in &rows {
            let operation_id = OperationRecordId::new();
            tx.execute(
                "INSERT INTO companion_turn_effect_invalidations
                   (operation_id, conversation_id, effect_id, ordinal) VALUES (?1, ?2, ?3, 0)",
                params![operation_id.to_string(), conversation_id, effect_id],
            )
            .map_err(effect_failure)?;
        }
        tx.commit().map_err(effect_failure)?;
        let mut conversations = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for (conversation_id, _) in rows {
            let id = ConversationId::from_str(&conversation_id).map_err(effect_corrupt)?;
            if seen.insert(id) {
                conversations.push(id);
            }
        }
        Ok(conversations)
    }
}

fn load_effect_vector(
    connection: &Connection,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    actor: &str,
    kind: &str,
) -> Result<EmotionVector, CompanionTurnEffectRepositoryError> {
    connection
        .query_row(
            "SELECT warmth, trust, calm, vulnerability, longing, hurt, tension,
                    irritation, affection_intensity, reassurance_need
             FROM companion_turn_effect_emotion_deltas
             WHERE conversation_id = ?1 AND turn_id = ?2 AND actor = ?3 AND kind = ?4",
            params![conversation_id.to_string(), turn_id.to_string(), actor, kind],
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
        .map_err(effect_corrupt)
}

fn load_effect_strings(
    connection: &Connection,
    sql: &str,
    id: &str,
    kind: &str,
) -> Result<Vec<String>, CompanionTurnEffectRepositoryError> {
    let mut statement = connection.prepare(sql).map_err(effect_failure)?;
    statement
        .query_map(params![id, kind], |row| row.get(0))
        .map_err(effect_failure)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(effect_corrupt)
}

fn load_source_messages(
    connection: &Connection,
    effect_id: CompanionEffectId,
) -> Result<Vec<String>, CompanionTurnEffectRepositoryError> {
    let mut statement = connection
        .prepare(
            "SELECT message_id FROM companion_turn_effect_source_messages
             WHERE effect_id = ?1 ORDER BY ordinal",
        )
        .map_err(effect_failure)?;
    statement
        .query_map([effect_id.to_string()], |row| row.get(0))
        .map_err(effect_failure)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(effect_corrupt)
}

pub(crate) fn load_effect(
    connection: &Connection,
    conversation_id: ConversationId,
    assistant_message_id: MessageId,
) -> Result<Option<CompanionTurnEffect>, CompanionTurnEffectRepositoryError> {
    let row = connection
        .query_row(
            "SELECT e.id, e.turn_id, e.user_message_id, e.status, e.summary,
                    e.enqueued_at, e.created_at, e.updated_at,
                    d.closeness_delta, d.trust_delta, d.affection_delta,
                    d.tension_delta, d.stability_delta, d.actor, d.pre_state_json
             FROM companion_turn_effects e
             JOIN companion_turn_effect_drafts d
               ON d.conversation_id = e.conversation_id AND d.turn_id = e.turn_id
              AND d.effect_id = e.id
             WHERE e.conversation_id = ?1 AND e.assistant_message_id = ?2",
            params![
                conversation_id.to_string(),
                assistant_message_id.to_string()
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, f64>(8)?,
                    row.get::<_, f64>(9)?,
                    row.get::<_, f64>(10)?,
                    row.get::<_, f64>(11)?,
                    row.get::<_, f64>(12)?,
                    row.get::<_, String>(13)?,
                    row.get::<_, Option<String>>(14)?,
                ))
            },
        )
        .optional()
        .map_err(effect_failure)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let id = CompanionEffectId::from_str(&row.0).map_err(effect_corrupt)?;
    let turn_id = GenerationTurnId::from_str(&row.1).map_err(effect_corrupt)?;
    let user_message_id = row
        .2
        .map(|value| MessageId::from_str(&value).map_err(effect_corrupt))
        .transpose()?;
    let actor = match row.13.as_str() {
        "user" => EffectActor::User,
        "companion" => EffectActor::Companion,
        _ => {
            return Err(CompanionTurnEffectRepositoryError::Corrupt {
                reason: "a stored effect actor is not recognised".to_owned(),
            });
        }
    };
    let pre_state = decode_pre_state(row.14)?;
    let stored_status = match row.3.as_str() {
        "processing" => CompanionTurnEffectStatus::Processing,
        "ready" => CompanionTurnEffectStatus::Ready,
        "failed" => CompanionTurnEffectStatus::Failed,
        _ => {
            return Err(CompanionTurnEffectRepositoryError::Corrupt {
                reason: "a stored effect status is not recognised".to_owned(),
            });
        }
    };
    let signal_sql = "SELECT value FROM companion_turn_effect_signal_changes
                      WHERE conversation_id = ?1 AND turn_id = ?2 AND actor = ?3 AND change_kind = ?4
                      ORDER BY ordinal";
    let mut signal_statement = connection.prepare(signal_sql).map_err(effect_failure)?;
    let mut load_signals = |kind: &str| -> Result<Vec<String>, CompanionTurnEffectRepositoryError> {
        signal_statement
            .query_map(
                params![conversation_id.to_string(), turn_id.to_string(), actor.as_db_str(), kind],
                |row| row.get(0),
            )
            .map_err(effect_failure)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(effect_corrupt)
    };
    let added_signals = load_signals("added")?;
    let removed_signals = load_signals("removed")?;
    drop(signal_statement);
    let memory_sql = "SELECT memory_id FROM companion_turn_effect_memory_changes
                      WHERE effect_id = ?1 AND change_kind = ?2 ORDER BY ordinal";
    let parse_memories = |kind: &str| -> Result<Vec<MemoryId>, CompanionTurnEffectRepositoryError> {
        load_effect_strings(connection, memory_sql, &id.to_string(), kind)?
            .into_iter()
            .map(|value| MemoryId::from_str(&value).map_err(effect_corrupt))
            .collect()
    };
    let source_window = row
        .5
        .map(|enqueued_at| {
            load_source_messages(connection, id)?
                .into_iter()
                .map(|value| MessageId::from_str(&value).map_err(effect_corrupt))
                .collect::<Result<Vec<_>, _>>()
                .map(|message_ids| CompanionEffectSourceWindow {
                    message_ids,
                    enqueued_at: TimestampMillis::new(enqueued_at),
                })
        })
        .transpose()?;
    let mut effect = CompanionTurnEffect {
        id,
        conversation_id,
        turn_id,
        user_message_id,
        assistant_message_id,
        status: stored_status,
        summary: row.4,
        seed: CompanionTurnEffectSeed {
            relationship_delta: RelationshipDelta {
                closeness: row.8,
                trust: row.9,
                affection: row.10,
                tension: row.11,
                stability: row.12,
            },
            emotion_delta: CompanionEmotionDelta {
                felt: load_effect_vector(connection, conversation_id, turn_id, actor.as_db_str(), "felt")?,
                expressed: load_effect_vector(connection, conversation_id, turn_id, actor.as_db_str(), "expressed")?,
                blocked: load_effect_vector(connection, conversation_id, turn_id, actor.as_db_str(), "blocked")?,
            },
            signal_changes: CompanionSignalChanges {
                added: added_signals,
                removed: removed_signals,
            },
            actor,
            pre_state,
            post_state: None,
        },
        memory_changes: CompanionMemoryChanges {
            added: parse_memories("added")?,
            updated: parse_memories("updated")?,
            superseded: parse_memories("superseded")?,
        },
        source_window,
        created_at: TimestampMillis::new(row.6),
        updated_at: TimestampMillis::new(row.7),
    };
    effect.seed.validate()?;
    if effect.updated_at < effect.created_at {
        return Err(CompanionTurnEffectRepositoryError::Corrupt {
            reason: "a stored effect was updated before it was created".to_owned(),
        });
    }
    match stored_status {
        CompanionTurnEffectStatus::Processing
            if effect.summary.is_none()
                && effect.memory_changes == CompanionMemoryChanges::default()
                && effect.source_window.is_none() => {}
        CompanionTurnEffectStatus::Ready => CompanionTurnEffectOutcome::Ready {
            summary: effect.summary.clone(),
            memory_changes: effect.memory_changes.clone(),
            source_window: effect.source_window.clone().ok_or_else(|| {
                CompanionTurnEffectRepositoryError::Corrupt {
                    reason: "a ready effect has no source window".to_owned(),
                }
            })?,
        }
        .validate()?,
        CompanionTurnEffectStatus::Failed
            if effect.memory_changes == CompanionMemoryChanges::default()
                && effect.source_window.is_none() =>
        {
            CompanionTurnEffectOutcome::Failed {
                summary: effect.summary.clone().ok_or_else(|| {
                    CompanionTurnEffectRepositoryError::Corrupt {
                        reason: "a failed effect has no summary".to_owned(),
                    }
                })?,
            }
            .validate()?;
        }
        _ => {
            return Err(CompanionTurnEffectRepositoryError::Corrupt {
                reason: "a stored effect combines a status with fields that do not belong to it"
                    .to_owned(),
            });
        }
    }
    if connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM companion_turn_effect_invalidations WHERE effect_id=?1)",
            [id.to_string()],
            |row| row.get::<_, bool>(0),
        )
        .map_err(effect_failure)?
    {
        effect.status = CompanionTurnEffectStatus::Invalidated;
    }
    Ok(Some(effect))
}

impl CompanionTurnEffectRepository for Database {
    fn companion_pre_state_for_message(
        &self,
        conversation_id: ConversationId,
        assistant_message_id: MessageId,
    ) -> Result<
        Option<lettuce_companions::CompanionMessageCheckpoint>,
        CompanionTurnEffectRepositoryError,
    > {
        let connection = self.connection().map_err(effect_failure)?;
        let row: Option<(String, Option<String>, Option<i64>)> = connection
            .query_row(
                "SELECT t.id,
                        (SELECT d.pre_state_json FROM companion_turn_effect_drafts d
                         WHERE d.conversation_id = t.conversation_id AND d.turn_id = t.id
                           AND d.actor = 'companion' AND d.pre_state_json IS NOT NULL
                         LIMIT 1),
                        (SELECT d.applied_relationship_revision FROM companion_turn_effect_drafts d
                         WHERE d.conversation_id = t.conversation_id AND d.turn_id = t.id
                           AND d.actor = 'companion' AND d.pre_state_json IS NOT NULL
                         LIMIT 1)
                 FROM conversation_turns t
                 WHERE t.conversation_id = ?1 AND t.target_message_id = ?2
                 ORDER BY t.created_at, t.id
                 LIMIT 1",
                params![
                    conversation_id.to_string(),
                    assistant_message_id.to_string()
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(effect_failure)?;
        let Some((turn_id, pre_state_json, applied)) = row else {
            return Ok(None);
        };
        let turn_id = GenerationTurnId::from_str(&turn_id).map_err(effect_corrupt)?;
        let pre_state = decode_pre_state(pre_state_json)?;
        let applied_relationship_revision = decode_applied_relationship_revision(applied)?;
        Ok(Some(lettuce_companions::CompanionMessageCheckpoint {
            turn_id,
            pre_state,
            applied_relationship_revision,
        }))
    }

    fn active_branch_for_conversation(
        &self,
        conversation_id: ConversationId,
    ) -> Result<lettuce_types::ConversationBranchId, CompanionTurnEffectRepositoryError> {
        let connection = self.connection().map_err(effect_failure)?;
        let branch: Option<String> = connection
            .query_row(
                "SELECT active_branch_id FROM conversations WHERE id = ?1",
                [conversation_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(effect_failure)?;
        branch
            .ok_or(CompanionTurnEffectRepositoryError::NotFound)?
            .parse()
            .map_err(effect_corrupt)
    }

    fn branch_for_effect(
        &self,
        effect_id: CompanionEffectId,
    ) -> Result<lettuce_types::ConversationBranchId, CompanionTurnEffectRepositoryError> {
        let connection = self.connection().map_err(effect_failure)?;
        let branch: Option<String> = connection.query_row(
            "SELECT turn.branch_id FROM companion_turn_effects effect JOIN conversation_turns turn ON turn.id = effect.turn_id AND turn.conversation_id = effect.conversation_id WHERE effect.id = ?1",
            [effect_id.to_string()], |row| row.get(0),
        ).optional().map_err(effect_failure)?;
        branch
            .ok_or(CompanionTurnEffectRepositoryError::NotFound)?
            .parse()
            .map_err(effect_corrupt)
    }

    fn failed_memory_cycles(
        &self,
        effect: &CompanionTurnEffect,
    ) -> Result<u32, CompanionTurnEffectRepositoryError> {
        let connection = self.connection().map_err(effect_failure)?;
        let count = connection
            .query_row(
                "SELECT COUNT(DISTINCT attempt.id)
                   FROM dynamic_memory_run_attempts attempt
                   JOIN dynamic_memory_runs run ON run.id = attempt.run_id
                   JOIN dynamic_memory_run_source_messages source ON source.run_id = run.id
                  WHERE run.conversation_id = ?1 AND source.message_id = ?2
                    AND attempt.status = 'failed' AND attempt.finished_at >= ?3",
                params![
                    effect.conversation_id.to_string(),
                    effect.assistant_message_id.to_string(),
                    effect.updated_at.get()
                ],
                |row| row.get::<_, i64>(0),
            )
            .map_err(effect_failure)?;
        u32::try_from(count).map_err(effect_corrupt)
    }

    fn reopen_failed(
        &self,
        conversation_id: ConversationId,
        now: TimestampMillis,
    ) -> Result<u32, CompanionTurnEffectRepositoryError> {
        let connection = self.connection().map_err(effect_failure)?;
        let reopened = connection
            .execute(
                "UPDATE companion_turn_effects
                    SET status = 'processing', summary = NULL, enqueued_at = NULL,
                        updated_at = max(updated_at, ?2)
                  WHERE conversation_id = ?1 AND status = 'failed'
                    AND NOT EXISTS (
                        SELECT 1 FROM companion_turn_effect_invalidations invalidation
                        WHERE invalidation.effect_id = companion_turn_effects.id
                    )",
                params![conversation_id.to_string(), now.get()],
            )
            .map_err(effect_failure)?;
        u32::try_from(reopened).map_err(effect_corrupt)
    }

    fn get_for_message(
        &self,
        conversation_id: ConversationId,
        assistant_message_id: MessageId,
    ) -> Result<Option<CompanionTurnEffect>, CompanionTurnEffectRepositoryError> {
        let connection = self.connection().map_err(effect_failure)?;
        load_effect(&connection, conversation_id, assistant_message_id)
    }

    fn list_processing(
        &self,
        limit: u16,
    ) -> Result<Vec<CompanionTurnEffect>, CompanionTurnEffectRepositoryError> {
        if limit == 0 || limit > 512 {
            return Err(CompanionTurnEffectRepositoryError::Invalid {
                reason: "the processing effect limit is zero or above 512".to_owned(),
            });
        }
        let connection = self.connection().map_err(effect_failure)?;
        let identities = {
            let mut statement = connection
                .prepare(
                    "SELECT conversation_id, assistant_message_id
                     FROM companion_turn_effects
                     WHERE status = 'processing'
                       AND NOT EXISTS (
                           SELECT 1 FROM companion_turn_effect_invalidations invalidation
                           WHERE invalidation.effect_id = companion_turn_effects.id
                       )
                     ORDER BY conversation_id, created_at, id
                     LIMIT ?1",
                )
                .map_err(effect_failure)?;
            statement
                .query_map([i64::from(limit)], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(effect_failure)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(effect_failure)?
        };
        identities
            .into_iter()
            .map(|(conversation_id, assistant_message_id)| {
                let conversation_id =
                    ConversationId::from_str(&conversation_id).map_err(effect_corrupt)?;
                let assistant_message_id =
                    MessageId::from_str(&assistant_message_id).map_err(effect_corrupt)?;
                load_effect(&connection, conversation_id, assistant_message_id)?.ok_or_else(|| {
                    CompanionTurnEffectRepositoryError::Corrupt {
                        reason: "a listed effect row has no stored effect".to_owned(),
                    }
                })
            })
            .collect()
    }

    fn list_for_conversation(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Vec<CompanionTurnEffect>, CompanionTurnEffectRepositoryError> {
        let connection = self.connection().map_err(effect_failure)?;
        let assistant_ids = {
            let mut statement = connection
                .prepare(
                    "SELECT assistant_message_id FROM companion_turn_effects
                     WHERE conversation_id=?1 ORDER BY created_at, id",
                )
                .map_err(effect_failure)?;
            statement
                .query_map(params![conversation_id.to_string()], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(effect_failure)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(effect_failure)?
        };
        assistant_ids
            .into_iter()
            .map(|assistant_message_id| {
                let assistant_message_id =
                    MessageId::from_str(&assistant_message_id).map_err(effect_corrupt)?;
                load_effect(&connection, conversation_id, assistant_message_id)?.ok_or_else(|| {
                    CompanionTurnEffectRepositoryError::Corrupt {
                        reason: "a listed effect row has no stored effect".to_owned(),
                    }
                })
            })
            .collect()
    }

    fn list_processing_for_conversation(
        &self,
        conversation_id: ConversationId,
        limit: u16,
    ) -> Result<Vec<CompanionTurnEffect>, CompanionTurnEffectRepositoryError> {
        if limit == 0 || limit > 512 {
            return Err(CompanionTurnEffectRepositoryError::Invalid {
                reason: "the processing effect limit is zero or above 512".to_owned(),
            });
        }
        let connection = self.connection().map_err(effect_failure)?;
        let assistant_ids = {
            let mut statement = connection
                .prepare(
                    "SELECT assistant_message_id FROM companion_turn_effects
                     WHERE conversation_id = ?1
                       AND status = 'processing'
                       AND NOT EXISTS (
                           SELECT 1 FROM companion_turn_effect_invalidations invalidation
                           WHERE invalidation.effect_id = companion_turn_effects.id
                       )
                     ORDER BY created_at, id
                     LIMIT ?2",
                )
                .map_err(effect_failure)?;
            statement
                .query_map(
                    params![conversation_id.to_string(), i64::from(limit)],
                    |row| row.get::<_, String>(0),
                )
                .map_err(effect_failure)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(effect_failure)?
        };
        assistant_ids
            .into_iter()
            .map(|assistant_message_id| {
                let assistant_message_id =
                    MessageId::from_str(&assistant_message_id).map_err(effect_corrupt)?;
                load_effect(&connection, conversation_id, assistant_message_id)?.ok_or_else(|| {
                    CompanionTurnEffectRepositoryError::Corrupt {
                        reason: "a listed effect row has no stored effect".to_owned(),
                    }
                })
            })
            .collect()
    }

    fn settle(
        &self,
        effect_id: CompanionEffectId,
        outcome: CompanionTurnEffectOutcome,
        now: TimestampMillis,
    ) -> Result<CompanionTurnEffect, CompanionTurnEffectRepositoryError> {
        self.settle_memory_effect(None, effect_id, outcome, now)
    }

    fn settle_for_memory_attempt(
        &self,
        attempt_id: lettuce_types::DynamicMemoryAttemptId,
        effect_id: CompanionEffectId,
        outcome: CompanionTurnEffectOutcome,
        now: TimestampMillis,
    ) -> Result<CompanionTurnEffect, CompanionTurnEffectRepositoryError> {
        self.settle_memory_effect(Some(attempt_id), effect_id, outcome, now)
    }
}

impl Database {
    fn settle_memory_effect(
        &self,
        attempt_id: Option<lettuce_types::DynamicMemoryAttemptId>,
        effect_id: CompanionEffectId,
        outcome: CompanionTurnEffectOutcome,
        now: TimestampMillis,
    ) -> Result<CompanionTurnEffect, CompanionTurnEffectRepositoryError> {
        outcome.validate()?;
        let mut connection = self.connection().map_err(effect_failure)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(effect_failure)?;
        if let Some(attempt_id) = attempt_id {
            let attempt =
                crate::memory::dynamic_memory_run_adapter::load_attempt_in(&tx, attempt_id)
                    .map_err(|_| CompanionTurnEffectRepositoryError::Conflict)?;
            crate::job_adapter::ensure_job_attempt_in(
                &tx,
                attempt.job_id,
                attempt.job_attempt,
                now,
                false,
            )
            .map_err(|_| CompanionTurnEffectRepositoryError::Conflict)?;
        }
        let (conversation_id, user_message_id, assistant_message_id, created_at, current_status) =
            tx.query_row(
                "SELECT conversation_id, user_message_id, assistant_message_id, created_at, status
                 FROM companion_turn_effects
                 WHERE id = ?1",
                [effect_id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(effect_failure)?
            .ok_or(CompanionTurnEffectRepositoryError::NotFound)?;
        if tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM companion_turn_effect_invalidations WHERE effect_id=?1)",
                [effect_id.to_string()],
                |row| row.get::<_, bool>(0),
            )
            .map_err(effect_failure)?
        {
            return Err(CompanionTurnEffectRepositoryError::Conflict);
        }
        if current_status != "processing" {
            let conversation_id =
                ConversationId::from_str(&conversation_id).map_err(effect_corrupt)?;
            let assistant_message_id =
                MessageId::from_str(&assistant_message_id).map_err(effect_corrupt)?;
            let existing =
                load_effect(&tx, conversation_id, assistant_message_id)?.ok_or_else(|| {
                    CompanionTurnEffectRepositoryError::Corrupt {
                        reason: "a settled effect row has no stored effect".to_owned(),
                    }
                })?;
            let exact = match (&existing.status, &outcome) {
                (
                    CompanionTurnEffectStatus::Ready,
                    CompanionTurnEffectOutcome::Ready {
                        summary,
                        memory_changes,
                        source_window,
                    },
                ) => {
                    existing.summary == *summary
                        && existing.memory_changes == *memory_changes
                        && existing.source_window.as_ref() == Some(source_window)
                }
                (
                    CompanionTurnEffectStatus::Failed,
                    CompanionTurnEffectOutcome::Failed { summary },
                ) => existing.summary.as_ref() == Some(summary),
                _ => false,
            };
            if !exact {
                return Err(CompanionTurnEffectRepositoryError::Conflict);
            }
            tx.commit().map_err(effect_failure)?;
            return Ok(existing);
        }
        if now < TimestampMillis::new(created_at) {
            return Err(CompanionTurnEffectRepositoryError::Invalid {
                reason: "the settlement time is before the effect was created".to_owned(),
            });
        }
        let (status, summary, memory_changes, source_window) = match outcome {
            CompanionTurnEffectOutcome::Ready {
                summary,
                memory_changes,
                source_window,
            } => ("ready", summary, Some(memory_changes), Some(source_window)),
            CompanionTurnEffectOutcome::Failed { summary } => ("failed", Some(summary), None, None),
        };
        if let Some(window) = &source_window {
            let expected = user_message_id
                .iter()
                .cloned()
                .chain(std::iter::once(assistant_message_id.clone()))
                .collect::<std::collections::BTreeSet<_>>();
            let actual = window
                .message_ids
                .iter()
                .map(ToString::to_string)
                .collect::<std::collections::BTreeSet<_>>();
            if actual.len() != window.message_ids.len()
                || actual != expected
                || window.enqueued_at > now
            {
                return Err(CompanionTurnEffectRepositoryError::Invalid {
                    reason: "the source window differs from the stored messages or was enqueued after the settlement"
                        .to_owned(),
                });
            }
        }
        let enqueued_at = source_window.as_ref().map(|value| value.enqueued_at.get());
        if let Some(changes) = memory_changes {
            for (kind, values) in [
                ("added", changes.added),
                ("updated", changes.updated),
                ("superseded", changes.superseded),
            ] {
                for (ordinal, memory_id) in values.into_iter().enumerate() {
                    tx.execute(
                        "INSERT INTO companion_turn_effect_memory_changes
                           (effect_id, change_kind, ordinal, memory_id) VALUES (?1, ?2, ?3, ?4)",
                        params![
                            effect_id.to_string(),
                            kind,
                            i64::try_from(ordinal).map_err(effect_corrupt)?,
                            memory_id.to_string()
                        ],
                    )
                    .map_err(effect_failure)?;
                }
            }
        }
        if let Some(window) = source_window {
            for (ordinal, message_id) in window.message_ids.into_iter().enumerate() {
                tx.execute(
                    "INSERT INTO companion_turn_effect_source_messages
                       (effect_id, ordinal, message_id) VALUES (?1, ?2, ?3)",
                    params![
                        effect_id.to_string(),
                        i64::try_from(ordinal).map_err(effect_corrupt)?,
                        message_id.to_string()
                    ],
                )
                .map_err(effect_failure)?;
            }
        }
        tx.execute(
            "UPDATE companion_turn_effects
             SET status = ?2, summary = ?3, enqueued_at = ?4, updated_at = ?5
             WHERE id = ?1 AND status = 'processing'",
            params![
                effect_id.to_string(),
                status,
                summary,
                enqueued_at,
                now.get()
            ],
        )
        .map_err(effect_failure)?;
        let conversation_id = ConversationId::from_str(&conversation_id).map_err(effect_corrupt)?;
        let assistant_message_id =
            MessageId::from_str(&assistant_message_id).map_err(effect_corrupt)?;
        let effect = load_effect(&tx, conversation_id, assistant_message_id)?.ok_or_else(|| {
            CompanionTurnEffectRepositoryError::Corrupt {
                reason: "the stored effect could not be read back".to_owned(),
            }
        })?;
        tx.commit().map_err(effect_failure)?;
        Ok(effect)
    }
}

#[cfg(test)]
mod tests {
    use lettuce_companions::{
        CompanionStateOwner, CompanionStateReplacement, CompanionStateRepository,
        CompanionStateRepositoryError, EmotionVector, RegulationStyle, RelationshipDefaults,
        initial_runtime_state,
    };
    use lettuce_types::{
        CharacterId, ConversationBranchId, ConversationId, OperationRecordId, PersonaId, Revision,
        TimestampMillis,
    };
    use rusqlite::{TransactionBehavior, params};

    use crate::Database;

    fn insert_character(database: &Database, character_id: CharacterId) {
        let connection = database.connection().expect("database lock");
        connection
            .execute(
                "INSERT INTO characters (
                   id, status, name, normalized_name, profile_json, provenance_json,
                   defaults_json, interaction_mode, memory_policy, voice_autoplay,
                   presentation_json, revision, created_at, updated_at
                 ) VALUES (?1, 'active', 'Companion', 'companion', '{}', '{}', '{}',
                           'companion', 'dynamic', 0, '{}', 1, 1, 1)",
                [character_id.to_string()],
            )
            .expect("insert character");
    }

    fn insert_conversation(
        database: &Database,
        conversation_id: ConversationId,
        character_id: CharacterId,
    ) {
        let mut connection = database.connection().expect("database lock");
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("conversation transaction");
        let branch_id = ConversationBranchId::new();
        tx.execute(
            "INSERT INTO conversations (
               id, kind, lifecycle, title, active_branch_id, kind_json, revision,
               created_at, updated_at
             ) VALUES (?1, 'direct', 'active', 'Companion', ?2,
                       '{\"format_version\":1,\"value\":null}', 1, 1, 1)",
            params![conversation_id.to_string(), branch_id.to_string()],
        )
        .expect("insert conversation");
        tx.execute(
            "INSERT INTO conversation_branches (
               conversation_id, id, status, revision, created_at, updated_at
             ) VALUES (?1, ?2, 'active', 1, 1, 1)",
            params![conversation_id.to_string(), branch_id.to_string()],
        )
        .expect("insert branch");
        tx.execute(
            "INSERT INTO conversation_participants (
               conversation_id, id, role, ordinal, source_kind, source_id, enabled, muted,
               display_name, model_selection_json, revision, created_at, updated_at
             ) VALUES (?1, ?2, 'character', 0, 'character', ?3, 1, 0, 'Companion',
                       '{\"format_version\":1,\"value\":null}', 1, 1, 1)",
            params![
                conversation_id.to_string(),
                lettuce_types::ConversationParticipantId::new().to_string(),
                character_id.to_string()
            ],
        )
        .expect("insert participant");
        tx.commit().expect("commit conversation");
    }

    fn owner(
        conversation_id: ConversationId,
        character_id: CharacterId,
        persona_id: Option<PersonaId>,
    ) -> CompanionStateOwner {
        CompanionStateOwner {
            conversation_id,
            character_id,
            persona_id,
        }
    }

    fn initial(
        emotional_calm: f64,
        relationship_trust: f64,
    ) -> lettuce_companions::CompanionRuntimeState {
        let baseline = EmotionVector {
            calm: emotional_calm,
            ..EmotionVector::default()
        };
        let relationship = RelationshipDefaults {
            trust: relationship_trust,
            ..RelationshipDefaults::default()
        };
        initial_runtime_state(&baseline, &RegulationStyle::default(), &relationship)
    }

    #[test]
    fn relationship_carries_across_sessions_per_persona_while_emotion_stays_local() {
        let database = Database::open_in_memory().expect("open database");
        let character_id = CharacterId::new();
        let persona_a = PersonaId::new();
        let persona_b = PersonaId::new();
        let first_id = ConversationId::new();
        let second_id = ConversationId::new();
        let other_id = ConversationId::new();
        insert_character(&database, character_id);
        for id in [first_id, second_id, other_id] {
            insert_conversation(&database, id, character_id);
        }

        let first = database
            .create(
                owner(first_id, character_id, Some(persona_a)),
                initial(0.2, 0.8),
                TimestampMillis::new(10),
            )
            .expect("create first state");
        assert_eq!(
            database.create(
                owner(first_id, character_id, Some(persona_a)),
                initial(0.2, 0.8),
                TimestampMillis::new(10),
            ),
            Ok(first.clone())
        );
        assert_eq!(
            database.create(
                owner(first_id, character_id, Some(persona_a)),
                initial(0.3, 0.8),
                TimestampMillis::new(10),
            ),
            Err(CompanionStateRepositoryError::AlreadyExists)
        );
        let second = database
            .create(
                owner(second_id, character_id, Some(persona_a)),
                initial(0.9, 0.1),
                TimestampMillis::new(20),
            )
            .expect("create second state");
        let other = database
            .create(
                owner(other_id, character_id, Some(persona_b)),
                initial(0.7, -0.3),
                TimestampMillis::new(30),
            )
            .expect("create other state");

        assert_eq!(first.state.emotional_state.felt.calm, 0.2);
        assert_eq!(second.state.emotional_state.felt.calm, 0.9);
        assert_eq!(second.state.relationship_state.trust, 0.8);
        assert_eq!(other.state.relationship_state.trust, -0.3);
    }

    /// The relationship is stored under the conversation's current persona;
    /// a persona without one keeps the conversation's relationship.
    #[test]
    fn a_persona_switched_mid_chat_reads_and_writes_its_own_relationship() {
        let database = Database::open_in_memory().expect("open database");
        let character_id = CharacterId::new();
        let persona_a = PersonaId::new();
        let persona_b = PersonaId::new();
        let persona_c = PersonaId::new();
        let chat = ConversationId::new();
        let other = ConversationId::new();
        insert_character(&database, character_id);
        insert_conversation(&database, chat, character_id);
        insert_conversation(&database, other, character_id);
        database
            .create(
                owner(chat, character_id, Some(persona_a)),
                initial(0.2, 0.1),
                TimestampMillis::new(10),
            )
            .expect("create chat state");
        database
            .create(
                owner(other, character_id, Some(persona_b)),
                initial(0.5, 0.9),
                TimestampMillis::new(10),
            )
            .expect("create persona B bond");
        let as_b = database
            .get(owner(chat, character_id, Some(persona_b)))
            .expect("read as B")
            .expect("state");
        assert_eq!(as_b.state.relationship_state.trust, 0.9);
        assert_eq!(as_b.state.emotional_state.felt.calm, 0.2);

        let as_c = database
            .get(owner(chat, character_id, Some(persona_c)))
            .expect("read as C")
            .expect("state");
        assert_eq!(as_c.state.relationship_state.trust, 0.1);
        let mut next = as_c.state.clone();
        next.relationship_state.trust = 0.4;
        database
            .replace(
                owner(chat, character_id, Some(persona_c)),
                OperationRecordId::new(),
                CompanionStateReplacement {
                    expected_session_revision: as_c.session_revision,
                    expected_relationship_revision: as_c.relationship_revision,
                    state: next,
                    applied_at: TimestampMillis::new(20),
                },
            )
            .expect("write as C");
        assert_eq!(
            database
                .get(owner(chat, character_id, Some(persona_c)))
                .expect("reread as C")
                .expect("state")
                .state
                .relationship_state
                .trust,
            0.4
        );
        assert_eq!(
            database
                .get(owner(chat, character_id, Some(persona_a)))
                .expect("read as A")
                .expect("state")
                .state
                .relationship_state
                .trust,
            0.1
        );
    }

    #[test]
    fn atomic_replace_is_retryable_and_visible_to_same_persona_sessions() {
        let database = Database::open_in_memory().expect("open database");
        let character_id = CharacterId::new();
        let persona_id = PersonaId::new();
        let first_id = ConversationId::new();
        let second_id = ConversationId::new();
        insert_character(&database, character_id);
        insert_conversation(&database, first_id, character_id);
        insert_conversation(&database, second_id, character_id);
        let first_owner = owner(first_id, character_id, Some(persona_id));
        let second_owner = owner(second_id, character_id, Some(persona_id));
        let first = database
            .create(first_owner, initial(0.2, 0.1), TimestampMillis::new(10))
            .expect("create first");
        database
            .create(second_owner, initial(0.9, 0.9), TimestampMillis::new(20))
            .expect("create second");

        let mut next = first.state.clone();
        next.emotional_state.felt.calm = 0.4;
        next.relationship_state.trust = 0.7;
        next.updated_at = TimestampMillis::new(40);
        next.emotional_state.updated_at = TimestampMillis::new(40);
        next.relationship_state.last_interaction_at = TimestampMillis::new(40);
        let replacement = CompanionStateReplacement {
            expected_session_revision: first.session_revision,
            expected_relationship_revision: first.relationship_revision,
            state: next,
            applied_at: TimestampMillis::new(40),
        };
        let operation_id = OperationRecordId::new();
        let receipt = database
            .replace(first_owner, operation_id, replacement.clone())
            .expect("replace state");
        assert_eq!(
            database.replace(first_owner, operation_id, replacement.clone()),
            Ok(receipt)
        );

        let first_after = database
            .get(first_owner)
            .expect("load first")
            .expect("first state");
        let second_after = database
            .get(second_owner)
            .expect("load second")
            .expect("second state");
        assert_eq!(first_after.state.emotional_state.felt.calm, 0.4);
        assert_eq!(second_after.state.emotional_state.felt.calm, 0.9);
        assert_eq!(second_after.state.relationship_state.trust, 0.7);

        let mut changed = replacement;
        changed.state.relationship_state.trust = 0.6;
        assert_eq!(
            database.replace(first_owner, operation_id, changed),
            Err(CompanionStateRepositoryError::OperationMismatch)
        );
    }

    #[test]
    fn stale_relationship_revision_rolls_back_session_emotion() {
        let database = Database::open_in_memory().expect("open database");
        let character_id = CharacterId::new();
        let conversation_id = ConversationId::new();
        insert_character(&database, character_id);
        insert_conversation(&database, conversation_id, character_id);
        let owner = owner(conversation_id, character_id, None);
        let initial = database
            .create(owner, initial(0.2, 0.1), TimestampMillis::new(10))
            .expect("create state");
        let mut changed = initial.state.clone();
        changed.emotional_state.felt.calm = 0.8;
        let replacement = CompanionStateReplacement {
            expected_session_revision: initial.session_revision,
            expected_relationship_revision: Revision::new(2),
            state: changed,
            applied_at: TimestampMillis::new(20),
        };
        assert_eq!(
            database.replace(owner, OperationRecordId::new(), replacement),
            Err(CompanionStateRepositoryError::Conflict)
        );
        let loaded = database.get(owner).expect("load").expect("state");
        assert_eq!(loaded.state.emotional_state.felt.calm, 0.2);
        assert_eq!(loaded.session_revision, Revision::INITIAL);
    }

    #[test]
    fn two_database_handles_enforce_both_runtime_revisions() {
        let path = std::env::temp_dir().join(format!(
            "lettuce-companion-state-cas-{}.db",
            OperationRecordId::new()
        ));
        let first = Database::open(&path).expect("first database");
        let character_id = CharacterId::new();
        let conversation_id = ConversationId::new();
        insert_character(&first, character_id);
        insert_conversation(&first, conversation_id, character_id);
        let second = Database::open(&path).expect("second database");
        let owner = owner(conversation_id, character_id, None);
        let snapshot = first
            .create(owner, initial(0.2, 0.1), TimestampMillis::new(10))
            .expect("create state");
        let stale = second.get(owner).expect("load stale").expect("state");

        let mut first_state = snapshot.state.clone();
        first_state.relationship_state.trust = 0.6;
        first
            .replace(
                owner,
                OperationRecordId::new(),
                CompanionStateReplacement {
                    expected_session_revision: snapshot.session_revision,
                    expected_relationship_revision: snapshot.relationship_revision,
                    state: first_state,
                    applied_at: TimestampMillis::new(20),
                },
            )
            .expect("first replace");
        let stale_session_revision = stale.session_revision;
        let stale_relationship_revision = stale.relationship_revision;
        let mut stale_state = stale.state;
        stale_state.emotional_state.felt.calm = 0.8;
        assert_eq!(
            second.replace(
                owner,
                OperationRecordId::new(),
                CompanionStateReplacement {
                    expected_session_revision: stale_session_revision,
                    expected_relationship_revision: stale_relationship_revision,
                    state: stale_state,
                    applied_at: TimestampMillis::new(21),
                },
            ),
            Err(CompanionStateRepositoryError::Conflict)
        );
        drop(first);
        drop(second);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn missing_normalized_vector_fails_closed() {
        let database = Database::open_in_memory().expect("open database");
        let character_id = CharacterId::new();
        let conversation_id = ConversationId::new();
        insert_character(&database, character_id);
        insert_conversation(&database, conversation_id, character_id);
        let owner = owner(conversation_id, character_id, None);
        database
            .create(owner, initial(0.2, 0.1), TimestampMillis::new(10))
            .expect("create state");
        database
            .connection()
            .expect("database lock")
            .execute(
                "DELETE FROM companion_emotion_vectors
                 WHERE conversation_id = ?1 AND kind = 'felt'",
                [conversation_id.to_string()],
            )
            .expect("delete vector");
        assert!(matches!(
            database.get(owner),
            Err(CompanionStateRepositoryError::Corrupt { .. })
        ));
    }

    #[test]
    fn a_revert_keeps_the_shared_relationship_when_another_session_advanced_it() {
        let database = Database::open_in_memory().expect("open database");
        let character_id = CharacterId::new();
        let persona_id = PersonaId::new();
        let a_id = ConversationId::new();
        let b_id = ConversationId::new();
        insert_character(&database, character_id);
        insert_conversation(&database, a_id, character_id);
        insert_conversation(&database, b_id, character_id);
        let owner_a = owner(a_id, character_id, Some(persona_id));
        let owner_b = owner(b_id, character_id, Some(persona_id));

        // A's pre-turn checkpoint (calm 0.2, shared trust 0.5), then A applies its
        // turn, advancing its emotion and the shared relationship.
        let a_pre = database
            .create(owner_a, initial(0.2, 0.5), TimestampMillis::new(10))
            .expect("create A");
        database
            .create(owner_b, initial(0.2, 0.5), TimestampMillis::new(10))
            .expect("create B");
        let mut a_turn = a_pre.state.clone();
        a_turn.emotional_state.felt.calm = 0.6;
        a_turn.relationship_state.trust = 0.7;
        database
            .replace(
                owner_a,
                OperationRecordId::new(),
                CompanionStateReplacement {
                    expected_session_revision: a_pre.session_revision,
                    expected_relationship_revision: a_pre.relationship_revision,
                    state: a_turn,
                    applied_at: TimestampMillis::new(20),
                },
            )
            .expect("A applies its turn");
        let applied = database.get(owner_a).expect("read A").expect("A state");
        let applied_relationship_revision = applied.relationship_revision;

        // A second conversation of the same character advances the shared
        // relationship after A's turn.
        let b_now = database.get(owner_b).expect("read B").expect("B state");
        let mut b_turn = b_now.state.clone();
        b_turn.relationship_state.trust = 0.9;
        database
            .replace(
                owner_b,
                OperationRecordId::new(),
                CompanionStateReplacement {
                    expected_session_revision: b_now.session_revision,
                    expected_relationship_revision: b_now.relationship_revision,
                    state: b_turn,
                    applied_at: TimestampMillis::new(30),
                },
            )
            .expect("B advances the shared relationship");

        // Reverting A to its checkpoint must not clobber B's progress: the shared
        // revision moved past what A's turn produced, so only A's session reverts.
        let mut connection = database.connection().expect("database lock");
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("transaction");
        super::revert_companion_state_to_checkpoint_in(
            &tx,
            owner_a,
            a_pre.state.clone(),
            Some(applied_relationship_revision),
            TimestampMillis::new(40),
        )
        .expect("revert A");
        tx.commit().expect("commit");
        drop(connection);

        let reverted = database.get(owner_a).expect("reread A").expect("A state");
        assert_eq!(
            reverted.state.emotional_state.felt.calm, 0.2,
            "A's emotion reverts to its checkpoint"
        );
        assert_eq!(
            reverted.state.relationship_state.trust, 0.9,
            "the shared relationship keeps the other conversation's progress"
        );
        assert_eq!(
            reverted.relationship_revision,
            database.get(owner_b).expect("read B").expect("B state").relationship_revision,
            "the shared relationship revision is untouched by the session-only revert"
        );
    }

    #[test]
    fn a_revert_rolls_the_shared_relationship_back_when_it_is_still_the_latest_write() {
        let database = Database::open_in_memory().expect("open database");
        let character_id = CharacterId::new();
        let persona_id = PersonaId::new();
        let a_id = ConversationId::new();
        insert_character(&database, character_id);
        insert_conversation(&database, a_id, character_id);
        let owner_a = owner(a_id, character_id, Some(persona_id));

        let a_pre = database
            .create(owner_a, initial(0.2, 0.5), TimestampMillis::new(10))
            .expect("create A");
        let mut a_turn = a_pre.state.clone();
        a_turn.emotional_state.felt.calm = 0.6;
        a_turn.relationship_state.trust = 0.7;
        database
            .replace(
                owner_a,
                OperationRecordId::new(),
                CompanionStateReplacement {
                    expected_session_revision: a_pre.session_revision,
                    expected_relationship_revision: a_pre.relationship_revision,
                    state: a_turn,
                    applied_at: TimestampMillis::new(20),
                },
            )
            .expect("A applies its turn");
        let applied = database.get(owner_a).expect("read A").expect("A state");

        // No one else touched the shared relationship: the current revision still
        // equals what A's turn produced, so the full checkpoint is restored.
        let mut connection = database.connection().expect("database lock");
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("transaction");
        super::revert_companion_state_to_checkpoint_in(
            &tx,
            owner_a,
            a_pre.state.clone(),
            Some(applied.relationship_revision),
            TimestampMillis::new(40),
        )
        .expect("revert A");
        tx.commit().expect("commit");
        drop(connection);

        let reverted = database.get(owner_a).expect("reread A").expect("A state");
        assert_eq!(reverted.state.emotional_state.felt.calm, 0.2);
        assert_eq!(
            reverted.state.relationship_state.trust, 0.5,
            "the shared relationship rolls back with the checkpoint"
        );
    }

    #[test]
    fn a_sole_owner_revert_rolls_back_even_after_later_turns_advanced_the_shared_row() {
        // The single-chat multi-turn rewind: later turns of the same (and only)
        // conversation advanced the shared revision past the checkpoint, so the
        // per-turn revision no longer matches — but with no other conversation to
        // clobber, the whole checkpoint still restores.
        let database = Database::open_in_memory().expect("open database");
        let character_id = CharacterId::new();
        let persona_id = PersonaId::new();
        let a_id = ConversationId::new();
        insert_character(&database, character_id);
        insert_conversation(&database, a_id, character_id);
        let owner_a = owner(a_id, character_id, Some(persona_id));

        let a_pre = database
            .create(owner_a, initial(0.2, 0.5), TimestampMillis::new(10))
            .expect("create A");
        let mut turn_one = a_pre.state.clone();
        turn_one.emotional_state.felt.calm = 0.6;
        turn_one.relationship_state.trust = 0.7;
        database
            .replace(
                owner_a,
                OperationRecordId::new(),
                CompanionStateReplacement {
                    expected_session_revision: a_pre.session_revision,
                    expected_relationship_revision: a_pre.relationship_revision,
                    state: turn_one,
                    applied_at: TimestampMillis::new(20),
                },
            )
            .expect("A applies turn one");
        let after_one = database.get(owner_a).expect("read A").expect("A state");
        let applied_after_one = after_one.relationship_revision;

        // A later turn advances the shared revision past the checkpoint.
        let mut turn_two = after_one.state.clone();
        turn_two.relationship_state.trust = 0.9;
        database
            .replace(
                owner_a,
                OperationRecordId::new(),
                CompanionStateReplacement {
                    expected_session_revision: after_one.session_revision,
                    expected_relationship_revision: after_one.relationship_revision,
                    state: turn_two,
                    applied_at: TimestampMillis::new(30),
                },
            )
            .expect("A applies turn two");

        let mut connection = database.connection().expect("database lock");
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("transaction");
        super::revert_companion_state_to_checkpoint_in(
            &tx,
            owner_a,
            a_pre.state.clone(),
            Some(applied_after_one),
            TimestampMillis::new(40),
        )
        .expect("revert A");
        tx.commit().expect("commit");
        drop(connection);

        let reverted = database.get(owner_a).expect("reread A").expect("A state");
        assert_eq!(
            reverted.state.relationship_state.trust, 0.5,
            "the sole owner rolls the shared relationship fully back despite the advanced revision"
        );
        assert_eq!(reverted.state.emotional_state.felt.calm, 0.2);
    }

    #[test]
    fn another_conversation_of_the_character_forces_a_conservative_revert_across_personas() {
        // A sibling conversation of the same character — even on a different
        // persona, which shares no relationship row with this one — makes the
        // revert fall back to the revision guard instead of claiming sole
        // ownership. This is what closes the persona-switch clobber: a
        // conversation that advanced a shared row and then switched personas still
        // has a session row for the character, so it is counted, and the revert
        // here stays session-only rather than rolling the shared relationship back
        // over that other conversation's progress.
        let database = Database::open_in_memory().expect("open database");
        let character_id = CharacterId::new();
        let persona_p = PersonaId::new();
        let persona_q = PersonaId::new();
        let a_id = ConversationId::new();
        let b_id = ConversationId::new();
        insert_character(&database, character_id);
        insert_conversation(&database, a_id, character_id);
        insert_conversation(&database, b_id, character_id);
        let owner_a = owner(a_id, character_id, Some(persona_p));

        let a_pre = database
            .create(owner_a, initial(0.2, 0.5), TimestampMillis::new(10))
            .expect("create A");
        let mut turn_one = a_pre.state.clone();
        turn_one.emotional_state.felt.calm = 0.6;
        turn_one.relationship_state.trust = 0.6;
        database
            .replace(
                owner_a,
                OperationRecordId::new(),
                CompanionStateReplacement {
                    expected_session_revision: a_pre.session_revision,
                    expected_relationship_revision: a_pre.relationship_revision,
                    state: turn_one,
                    applied_at: TimestampMillis::new(20),
                },
            )
            .expect("A turn one");
        let after_one = database.get(owner_a).expect("read A").expect("A state");
        let applied_after_one = after_one.relationship_revision;
        let mut turn_two = after_one.state.clone();
        turn_two.relationship_state.trust = 0.7;
        database
            .replace(
                owner_a,
                OperationRecordId::new(),
                CompanionStateReplacement {
                    expected_session_revision: after_one.session_revision,
                    expected_relationship_revision: after_one.relationship_revision,
                    state: turn_two,
                    applied_at: TimestampMillis::new(30),
                },
            )
            .expect("A turn two");

        // A sibling conversation of the same character exists on another persona.
        database
            .create(
                owner(b_id, character_id, Some(persona_q)),
                initial(0.9, 0.9),
                TimestampMillis::new(40),
            )
            .expect("create sibling B");

        let mut connection = database.connection().expect("database lock");
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("transaction");
        super::revert_companion_state_to_checkpoint_in(
            &tx,
            owner_a,
            a_pre.state.clone(),
            Some(applied_after_one),
            TimestampMillis::new(50),
        )
        .expect("revert A");
        tx.commit().expect("commit");
        drop(connection);

        let reverted = database.get(owner_a).expect("reread A").expect("A state");
        assert_eq!(
            reverted.state.relationship_state.trust, 0.7,
            "a sibling conversation forces a conservative session-only revert; the relationship is not rolled back"
        );
        assert_eq!(
            reverted.state.emotional_state.felt.calm, 0.2,
            "the per-conversation emotion still reverts"
        );
    }
}
