use std::str::FromStr;

use blake3::Hasher;
use lettuce_companions::{
    CompanionContinueRepositoryError, CompanionContinuityEpisode, CompanionConversationContinuer,
    CompanionConversationCreator, CompanionConversationEditor, CompanionConversationFinalizer,
    CompanionConversationSender, CompanionEditRepositoryError, CompanionFinalizeRepositoryError,
    CompanionLaunchRepositoryError, CompanionMemoryChanges, CompanionRuntimeState,
    CompanionSendRepositoryError, CompanionStateOwner, CompanionStateReplacement,
    CompanionStateRepository, CompanionStateRepositoryError, CompanionStateSnapshot,
    CompanionTurnEffect, CompanionTurnEffectRepository, CompanionTurnEffectRepositoryError,
    CompanionTurnEffectSeed, CompanionTurnEffectStatus, PreparedCompanionContinue,
    PreparedCompanionEdit, PreparedCompanionLaunch, PreparedCompanionReply, PreparedCompanionSend,
    validate_runtime_state,
};
use lettuce_types::{
    CharacterId, CompanionEffectId, ConversationId, GenerationAttemptId, GenerationTurnId,
    MessageId, Revision, TimestampMillis, UsageEventId,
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

/// The ten emotions of an older version, as tests seed its tables with them.
#[cfg(test)]
pub(crate) type LegacyEmotionVector = [f64; 10];

#[cfg(test)]
fn insert_vector(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    kind: &str,
    values: &LegacyEmotionVector,
) -> Result<(), Error> {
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

#[cfg(test)]
pub(crate) fn replace_vectors(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    felt: &LegacyEmotionVector,
) -> Result<(), Error> {
    tx.execute(
        "DELETE FROM companion_emotion_vectors WHERE conversation_id = ?1",
        [conversation_id.to_string()],
    )
    .map_err(failure)?;
    for (kind, vector) in [
        ("felt", felt),
        ("expressed", felt),
        ("blocked", &[0.0; 10]),
        ("momentum", &[0.0; 10]),
    ] {
        insert_vector(tx, conversation_id, kind, vector)?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn replace_signals(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    active_signals: &[String],
) -> Result<(), Error> {
    tx.execute(
        "DELETE FROM companion_state_signals WHERE conversation_id = ?1",
        [conversation_id.to_string()],
    )
    .map_err(failure)?;
    for (scope, values) in [("driver", active_signals), ("active", active_signals)] {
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

/// The chat's current state: the log row of its branch tail, else the baseline of its companion.
pub(crate) fn get_in(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
) -> Result<Option<CompanionStateSnapshot>, Error> {
    let character: Option<String> = tx
        .query_row(
            "SELECT character_id FROM companion_session_states WHERE conversation_id = ?1",
            [owner.conversation_id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(corrupt)?;
    let Some(character) = character else {
        return Ok(None);
    };
    if CharacterId::from_str(&character).map_err(corrupt)? != owner.character_id {
        return Err(Error::Corrupt {
            reason: "the stored companion state belongs to another character".to_owned(),
        });
    }
    let state = match read_branch_tail_emotion_in(tx, owner)? {
        Some(tail) => tail,
        None => soul_baseline_runtime_state_in(tx, owner.character_id)?,
    };
    validate_runtime_state(&state).map_err(|error| Error::Corrupt {
        reason: format!("the runtime state is invalid: {error:?}"),
    })?;
    Ok(Some(CompanionStateSnapshot { owner, state }))
}

/// The state logged at the active branch's newest visible message, or at its nearest ancestor that has a row; `None` when no message is logged.
fn read_branch_tail_emotion_in(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
) -> Result<Option<CompanionRuntimeState>, Error> {
    let conversation_id = owner.conversation_id.to_string();
    let character_id = owner.character_id.to_string();
    let key = persona_key(owner);
    let tail_json: Option<String> = tx
        .query_row(
            "SELECT e.calculated_state_json
             FROM conversations c
             JOIN conversation_branches b
               ON b.conversation_id = c.id AND b.id = c.active_branch_id
             JOIN companion_message_effects e
               ON e.conversation_id = c.id
                  AND e.message_id = COALESCE(
                        (SELECT m.id FROM conversation_messages m
                         WHERE m.conversation_id = c.id
                           AND m.branch_id = c.active_branch_id
                           AND m.visibility <> 'tombstoned'
                         ORDER BY m.timeline_ordinal DESC LIMIT 1),
                        b.head_message_id, b.fork_message_id
                      )
                  AND e.character_id = ?2 AND e.persona_key = ?3
                  AND e.source = 'turn' AND e.counterpart_character_id IS NULL
                  AND EXISTS (SELECT 1 FROM conversation_messages v
                              WHERE v.conversation_id = e.conversation_id
                                AND v.id = e.message_id AND v.visibility <> 'tombstoned')
             WHERE c.id = ?1",
            params![conversation_id, character_id, key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(corrupt)?;
    let json = match tail_json {
        Some(json) => Some(json),
        None => tx
            .query_row(
                "WITH RECURSIVE walk(mid, depth) AS (
                     SELECT COALESCE(
                              (SELECT m.id FROM conversation_messages m
                               WHERE m.conversation_id = c.id
                                 AND m.branch_id = c.active_branch_id
                                 AND m.visibility <> 'tombstoned'
                               ORDER BY m.timeline_ordinal DESC LIMIT 1),
                              b.head_message_id, b.fork_message_id
                            ), 0
                     FROM conversations c
                     JOIN conversation_branches b
                       ON b.conversation_id = c.id AND b.id = c.active_branch_id
                     WHERE c.id = ?1
                     UNION ALL
                     SELECT m.parent_message_id, walk.depth + 1
                     FROM walk
                     JOIN conversation_messages m
                       ON m.conversation_id = ?1 AND m.id = walk.mid
                     WHERE m.parent_message_id IS NOT NULL
                       AND walk.depth <
                           (SELECT COUNT(*) FROM conversation_messages WHERE conversation_id = ?1)
                 )
                 SELECT e.calculated_state_json
                 FROM walk
                 JOIN companion_message_effects e
                   ON e.conversation_id = ?1 AND e.message_id = walk.mid
                      AND e.character_id = ?2 AND e.persona_key = ?3
                      AND e.source = 'turn' AND e.counterpart_character_id IS NULL
                      AND EXISTS (SELECT 1 FROM conversation_messages v
                              WHERE v.conversation_id = e.conversation_id
                                AND v.id = e.message_id AND v.visibility <> 'tombstoned')
                 ORDER BY walk.depth ASC
                 LIMIT 1",
                params![conversation_id, character_id, key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(corrupt)?,
    };
    let Some(json) = json else {
        return Ok(None);
    };
    let state: CompanionRuntimeState = serde_json::from_str(&json).map_err(corrupt)?;
    Ok(Some(state))
}

/// The freshly recomputed soul baseline — byte-identical to the create-time seed
/// a launch writes (`initial_runtime_state` over the character's soul). The state a
/// companion conversation has before its first logged turn: emotion can only move
/// through a turn, and every turn logs a message-anchored row, so a conversation
/// with no logged tail has never moved off this baseline.
pub(crate) fn soul_baseline_runtime_state_in(
    tx: &Transaction<'_>,
    character_id: CharacterId,
) -> Result<CompanionRuntimeState, Error> {
    let details = crate::catalog::character_adapter::load_character_details(tx, character_id)
        .map_err(failure)?
        .ok_or(Error::NotFound)?;
    let config = details
        .character
        .defaults
        .companion_soul
        .unwrap_or_default();
    Ok(lettuce_companions::initial_runtime_state(
        &config.relationship_defaults,
    ))
}

/// The current emotion for a companion conversation from the single source of
/// truth: the active branch tail's logged state, or — before the first logged
/// turn — the freshly recomputed soul baseline. Lets sync/backup read emotion from
/// the log instead of the retired vector/signal cache (plan 5b.3). Relationship +
/// revisions live on their own tables; this only supplies the emotion half.
pub(crate) fn current_runtime_emotion_in(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
) -> Result<CompanionRuntimeState, Error> {
    match read_branch_tail_emotion_in(tx, owner)? {
        Some(tail) => Ok(tail),
        None => soul_baseline_runtime_state_in(tx, owner.character_id),
    }
}

fn put_hash_part(hasher: &mut Hasher, value: &[u8]) {
    hasher.update(&(value.len() as u64).to_le_bytes());
    hasher.update(value);
}

fn state_hash(state: &CompanionRuntimeState) -> [u8; 32] {
    let mut hasher = Hasher::new();
    for value in state.emotional_state.levels.to_array() {
        hasher.update(&value.to_bits().to_le_bytes());
    }
    hasher.update(&(state.emotional_state.fading.len() as u64).to_le_bytes());
    for bucket in &state.emotional_state.fading {
        put_hash_part(&mut hasher, bucket.key().as_bytes());
    }
    hasher.update(&(state.active_signals.len() as u64).to_le_bytes());
    for value in &state.active_signals {
        put_hash_part(&mut hasher, value.as_bytes());
    }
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

pub(crate) fn conversation_has_direct_character_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    character_id: CharacterId,
) -> Result<bool, Error> {
    tx.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM conversations AS conversation
           JOIN conversation_participants AS participant
             ON participant.conversation_id = conversation.id
           WHERE conversation.id = ?1 AND conversation.kind = 'direct'
             AND participant.role = 'character'
             AND participant.source_kind = 'character' AND participant.source_id = ?2
         )",
        params![conversation_id.to_string(), character_id.to_string()],
        |row| row.get::<_, bool>(0),
    )
    .map_err(corrupt)
}

pub(crate) fn create_in(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
    initial: &CompanionRuntimeState,
    now: TimestampMillis,
) -> Result<CompanionStateSnapshot, Error> {
    validate_runtime_state(initial)?;
    let initial_hash = state_hash(initial);
    if !conversation_has_direct_character_in(tx, owner.conversation_id, owner.character_id)? {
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
    tx.execute(
        "INSERT INTO companion_session_states (
           conversation_id, character_id, persona_key, persona_id, initial_hash,
           created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        params![
            owner.conversation_id.to_string(),
            owner.character_id.to_string(),
            key,
            owner.persona_id.map(|id| id.to_string()),
            initial_hash.as_slice(),
            now.get()
        ],
    )
    .map_err(failure)?;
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
    let next_index: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(episode_index), 0) + 1 FROM companion_continuity_episodes
             WHERE character_id = ?1 AND persona_key = ?2",
            params![owner.character_id.to_string(), key],
            |row| row.get(0),
        )
        .map_err(failure)?;
    // Every chat is its own world: none continues an earlier one.
    let previous_conversation_id: Option<String> = None;
    let episode_index = next_index;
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
) -> Result<(), Error> {
    validate_runtime_state(&replacement.state)?;
    get_in(tx, owner)?.ok_or(Error::NotFound)?;
    let key = persona_key(owner);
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
    Ok(())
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
        let memory = crate::conversation::conversation_creator::MemoryBinding::PerConversation;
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
                    owner.conversation_id,
                    now,
                )
                .map_err(|error| {
                    lettuce_conversations::ConversationRepositoryError::Storage {
                        reason: error.to_string(),
                    }
                })?;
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
                let _ = turn_id;
                replace_in(tx, owner, &replacement).map_err(conversation_state_error)?;
                // The state log row is written on every send; it is the sole
                // current-state source and the memory job's work queue (plan 5b.3).
                write_message_effect_in(tx, owner, user_message_id, &effect_seed, now)
                    .map_err(effect_conversation_error)?;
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
                let _ = turn_id;
                replace_in(tx, owner, &replacement).map_err(conversation_state_error)?;
                write_message_effect_in(tx, owner, assistant_message_id, &effect_seed, now)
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
        let (owner, replacement, effect_seed) = prepared.into_parts();
        crate::conversation::conversation_mutations::edit_message_with_hook(
            self,
            command,
            now,
            |tx, message_id| {
                replace_in(tx, owner, &replacement).map_err(conversation_state_error)?;
                write_message_effect_in(tx, owner, message_id, &effect_seed, now)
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
        let (owner, replacement, effect_seed) = prepared.into_parts();
        crate::conversation::conversation_mutations::choose_candidate_with_hook(
            self,
            command,
            now,
            |tx, message_id| {
                replace_in(tx, owner, &replacement).map_err(conversation_state_error)?;
                write_message_effect_in(tx, owner, message_id, &effect_seed, now)
                    .map_err(effect_conversation_error)
            },
        )
        .map_err(CompanionEditRepositoryError::Conversation)
    }
}

impl lettuce_companions::CompanionEffectForgetter for Database {
    fn edit_message_forgetting_effect(
        &self,
        command: &lettuce_conversations::EditMessage,
        now: TimestampMillis,
    ) -> Result<
        lettuce_conversations::EditMessageResult,
        lettuce_conversations::ConversationRepositoryError,
    > {
        crate::conversation::conversation_mutations::edit_message_with_hook(
            self,
            command,
            now,
            |tx, message_id| forget_message_effect_in(tx, command.conversation_id, message_id, now),
        )
    }

    fn choose_candidate_forgetting_effect(
        &self,
        command: &lettuce_conversations::ChooseCandidate,
        now: TimestampMillis,
    ) -> Result<
        lettuce_conversations::ChooseCandidateResult,
        lettuce_conversations::ConversationRepositoryError,
    > {
        crate::conversation::conversation_mutations::choose_candidate_with_hook(
            self,
            command,
            now,
            |tx, message_id| forget_message_effect_in(tx, command.conversation_id, message_id, now),
        )
    }

    fn finalize_generation_forgetting_effect(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: lettuce_types::GenerationAttemptId,
        expected_conversation_revision: lettuce_types::Revision,
        expected_turn_revision: lettuce_types::Revision,
        operation: &lettuce_conversations::OperationToken,
        draft: lettuce_conversations::FinalizationDraft,
        usage_event_id: lettuce_types::UsageEventId,
        now: TimestampMillis,
    ) -> Result<
        lettuce_conversations::GenerationFinalizationResult,
        lettuce_conversations::ConversationRepositoryError,
    > {
        self.finalize_generation_with_hook(
            turn_id,
            attempt_id,
            expected_conversation_revision,
            expected_turn_revision,
            operation,
            draft,
            usage_event_id,
            now,
            |tx, turn_id, message_id| {
                let conversation_id: String = tx
                    .query_row(
                        "SELECT conversation_id FROM conversation_turns WHERE id = ?1",
                        [turn_id.to_string()],
                        |row| row.get(0),
                    )
                    .map_err(|error| conversation_state_error(failure(error)))?;
                let conversation_id = ConversationId::from_str(&conversation_id)
                    .map_err(|error| conversation_state_error(corrupt(error)))?;
                forget_message_effect_in(tx, conversation_id, message_id, now)
            },
        )
    }
}

/// Takes back what a message did to the companions of its chat; only the turn rows go, events and corrections at the message stay.
fn forget_message_effect_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
    now: TimestampMillis,
) -> Result<(), lettuce_conversations::ConversationRepositoryError> {
    if !crate::conversation::conversation_mutations::is_companion_chat_in(tx, conversation_id)? {
        return Ok(());
    }
    let is_group: bool = tx
        .query_row(
            "SELECT kind = 'group' FROM conversations WHERE id = ?1",
            [conversation_id.to_string()],
            |row| row.get(0),
        )
        .map_err(|error| conversation_state_error(failure(error)))?;
    if is_group {
        return super::group_companion_log::forget_group_message_in(
            tx,
            conversation_id,
            message_id,
            now,
        )
        .map_err(|error| conversation_state_error(failure(error)));
    }
    forget_direct_message_in(tx, conversation_id, message_id, now).map_err(conversation_state_error)
}

fn forget_direct_message_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
    now: TimestampMillis,
) -> Result<(), Error> {
    let rows: Vec<(String, Option<String>, String, String)> = {
        let mut statement = tx
            .prepare(
                "SELECT character_id, persona_id, actor, pre_state_json
                   FROM companion_message_effects
                  WHERE conversation_id = ?1 AND message_id = ?2
                    AND source = 'turn' AND counterpart_character_id IS NULL",
            )
            .map_err(failure)?;
        statement
            .query_map(
                params![conversation_id.to_string(), message_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .map_err(failure)?
            .collect::<Result<_, _>>()
            .map_err(failure)?
    };
    tx.execute(
        "DELETE FROM companion_message_effects
          WHERE conversation_id = ?1 AND message_id = ?2
            AND source = 'turn' AND counterpart_character_id IS NULL",
        params![conversation_id.to_string(), message_id.to_string()],
    )
    .map_err(failure)?;
    for (character, persona, actor, pre_state) in rows {
        let owner = CompanionStateOwner {
            conversation_id,
            character_id: character.parse().map_err(corrupt)?,
            persona_id: persona
                .as_deref()
                .map(str::parse)
                .transpose()
                .map_err(corrupt)?,
        };
        // An unreadable state before the message is no reason to keep the row.
        let Ok(pre_state) = serde_json::from_str::<CompanionRuntimeState>(&pre_state) else {
            continue;
        };
        if current_runtime_emotion_in(tx, owner)? == pre_state {
            continue;
        }
        // No row before the message carries this state (a copied or migrated chat starts here), so the message keeps it without an effect.
        let seed = CompanionTurnEffectSeed {
            actor: lettuce_companions::EffectActor::from_db_str(&actor)
                .ok_or_else(|| corrupt(&actor))?,
            pre_state: Some(pre_state.clone()),
            post_state: Some(pre_state),
            ..CompanionTurnEffectSeed::default()
        };
        write_message_effect_in(tx, owner, message_id, &seed, now).map_err(failure)?;
    }
    Ok(())
}

impl CompanionConversationContinuer for Database {
    fn begin_companion_continue(
        &self,
        prepared: PreparedCompanionContinue,
        now: TimestampMillis,
    ) -> Result<lettuce_conversations::ContinueConversationResult, CompanionContinueRepositoryError>
    {
        let command = prepared.into_command();
        // A continue writes no state and no legacy draft; the companion log row for
        // the continuation's reply is written at finalize (plan 5b.3 / step 5).
        crate::conversation::conversation_mutations::begin_continue_with_hook(
            self,
            &command,
            now,
            |_tx, _turn_id| Ok(()),
        )
        .map_err(CompanionContinueRepositoryError::Conversation)
    }
}

pub(crate) fn effect_failure(error: impl std::fmt::Debug) -> CompanionTurnEffectRepositoryError {
    CompanionTurnEffectRepositoryError::Failure {
        reason: format!("{error:?}"),
    }
}

pub(crate) fn effect_corrupt(error: impl std::fmt::Debug) -> CompanionTurnEffectRepositoryError {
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

#[cfg(test)]
fn insert_effect_vector(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    actor: &str,
    kind: &str,
    values: &LegacyEmotionVector,
) -> Result<(), CompanionTurnEffectRepositoryError> {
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

#[cfg(test)]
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

/// Serialises the seed's post-turn checkpoint for `post_state_json`. Only the
/// test-only legacy-draft seeder still writes that column (step 5).
#[cfg(test)]
fn encode_post_state(
    seed: &CompanionTurnEffectSeed,
) -> Result<Option<String>, CompanionTurnEffectRepositoryError> {
    seed.post_state
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(effect_failure)
}

#[cfg(test)]
fn encode_applied_relationship_revision(
    revision: Option<Revision>,
) -> Result<Option<i64>, CompanionTurnEffectRepositoryError> {
    revision
        .map(|revision| i64::try_from(revision.get()).map_err(effect_corrupt))
        .transpose()
}

/// Writes the legacy per-turn effect draft tables. No production path writes them
/// anymore (step 5); the log is the single source of truth. Kept as a test helper
/// that seeds legacy data for the one-time upgrade backfills, which still read it.
#[cfg(test)]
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
    let applied_relationship_revision =
        encode_applied_relationship_revision(applied_relationship_revision)?;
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
    for kind in ["felt", "expressed", "blocked"] {
        insert_effect_vector(tx, conversation_id, turn_id, actor, kind, &[0.0; 10])?;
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

/// Writes a message's log row, replacing the row a swipe or edit of the same message left; a seed without states writes nothing.
pub(crate) fn write_message_effect_in(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
    message_id: MessageId,
    seed: &CompanionTurnEffectSeed,
    now: TimestampMillis,
) -> Result<(), CompanionTurnEffectRepositoryError> {
    let (Some(pre_state), Some(calculated_state)) = (&seed.pre_state, &seed.post_state) else {
        return Ok(());
    };
    seed.validate()?;
    let pre_json = serde_json::to_string(pre_state).map_err(effect_failure)?;
    let calculated_json = serde_json::to_string(calculated_state).map_err(effect_failure)?;
    let draft_json = serde_json::to_string(&CompanionTurnEffectSeed {
        pre_state: None,
        post_state: None,
        ..seed.clone()
    })
    .map_err(effect_failure)?;
    tx.execute(
        "INSERT INTO companion_message_effects (
           conversation_id, character_id, persona_key, persona_id, message_id, actor,
           pre_state_json, draft_json, calculated_state_json, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)
         ON CONFLICT (message_id, character_id, persona_key, source, ordinal) DO UPDATE SET
           conversation_id = excluded.conversation_id,
           persona_id = excluded.persona_id,
           actor = excluded.actor,
           pre_state_json = excluded.pre_state_json,
           draft_json = excluded.draft_json,
           calculated_state_json = excluded.calculated_state_json,
           updated_at = excluded.updated_at",
        params![
            owner.conversation_id.to_string(),
            owner.character_id.to_string(),
            persona_key(owner),
            owner.persona_id.map(|value| value.to_string()),
            message_id.to_string(),
            seed.actor.as_db_str(),
            pre_json,
            draft_json,
            calculated_json,
            now.get()
        ],
    )
    .map_err(effect_failure)?;
    Ok(())
}

/// Copies the log rows of copied messages into the target chat when it is a companion
/// chat of the same character; only rows of the target's persona are taken.
pub(crate) fn copy_message_effects_in(
    tx: &Transaction<'_>,
    source_conversation_id: ConversationId,
    target_conversation_id: ConversationId,
    message_ids: &std::collections::HashMap<MessageId, MessageId>,
) -> Result<(), Error> {
    let target: Option<(String, String, Option<String>)> = tx
        .query_row(
            "SELECT character_id, persona_key, persona_id FROM companion_session_states
             WHERE conversation_id = ?1",
            [target_conversation_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(corrupt)?;
    let Some((character, key, persona)) = target else {
        return Ok(());
    };
    for (old, new) in message_ids {
        tx.execute(
            "INSERT INTO companion_message_effects (
               conversation_id, character_id, persona_key, persona_id, message_id, actor,
               pre_state_json, draft_json, calculated_state_json, created_at, updated_at
             )
             SELECT ?1, character_id, ?2, ?3, ?4, actor, pre_state_json, draft_json,
                    calculated_state_json, created_at, updated_at
               FROM companion_message_effects
              WHERE conversation_id = ?5 AND message_id = ?6 AND character_id = ?7
                AND persona_key = ?2 AND source = 'turn' AND counterpart_character_id IS NULL
                AND EXISTS (SELECT 1 FROM conversations WHERE id = ?5 AND kind = 'direct')
              ORDER BY id DESC LIMIT 1",
            params![
                target_conversation_id.to_string(),
                key,
                persona,
                new.to_string(),
                source_conversation_id.to_string(),
                old.to_string(),
                character
            ],
        )
        .map_err(failure)?;
    }
    Ok(())
}

/// The character of a one-to-one chat enters a group with the state it has at a message; a chat that logged nothing until then brings nothing.
pub(crate) fn carry_direct_state_into_group_in(
    tx: &Transaction<'_>,
    source_conversation_id: ConversationId,
    message_id: MessageId,
    (target_conversation_id, target_branch_id): (
        ConversationId,
        lettuce_types::ConversationBranchId,
    ),
    now: TimestampMillis,
) -> Result<(), Error> {
    let session: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT character_id, persona_id FROM companion_session_states WHERE conversation_id = ?1",
            [source_conversation_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(failure)?;
    let Some((character, persona)) = session else {
        return Ok(());
    };
    let owner = CompanionStateOwner {
        conversation_id: source_conversation_id,
        character_id: character.parse().map_err(corrupt)?,
        persona_id: persona
            .as_deref()
            .map(str::parse)
            .transpose()
            .map_err(corrupt)?,
    };
    let state: Option<String> = tx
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
             )
             SELECT e.calculated_state_json
               FROM walk
               JOIN companion_message_effects e
                 ON e.conversation_id = ?1 AND e.message_id = walk.mid
                AND e.character_id = ?3 AND e.persona_key = ?4
                AND e.source = 'turn' AND e.counterpart_character_id IS NULL
               JOIN conversation_messages v
                 ON v.conversation_id = ?1 AND v.id = e.message_id AND v.visibility <> 'tombstoned'
              ORDER BY walk.depth LIMIT 1",
            params![
                source_conversation_id.to_string(),
                message_id.to_string(),
                owner.character_id.to_string(),
                persona_key(owner)
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(failure)?;
    let Some(state) = state else {
        return Ok(());
    };
    super::group_companion_log::carry_into_group_in(
        tx,
        target_conversation_id,
        target_branch_id,
        owner,
        serde_json::from_str(&state).map_err(corrupt)?,
        now,
    )
    .map_err(failure)
}

/// Whether the active branch end, or a message before it, carries a log row.
pub(crate) fn branch_has_effect_in(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
) -> Result<bool, Error> {
    Ok(read_branch_tail_emotion_in(tx, owner)?.is_some())
}

/// Logs a state that was set outside a turn (chat copy, sync, direct replace) on the branch's newest message; a chat without messages is skipped.
pub(crate) fn seed_tail_effect_in(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
    state: &CompanionRuntimeState,
    now: TimestampMillis,
) -> Result<(), Error> {
    validate_runtime_state(state)?;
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
        .map_err(corrupt)?
        .flatten();
    let Some(message_id) = tail else {
        return Ok(());
    };
    let state_json = serde_json::to_string(state).map_err(corrupt)?;
    let draft_json = serde_json::to_string(&CompanionTurnEffectSeed::default()).map_err(corrupt)?;
    tx.execute(
        "INSERT INTO companion_message_effects (
           conversation_id, character_id, persona_key, persona_id, message_id, actor,
           pre_state_json, draft_json, calculated_state_json, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, 'companion', ?6, ?7, ?6, ?8, ?8)
         ON CONFLICT (message_id, character_id, persona_key, source, ordinal) DO UPDATE SET
           conversation_id = excluded.conversation_id,
           persona_id = excluded.persona_id,
           actor = excluded.actor,
           pre_state_json = excluded.pre_state_json,
           draft_json = excluded.draft_json,
           calculated_state_json = excluded.calculated_state_json,
           updated_at = max(companion_message_effects.updated_at, excluded.updated_at)",
        params![
            owner.conversation_id.to_string(),
            owner.character_id.to_string(),
            persona_key(owner),
            owner.persona_id.map(|value| value.to_string()),
            message_id,
            state_json,
            draft_json,
            now.get()
        ],
    )
    .map_err(failure)?;
    Ok(())
}

/// Promotes a turn's user draft to the legacy `companion_turn_effects` head. No
/// production path calls it anymore (step 5); kept as a test helper that seeds the
/// legacy head the one-time upgrade backfills still read.
#[cfg(test)]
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

pub(crate) fn load_effect(
    connection: &Connection,
    conversation_id: ConversationId,
    assistant_message_id: MessageId,
) -> Result<Option<CompanionTurnEffect>, CompanionTurnEffectRepositoryError> {
    // Log-backed: the memory-job effect is a turn's companion reply. Settlement +
    // status live on the companion message's log row. For a user→assistant exchange
    // the classifier seed and the pre-turn checkpoint come from the user message's
    // row; a continue has no user message, so they come from the companion row's own
    // draft (a continue carries a Companion-actor seed). The stop signal is a
    // tombstoned source message (user or assistant), read from message visibility —
    // this replaces the legacy invalidations table (plan 5b.3, H1).
    let row = connection
        .query_row(
            "SELECT t.id, t.user_message_id,
                    c.created_at, c.updated_at,
                    COALESCE(u.draft_json, c.draft_json),
                    COALESCE(u.pre_state_json, c.pre_state_json),
                    cm.visibility, um.visibility
             FROM conversation_turns t
             JOIN conversations chat
               ON chat.id = t.conversation_id AND chat.kind = 'direct'
             JOIN companion_message_effects c
               ON c.conversation_id = t.conversation_id
              AND c.message_id = ?2 AND c.actor = 'companion'
              AND c.source = 'turn' AND c.counterpart_character_id IS NULL
             LEFT JOIN companion_message_effects u
               ON u.conversation_id = t.conversation_id
              AND u.message_id = t.user_message_id AND u.actor = 'user'
              AND u.source = 'turn' AND u.counterpart_character_id IS NULL
             JOIN conversation_messages cm
               ON cm.conversation_id = t.conversation_id AND cm.id = ?2
             LEFT JOIN conversation_messages um
               ON um.conversation_id = t.conversation_id AND um.id = t.user_message_id
             WHERE t.conversation_id = ?1 AND t.target_message_id = ?2
             ORDER BY t.created_at, t.id LIMIT 1",
            params![
                conversation_id.to_string(),
                assistant_message_id.to_string()
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            },
        )
        .optional()
        .map_err(effect_failure)?;
    let Some((
        turn_id,
        user_message_id,
        created_at,
        updated_at,
        draft_json,
        pre_state_json,
        assistant_visibility,
        user_visibility,
    )) = row
    else {
        return Ok(None);
    };
    let turn_id = GenerationTurnId::from_str(&turn_id).map_err(effect_corrupt)?;
    let user_message_id = user_message_id
        .map(|value| MessageId::from_str(&value))
        .transpose()
        .map_err(effect_corrupt)?;
    let mut seed: CompanionTurnEffectSeed =
        serde_json::from_str(&draft_json).map_err(effect_corrupt)?;
    seed.pre_state = Some(serde_json::from_str(&pre_state_json).map_err(effect_corrupt)?);
    seed.post_state = None;
    // What the memory system made of the message is read from its runs, not from the log.
    let status = if assistant_visibility == "tombstoned"
        || user_visibility.as_deref() == Some("tombstoned")
    {
        CompanionTurnEffectStatus::Invalidated
    } else {
        CompanionTurnEffectStatus::Processing
    };
    let effect = CompanionTurnEffect {
        id: CompanionEffectId::from_uuid(assistant_message_id.as_uuid()),
        conversation_id,
        turn_id,
        user_message_id,
        assistant_message_id,
        status,
        summary: None,
        seed,
        memory_changes: CompanionMemoryChanges::default(),
        source_window: None,
        created_at: TimestampMillis::new(created_at),
        updated_at: TimestampMillis::new(updated_at),
    };
    effect.seed.validate()?;
    if effect.updated_at < effect.created_at {
        return Err(CompanionTurnEffectRepositoryError::Corrupt {
            reason: "a stored effect was updated before it was created".to_owned(),
        });
    }
    if matches!(status, CompanionTurnEffectStatus::Ready) && effect.source_window.is_none() {
        return Err(CompanionTurnEffectRepositoryError::Corrupt {
            reason: "a ready effect has no source window".to_owned(),
        });
    }
    Ok(Some(effect))
}

impl CompanionTurnEffectRepository for Database {
    fn companion_pre_state_for_message(
        &self,
        owner: CompanionStateOwner,
        message_id: MessageId,
    ) -> Result<Option<CompanionRuntimeState>, CompanionTurnEffectRepositoryError> {
        let connection = self.connection().map_err(effect_failure)?;
        let pre_state_json: Option<String> = connection
            .query_row(
                "SELECT pre_state_json FROM companion_message_effects
                  WHERE conversation_id = ?1 AND message_id = ?2
                    AND character_id = ?3 AND persona_key = ?4
                    AND source = 'turn' AND counterpart_character_id IS NULL",
                params![
                    owner.conversation_id.to_string(),
                    message_id.to_string(),
                    owner.character_id.to_string(),
                    persona_key(owner)
                ],
                |row| row.get(0),
            )
            .optional()
            .map_err(effect_failure)?;
        decode_pre_state(pre_state_json)
    }

    fn sheet_for_message(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
    ) -> Result<Option<lettuce_companions::CompanionMessageSheet>, CompanionTurnEffectRepositoryError>
    {
        let connection = self.connection().map_err(effect_failure)?;
        let row: Option<(String, String, Option<String>, Option<String>)> = connection
            .query_row(
                "SELECT m.visibility, e.draft_json, e.pre_state_json, e.calculated_state_json
                   FROM companion_message_effects e
                   JOIN conversations chat
                     ON chat.id = e.conversation_id AND chat.kind = 'direct'
                   JOIN conversation_messages m
                     ON m.conversation_id = e.conversation_id AND m.id = e.message_id
                   LEFT JOIN companion_session_states s
                     ON s.conversation_id = e.conversation_id
                    AND s.character_id = e.character_id
                    AND COALESCE(s.persona_id, '__default__') = e.persona_key
                  WHERE e.conversation_id = ?1 AND e.message_id = ?2
                    AND e.source = 'turn' AND e.counterpart_character_id IS NULL
                  ORDER BY s.conversation_id IS NOT NULL DESC, e.id DESC LIMIT 1",
                params![conversation_id.to_string(), message_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(effect_failure)?;
        let Some((visibility, draft, before, after)) = row else {
            return Ok(None);
        };
        let state = |json: Option<String>| {
            json.and_then(|json| serde_json::from_str::<CompanionRuntimeState>(&json).ok())
        };
        let (fired, paused, levels, relationship) = match (state(before), state(after)) {
            (Some(before), Some(after)) => (
                lettuce_companions::fired_between(&before, &after),
                before == after,
                Some(after.emotional_state.levels),
                Some(after.relationship_state),
            ),
            _ => (Vec::new(), false, None, None),
        };
        let seed: CompanionTurnEffectSeed = serde_json::from_str(&draft).map_err(effect_corrupt)?;
        Ok(Some(lettuce_companions::CompanionMessageSheet {
            fired,
            paused,
            levels,
            relationship,
            relationship_delta: seed.relationship_delta,
            emotion_delta: seed.emotion_delta,
            signal_changes: seed.signal_changes,
            invalidated: visibility == "tombstoned",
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

    fn memory_progress_for_message(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
        branch_id: lettuce_types::ConversationBranchId,
    ) -> Result<
        lettuce_companions::CompanionMessageMemoryProgress,
        CompanionTurnEffectRepositoryError,
    > {
        let connection = self.connection().map_err(effect_failure)?;
        let conversation = conversation_id.to_string();
        let message = message_id.to_string();
        let dialogue_index: i64 = connection
            .query_row(
                "WITH RECURSIVE walk(mid, depth) AS (
                     SELECT parent_message_id, 0 FROM conversation_messages
                      WHERE conversation_id = ?1 AND id = ?2
                     UNION ALL
                     SELECT m.parent_message_id, walk.depth + 1
                       FROM walk
                       JOIN conversation_messages m
                         ON m.conversation_id = ?1 AND m.id = walk.mid
                      WHERE walk.depth <
                            (SELECT COUNT(*) FROM conversation_messages WHERE conversation_id = ?1)
                 )
                 SELECT COUNT(*) FROM walk
                   JOIN conversation_messages m ON m.conversation_id = ?1 AND m.id = walk.mid
                  WHERE m.visibility = 'visible' AND m.role IN ('user', 'assistant')",
                params![conversation, message],
                |row| row.get(0),
            )
            .map_err(effect_failure)?;
        let attempts = "FROM dynamic_memory_run_attempts attempt
                        JOIN dynamic_memory_runs run ON run.id = attempt.run_id
                        JOIN dynamic_memory_run_source_messages source ON source.run_id = run.id
                       WHERE run.conversation_id = ?1 AND source.message_id = ?2";
        let latest: Option<String> = connection
            .query_row(
                &format!(
                    "SELECT attempt.status {attempts} AND run.branch_id = ?3
                      ORDER BY attempt.created_at DESC, attempt.ordinal DESC LIMIT 1"
                ),
                params![conversation, message, branch_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(effect_failure)?;
        let succeeded: Option<String> = connection
            .query_row(
                &format!(
                    "SELECT run.id {attempts} AND attempt.status = 'succeeded'
                      ORDER BY attempt.created_at DESC, attempt.ordinal DESC LIMIT 1"
                ),
                params![conversation, message],
                |row| row.get(0),
            )
            .optional()
            .map_err(effect_failure)?;
        Ok(lettuce_companions::CompanionMessageMemoryProgress {
            dialogue_index: u64::try_from(dialogue_index).map_err(effect_corrupt)?,
            latest_attempt_failed: latest.as_deref() == Some("failed"),
            succeeded_run_id: succeeded
                .map(|id| id.parse().map_err(effect_corrupt))
                .transpose()?,
        })
    }

    fn get_for_message(
        &self,
        conversation_id: ConversationId,
        assistant_message_id: MessageId,
    ) -> Result<Option<CompanionTurnEffect>, CompanionTurnEffectRepositoryError> {
        let connection = self.connection().map_err(effect_failure)?;
        load_effect(&connection, conversation_id, assistant_message_id)
    }
}

#[cfg(test)]
mod tests {
    use lettuce_companions::{
        CompanionStateOwner, CompanionStateRepository, CompanionStateRepositoryError,
        RelationshipDefaults, initial_runtime_state,
    };
    use lettuce_types::{
        CharacterId, ConversationBranchId, ConversationId, PersonaId, TimestampMillis,
    };
    use rusqlite::{TransactionBehavior, params};

    use crate::Database;

    /// Inserts a real, loadable companion character under the given id. `get_in`
    /// recomputes the soul baseline via `load_character_details` when a conversation
    /// has no effect row yet, so the character must decode — a stub storage no
    /// longer suffices.
    fn insert_character(database: &Database, character_id: CharacterId) {
        use lettuce_characters::{
            Character, CharacterDefaults, CharacterMedia, CharacterPresentationV1,
            CharacterProfile, CharacterProvenance, CharacterRepository, CreateCharacterPlan,
            InteractionMode, MemoryPolicy,
        };
        let profile = CharacterProfile {
            name: "Companion".into(),
            nickname: None,
            description: None,
            definition: None,
            design_description: None,
            scenario: None,
        };
        let defaults = CharacterDefaults {
            interaction_mode: InteractionMode::Companion,
            memory_policy: MemoryPolicy::Dynamic,
            model_profile_id: None,
            default_scene_id: None,
            default_starter_id: None,
            direct_prompt_id: None,
            group_roleplay_prompt_id: None,
            voice: None,
            voice_autoplay: false,
            companion_soul: Some(lettuce_companions::CompanionSoulConfig::default()),
            time_awareness: false,
        };
        let character = Character::new(
            character_id,
            profile,
            CharacterProvenance::default(),
            defaults,
            CharacterPresentationV1::default(),
            None,
            CharacterMedia::default(),
            TimestampMillis::new(1),
        )
        .expect("valid character");
        CharacterRepository::create(
            database,
            CreateCharacterPlan {
                character,
                scenes: Vec::new(),
                variants: Vec::new(),
                starters: Vec::new(),
            },
        )
        .expect("create character");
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
        relationship_closeness: f64,
        relationship_trust: f64,
    ) -> lettuce_companions::CompanionRuntimeState {
        initial_runtime_state(&RelationshipDefaults {
            closeness: relationship_closeness,
            trust: relationship_trust,
            ..RelationshipDefaults::default()
        })
    }

    /// The feelings every chat of an older version starts from after its upgrade.
    fn resting() -> lettuce_companions::FeelingLevels {
        lettuce_companions::FeelingLevels::default()
    }

    /// Writes the per-conversation emotion vector/signal cache the pre-upgrade
    /// code kept alongside the session row, so a backfill test can stand in for
    /// an upgrading install whose authoritative tail the reconcile reads back.
    fn seed_legacy_session_cache(
        database: &Database,
        conversation_id: ConversationId,
        state: &lettuce_companions::CompanionRuntimeState,
    ) {
        let mut connection = database.connection().expect("connection");
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("cache tx");
        let mut felt = [0.0; 10];
        felt[0] = 0.8;
        super::replace_vectors(&tx, conversation_id, &felt).expect("seed vectors");
        super::replace_signals(&tx, conversation_id, &state.active_signals).expect("seed signals");
        tx.commit().expect("commit cache");
    }

    /// Every chat is its own world: a new one starts from its companion's baseline, whatever another chat holds.
    #[test]
    fn a_new_chat_starts_from_the_baseline_of_its_companion() {
        let database = Database::open_in_memory().expect("open database");
        let character_id = CharacterId::new();
        let persona = PersonaId::new();
        let first_id = ConversationId::new();
        let second_id = ConversationId::new();
        insert_character(&database, character_id);
        for id in [first_id, second_id] {
            insert_conversation(&database, id, character_id);
        }
        let first = database
            .create(
                owner(first_id, character_id, Some(persona)),
                initial(0.2, 0.8),
                TimestampMillis::new(10),
            )
            .expect("create first state");
        assert_eq!(
            database.create(
                owner(first_id, character_id, Some(persona)),
                initial(0.2, 0.8),
                TimestampMillis::new(10),
            ),
            Ok(first.clone())
        );
        assert_eq!(
            database.create(
                owner(first_id, character_id, Some(persona)),
                initial(0.3, 0.8),
                TimestampMillis::new(10),
            ),
            Err(CompanionStateRepositoryError::AlreadyExists)
        );
        let second = database
            .create(
                owner(second_id, character_id, Some(persona)),
                initial(0.9, 0.1),
                TimestampMillis::new(20),
            )
            .expect("create second state");
        let baseline = {
            let mut connection = database.connection().expect("connection");
            let tx = connection.transaction().expect("tx");
            super::soul_baseline_runtime_state_in(&tx, character_id).expect("baseline")
        };
        assert_eq!(first.state, baseline);
        assert_eq!(second.state, baseline);
    }

    /// Migration 0067 hands a chat the shared relationship, Soul and pool memory it had, once.
    #[test]
    fn migration_0067_gives_each_chat_the_shared_state_it_had() {
        use lettuce_companions::SoulOwner;
        use lettuce_types::{MemorySpaceId, MessageId, MessageRevisionId};

        let database = Database::open_in_memory_before_migration(73).expect("open database");
        let character_id = CharacterId::new();
        let chat = ConversationId::new();
        let empty = ConversationId::new();
        insert_character(&database, character_id);
        for id in [chat, empty] {
            insert_conversation(&database, id, character_id);
            database
                .create(
                    owner(id, character_id, None),
                    initial(0.2, 0.1),
                    TimestampMillis::new(10),
                )
                .expect("create state");
        }
        let branch_id = active_branch(&database, chat);
        insert_anchor_message(
            &database,
            chat,
            &branch_id,
            MessageId::new(),
            MessageRevisionId::new(),
            1,
            None,
            "system",
            None,
        );
        let own = MemorySpaceId::new();
        let pool = MemorySpaceId::new();
        let mut connection = database.connection().expect("connection");
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("tx");
        // The schema as it was before migration 0068, with the shared state of an older install.
        tx.execute_batch(
            "ALTER TABLE companion_session_states ADD COLUMN private_relationship INTEGER NOT NULL DEFAULT 0;
             CREATE TABLE companion_conversation_relationship_states (
                 conversation_id TEXT, persona_key TEXT, closeness REAL, trust REAL, affection REAL,
                 tension REAL, stability REAL, interaction_count INTEGER, last_interaction_at INTEGER);
             CREATE TABLE companion_relationship_states (
                 character_id TEXT, persona_key TEXT, persona_id TEXT, closeness REAL, trust REAL,
                 affection REAL, tension REAL, stability REAL, interaction_count INTEGER,
                 last_interaction_at INTEGER, revision INTEGER, created_at INTEGER, updated_at INTEGER);",
        )
        .expect("older schema");
        tx.execute(
            "INSERT INTO companion_relationship_states (character_id, persona_key, persona_id, closeness, trust, affection, tension, stability, interaction_count, last_interaction_at, revision, created_at, updated_at)
             VALUES (?1, '__default__', NULL, 0.3, 0.7, 0.2, 0.1, 0.5, 4, 5, 1, 1, 5)",
            [character_id.to_string()],
        )
        .expect("shared relationship");
        // An older install created the character's shared Soul with the companion.
        tx.execute(
            "INSERT OR IGNORE INTO companion_soul_states (character_id, scope, revision, created_at, updated_at) VALUES (?1, '', 1, 1, 1)",
            [character_id.to_string()],
        )
        .expect("shared soul");
        tx.execute(
            "INSERT INTO companion_soul_facts (character_id, scope, id, ordinal, category, value, kind, policy, slot, confidence, evidence_count, weight, valid_from, locked, created_at)
             VALUES (?1, '', 'grown', 99, 'traits', 'Learned to juggle', 'add', 'current', 'juggling', 0.5, 1, 0.5, 1, 0, 1)",
            [character_id.to_string()],
        )
        .expect("grown fact");
        // A Soul of its own left from an earlier unshared period, not the one the chat was using.
        tx.execute(
            "INSERT INTO companion_soul_states (character_id, scope, revision, created_at, updated_at) VALUES (?1, ?2, 1, 1, 1)",
            params![character_id.to_string(), empty.to_string()],
        )
        .expect("stale soul");
        tx.execute(
            "INSERT INTO companion_soul_facts (character_id, scope, id, ordinal, category, value, kind, policy, slot, confidence, evidence_count, weight, valid_from, locked, created_at)
             VALUES (?1, ?2, 'stale', 98, 'traits', 'Used to whistle', 'add', 'current', 'whistling', 0.5, 1, 0.5, 1, 0, 1)",
            params![character_id.to_string(), empty.to_string()],
        )
        .expect("stale fact");
        for space in [own, pool] {
            tx.execute(
                "INSERT INTO memory_spaces (id, revision) VALUES (?1, 1)",
                [space.to_string()],
            )
            .expect("space");
        }
        tx.execute(
            "INSERT INTO conversation_memory_spaces (conversation_id, branch_id, space_id, pooled) VALUES (?1, ?2, ?3, 0)",
            params![chat.to_string(), branch_id, own.to_string()],
        )
        .expect("own binding");
        tx.execute(
            "INSERT INTO companion_memory_pools (character_id, space_id) VALUES (?1, ?2)",
            params![character_id.to_string(), pool.to_string()],
        )
        .expect("pool");
        tx.execute(
            "INSERT INTO conversation_memory_spaces (conversation_id, branch_id, space_id, pooled) VALUES (?1, ?2, ?3, 1)",
            params![chat.to_string(), branch_id, pool.to_string()],
        )
        .expect("pool binding");
        tx.execute(
            "INSERT INTO memory_items (space_id, id, short_id, ordinal, origin, text, supersedes_json, is_cold, is_pinned, importance, persistence_importance, prompt_importance, volatility, access_count, created_at, last_accessed_at)
             VALUES (?1, ?2, 7, 0, 'model', 'Likes green tea', '[]', 0, 0, 5000, 5000, 5000, 0, 0, 1, 1)",
            params![pool.to_string(), lettuce_types::MemoryId::new().to_string()],
        )
        .expect("pool item");

        crate::companion_chat_state_migration::run(&tx).expect("migration");
        crate::companion_chat_state_migration::run(&tx).expect("a second run changes nothing");

        let logged = super::get_in(&tx, owner(chat, character_id, None))
            .expect("read chat")
            .expect("state");
        assert_eq!(logged.state.relationship_state.trust, 0.7);
        assert_eq!(logged.state.relationship_state.interaction_count, 4);
        let baseline = super::soul_baseline_runtime_state_in(&tx, character_id).expect("baseline");
        let untouched = super::get_in(&tx, owner(empty, character_id, None))
            .expect("read empty chat")
            .expect("state");
        assert_eq!(untouched.state, baseline);
        let rows: i64 = tx
            .query_row(
                "SELECT count(*) FROM companion_message_effects",
                [],
                |row| row.get(0),
            )
            .expect("rows");
        assert_eq!(rows, 1);
        for id in [chat, empty] {
            let soul = crate::companion::soul_adapter::get_in(
                &tx,
                SoulOwner {
                    character_id,
                    conversation_id: id,
                },
            )
            .expect("read soul")
            .expect("chat soul");
            assert!(
                soul.facts
                    .iter()
                    .any(|fact| fact.value == "Learned to juggle")
            );
            assert!(
                soul.facts
                    .iter()
                    .all(|fact| fact.value != "Used to whistle")
            );
        }
        // Two devices that migrate the same chat must arrive at the same memory id.
        let (pool_item, copy): (String, String) = tx
            .query_row(
                "SELECT (SELECT id FROM memory_items WHERE space_id = ?1),
                        (SELECT id FROM memory_items WHERE space_id = ?2)",
                params![pool.to_string(), own.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("ids");
        let name = format!("lettuce/chat-owned-memory/{chat}/{branch_id}/{pool_item}");
        assert_eq!(
            copy,
            uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, name.as_bytes()).to_string()
        );
        let copied: Vec<(String, i64)> = tx
            .prepare("SELECT text, short_id FROM memory_items WHERE space_id = ?1")
            .expect("statement")
            .query_map([own.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("items")
            .collect::<Result<_, _>>()
            .expect("rows");
        assert_eq!(copied, vec![("Likes green tea".to_owned(), 7)]);
        let pooled: i64 = tx
            .query_row(
                "SELECT count(*) FROM memory_items WHERE space_id = ?1",
                [pool.to_string()],
                |row| row.get(0),
            )
            .expect("pool items");
        assert_eq!(pooled, 1);
    }

    /// Migration 0067 reads the former sharing switches from the stored settings: only a stated `false` keeps a chat from its share.
    #[test]
    fn migration_0067_follows_the_stored_sharing_switches() {
        use lettuce_types::{MemorySpaceId, MessageId, MessageRevisionId};

        for (stored, soul_shared, memory_shared) in [
            (None, true, true),
            (
                Some(r#""shareMemoryAcrossChats":true,"shareSoulGrowthAcrossChats":true"#),
                true,
                true,
            ),
            (Some(r#""shareMemoryAcrossChats":false"#), true, false),
            (Some(r#""shareSoulGrowthAcrossChats":false"#), false, true),
            (
                Some(r#""shareMemoryAcrossChats":false,"shareSoulGrowthAcrossChats":false"#),
                false,
                false,
            ),
            // Settings that cannot be read shared like the default.
            (
                Some(
                    r#""notAField":1,"shareMemoryAcrossChats":false,"shareSoulGrowthAcrossChats":false"#,
                ),
                true,
                true,
            ),
        ] {
            let database = Database::open_in_memory_before_migration(73).expect("open database");
            let character_id = CharacterId::new();
            let chat = ConversationId::new();
            insert_character(&database, character_id);
            insert_conversation(&database, chat, character_id);
            database
                .create(
                    owner(chat, character_id, None),
                    initial(0.2, 0.1),
                    TimestampMillis::new(10),
                )
                .expect("create state");
            let branch_id = active_branch(&database, chat);
            insert_anchor_message(
                &database,
                chat,
                &branch_id,
                MessageId::new(),
                MessageRevisionId::new(),
                1,
                None,
                "system",
                None,
            );
            let (own, pool) = (MemorySpaceId::new(), MemorySpaceId::new());
            let mut connection = database.connection().expect("connection");
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("tx");
            tx.execute_batch(
                "ALTER TABLE companion_session_states ADD COLUMN private_relationship INTEGER NOT NULL DEFAULT 0;
                 CREATE TABLE companion_conversation_relationship_states (
                     conversation_id TEXT, persona_key TEXT, closeness REAL, trust REAL, affection REAL,
                     tension REAL, stability REAL, interaction_count INTEGER, last_interaction_at INTEGER);
                 CREATE TABLE companion_relationship_states (
                     character_id TEXT, persona_key TEXT, persona_id TEXT, closeness REAL, trust REAL,
                     affection REAL, tension REAL, stability REAL, interaction_count INTEGER,
                     last_interaction_at INTEGER, revision INTEGER, created_at INTEGER, updated_at INTEGER);
                 DELETE FROM companion_soul_facts;
                 DELETE FROM companion_soul_states WHERE scope <> '';",
            )
            .expect("older schema without a Soul of the chat");
            if let Some(stored) = stored {
                crate::companion_chat_state_migration::write_stored_soul_keys(
                    &tx,
                    &character_id.to_string(),
                    stored,
                );
            }
            // An older install created the character's shared Soul with the companion.
            tx.execute(
                "INSERT OR IGNORE INTO companion_soul_states (character_id, scope, revision, created_at, updated_at) VALUES (?1, '', 1, 1, 1)",
                [character_id.to_string()],
            )
            .expect("shared soul");
            tx.execute(
                "INSERT INTO companion_soul_facts (character_id, scope, id, ordinal, category, value, kind, policy, slot, confidence, evidence_count, weight, valid_from, locked, created_at)
                 VALUES (?1, '', 'grown', 99, 'traits', 'Learned to juggle', 'add', 'current', 'juggling', 0.5, 1, 0.5, 1, 0, 1)",
                [character_id.to_string()],
            )
            .expect("grown fact");
            for space in [own, pool] {
                tx.execute(
                    "INSERT INTO memory_spaces (id, revision) VALUES (?1, 1)",
                    [space.to_string()],
                )
                .expect("space");
            }
            tx.execute(
                "INSERT INTO conversation_memory_spaces (conversation_id, branch_id, space_id, pooled) VALUES (?1, ?2, ?3, 0)",
                params![chat.to_string(), branch_id, own.to_string()],
            )
            .expect("own binding");
            tx.execute(
                "INSERT INTO companion_memory_pools (character_id, space_id) VALUES (?1, ?2)",
                params![character_id.to_string(), pool.to_string()],
            )
            .expect("pool");
            tx.execute(
                "INSERT INTO conversation_memory_spaces (conversation_id, branch_id, space_id, pooled) VALUES (?1, ?2, ?3, 1)",
                params![chat.to_string(), branch_id, pool.to_string()],
            )
            .expect("pool binding");
            tx.execute(
                "INSERT INTO memory_items (space_id, id, short_id, ordinal, origin, text, supersedes_json, is_cold, is_pinned, importance, persistence_importance, prompt_importance, volatility, access_count, created_at, last_accessed_at)
                 VALUES (?1, ?2, 7, 0, 'model', 'Likes green tea', '[]', 0, 0, 5000, 5000, 5000, 0, 0, 1, 1)",
                params![pool.to_string(), lettuce_types::MemoryId::new().to_string()],
            )
            .expect("pool item");

            crate::companion_chat_state_migration::run(&tx).expect("migration");

            let grown: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM companion_soul_facts WHERE character_id = ?1 AND scope = ?2 AND id = 'grown')",
                    params![character_id.to_string(), chat.to_string()],
                    |row| row.get(0),
                )
                .expect("chat soul");
            assert_eq!(grown, soul_shared, "{stored:?}");
            let copied: i64 = tx
                .query_row(
                    "SELECT count(*) FROM memory_items WHERE space_id = ?1",
                    [own.to_string()],
                    |row| row.get(0),
                )
                .expect("own items");
            assert_eq!(copied == 1, memory_shared, "{stored:?}");
        }
    }

    /// Migration 0067 pins the shared relationship on every branch of a chat, on its newest visible message.
    #[test]
    fn migration_0067_pins_the_relationship_on_every_branch() {
        use lettuce_types::{MessageId, MessageRevisionId};

        let database = Database::open_in_memory_before_migration(73).expect("open database");
        let character_id = CharacterId::new();
        let chat = ConversationId::new();
        insert_character(&database, character_id);
        insert_conversation(&database, chat, character_id);
        database
            .create(
                owner(chat, character_id, None),
                initial(0.2, 0.1),
                TimestampMillis::new(10),
            )
            .expect("create state");
        let active = active_branch(&database, chat);
        let forked = ConversationBranchId::new().to_string();
        let rewound = ConversationBranchId::new().to_string();
        let [
            root,
            active_tail,
            forked_tail,
            rewound_visible,
            rewound_deleted,
        ] = [(); 5].map(|()| MessageId::new());
        let message = |branch: &str, id: MessageId, ordinal: i64, parent: Option<MessageId>| {
            insert_anchor_message(
                &database,
                chat,
                branch,
                id,
                MessageRevisionId::new(),
                ordinal,
                parent,
                "system",
                None,
            );
        };
        message(&active, root, 1, None);
        message(&active, active_tail, 2, Some(root));
        for branch in [&forked, &rewound] {
            database
                .connection()
                .expect("connection")
                .execute(
                    "INSERT INTO conversation_branches (
                       conversation_id, id, parent_branch_id, fork_message_id, status, revision,
                       created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, 'active', 1, 1, 1)",
                    params![chat.to_string(), branch, active, root.to_string()],
                )
                .expect("forked branch");
        }
        message(&forked, forked_tail, 3, Some(root));
        message(&rewound, rewound_visible, 4, Some(root));
        message(&rewound, rewound_deleted, 5, Some(rewound_visible));
        let mut connection = database.connection().expect("connection");
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("tx");
        tx.execute(
            "UPDATE conversation_messages SET visibility = 'tombstoned' WHERE id = ?1",
            [rewound_deleted.to_string()],
        )
        .expect("tombstone the newest message");
        tx.execute_batch(
            "ALTER TABLE companion_session_states ADD COLUMN private_relationship INTEGER NOT NULL DEFAULT 0;
             CREATE TABLE companion_conversation_relationship_states (
                 conversation_id TEXT, persona_key TEXT, closeness REAL, trust REAL, affection REAL,
                 tension REAL, stability REAL, interaction_count INTEGER, last_interaction_at INTEGER);
             CREATE TABLE companion_relationship_states (
                 character_id TEXT, persona_key TEXT, persona_id TEXT, closeness REAL, trust REAL,
                 affection REAL, tension REAL, stability REAL, interaction_count INTEGER,
                 last_interaction_at INTEGER, revision INTEGER, created_at INTEGER, updated_at INTEGER);",
        )
        .expect("older schema");
        tx.execute(
            "INSERT INTO companion_relationship_states (character_id, persona_key, persona_id, closeness, trust, affection, tension, stability, interaction_count, last_interaction_at, revision, created_at, updated_at)
             VALUES (?1, '__default__', NULL, 0.3, 0.7, 0.2, 0.1, 0.5, 4, 5, 1, 1, 5)",
            [character_id.to_string()],
        )
        .expect("shared relationship");

        crate::companion_chat_state_migration::run(&tx).expect("migration");

        let mut pinned: Vec<(String, f64)> = tx
            .prepare(
                "SELECT message_id, json_extract(calculated_state_json, '$.relationship_state.trust')
                   FROM companion_message_effects WHERE conversation_id = ?1",
            )
            .expect("statement")
            .query_map([chat.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("log rows");
        pinned.sort_by(|left, right| left.0.cmp(&right.0));
        let mut expected = [active_tail, forked_tail, rewound_visible]
            .map(|id| (id.to_string(), 0.7))
            .to_vec();
        expected.sort_by(|left, right| left.0.cmp(&right.0));
        assert_eq!(pinned, expected);
    }

    /// A persona switched mid-chat starts from the baseline; switching back returns to the rows it left.
    #[test]
    fn a_persona_switched_mid_chat_ignores_the_other_personas_log_rows() {
        use lettuce_companions::{
            CompanionEmotionDelta, CompanionSignalChanges, CompanionTurnEffectSeed, EffectActor,
            RelationshipDelta,
        };
        use lettuce_types::{MessageId, MessageRevisionId};

        let database = Database::open_in_memory().expect("open database");
        let character_id = CharacterId::new();
        let persona_a = PersonaId::new();
        let persona_b = PersonaId::new();
        let chat = ConversationId::new();
        insert_character(&database, character_id);
        insert_conversation(&database, chat, character_id);
        let as_a = owner(chat, character_id, Some(persona_a));
        let as_b = owner(chat, character_id, Some(persona_b));
        let start = initial(0.2, 0.1);
        database
            .create(as_a, start.clone(), TimestampMillis::new(10))
            .expect("create chat state");
        let branch_id = active_branch(&database, chat);
        let message_id = MessageId::new();
        insert_anchor_message(
            &database,
            chat,
            &branch_id,
            message_id,
            MessageRevisionId::new(),
            1,
            None,
            "system",
            None,
        );
        let mut after = start.clone();
        after.relationship_state.trust = 0.6;
        after.emotional_state.levels.warmth = 90.0;
        let seed = CompanionTurnEffectSeed {
            relationship_delta: RelationshipDelta {
                closeness: 0.0,
                trust: 0.5,
                affection: 0.0,
                tension: 0.0,
                stability: 0.0,
            },
            emotion_delta: CompanionEmotionDelta::default(),
            signal_changes: CompanionSignalChanges::default(),
            actor: EffectActor::Companion,
            pre_state: Some(start.clone()),
            post_state: Some(after.clone()),
        };
        let baseline = {
            let mut connection = database.connection().expect("connection");
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("tx");
            super::write_message_effect_in(&tx, as_a, message_id, &seed, TimestampMillis::new(20))
                .expect("row under persona A");
            let baseline =
                super::soul_baseline_runtime_state_in(&tx, character_id).expect("baseline");
            tx.commit().expect("commit");
            baseline
        };

        let read_b = database.get(as_b).expect("read as B").expect("state").state;
        assert_eq!(
            read_b.emotional_state.levels,
            baseline.emotional_state.levels
        );
        assert_ne!(read_b.relationship_state.trust, 0.6);
        let read_a = database.get(as_a).expect("read as A").expect("state").state;
        assert_eq!(read_a.emotional_state.levels.warmth, 90.0);
        assert_eq!(read_a.relationship_state.trust, 0.6);
    }

    /// Sync carries a message's log rows with the message: they load per message, replace in place and mark the chat changed.
    #[test]
    fn sync_carries_the_log_rows_of_a_message_with_the_message() {
        use crate::sync::companion_sync_adapter::{load_message_effects, replace_message_effects};
        use lettuce_companions::{CompanionTurnEffectSeed, EffectActor};
        use lettuce_types::{MessageId, MessageRevisionId};

        let database = Database::open_in_memory().expect("open database");
        let character_id = CharacterId::new();
        let chat = ConversationId::new();
        insert_character(&database, character_id);
        insert_conversation(&database, chat, character_id);
        let owner = owner(chat, character_id, None);
        let start = initial(0.2, 0.1);
        database
            .create(owner, start.clone(), TimestampMillis::new(10))
            .expect("create chat state");
        let branch_id = active_branch(&database, chat);
        let message_id = MessageId::new();
        insert_anchor_message(
            &database,
            chat,
            &branch_id,
            message_id,
            MessageRevisionId::new(),
            1,
            None,
            "system",
            None,
        );
        let mut after = start.clone();
        after.relationship_state.trust = 0.6;
        let seed = CompanionTurnEffectSeed {
            actor: EffectActor::Companion,
            pre_state: Some(start.clone()),
            post_state: Some(after.clone()),
            ..CompanionTurnEffectSeed::default()
        };
        let mut connection = database.connection().expect("connection");
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("tx");
        let marks = |tx: &rusqlite::Transaction<'_>| -> i64 {
            tx.query_row(
                "SELECT changed FROM sync_conversation_marks WHERE conversation_id = ?1",
                [chat.to_string()],
                |row| row.get(0),
            )
            .expect("mark")
        };
        let before = marks(&tx);
        super::write_message_effect_in(&tx, owner, message_id, &seed, TimestampMillis::new(20))
            .expect("log row");
        assert!(
            marks(&tx) > before,
            "a log change marks the chat for the next sync scan"
        );

        let sent = load_message_effects(&tx, chat, message_id).expect("load");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].calculated_state.relationship_state.trust, 0.6);

        replace_message_effects(&tx, chat, message_id, &[]).expect("an empty set clears the rows");
        assert!(
            load_message_effects(&tx, chat, message_id)
                .expect("load")
                .is_empty()
        );
        replace_message_effects(&tx, chat, message_id, &sent).expect("apply");
        replace_message_effects(&tx, chat, message_id, &sent).expect("applying twice is harmless");
        assert_eq!(
            load_message_effects(&tx, chat, message_id).expect("load"),
            sent
        );
        assert_eq!(
            super::get_in(&tx, owner)
                .expect("read")
                .expect("state")
                .state
                .relationship_state
                .trust,
            0.6
        );
    }

    /// Minimal message to anchor a log row (or a legacy turn) to. A `system` role
    /// needs no author; a `user`/`assistant` role must pass an author participant
    /// of the matching role. Callers pass the ids they generated.
    #[allow(clippy::too_many_arguments)]
    fn insert_anchor_message(
        database: &Database,
        conversation_id: ConversationId,
        branch_id: &str,
        message_id: lettuce_types::MessageId,
        revision_id: lettuce_types::MessageRevisionId,
        ordinal: i64,
        parent: Option<lettuce_types::MessageId>,
        role: &str,
        author: Option<String>,
    ) {
        let mut connection = database.connection().expect("connection");
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("message transaction");
        tx.execute(
            "INSERT INTO conversation_message_revisions
               (conversation_id, id, message_id, branch_id, sequence, parts_json, authored_at)
             VALUES (?1, ?2, ?3, ?4, 1, '{\"format_version\":1,\"value\":null}', 1)",
            params![
                conversation_id.to_string(),
                revision_id.to_string(),
                message_id.to_string(),
                branch_id
            ],
        )
        .expect("revision");
        tx.execute(
            "INSERT INTO conversation_messages
               (conversation_id, id, branch_id, parent_message_id, author_participant_id, role,
                timeline_ordinal, logical_time, effective_time, visibility, pinned, scene_edited,
                active_revision_id, revision, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?7, 'visible', 0, 0, ?8, 1, 1, 1)",
            params![
                conversation_id.to_string(),
                message_id.to_string(),
                branch_id,
                parent.map(|value| value.to_string()),
                author,
                role,
                ordinal,
                revision_id.to_string()
            ],
        )
        .expect("message");
        tx.commit().expect("commit message");
    }

    /// Creates a valid companion character through the real repository, so the
    /// backfill's `load_character_details` (which decodes the stored profile and
    /// defaults) succeeds — unlike the bare-JSON `insert_character`.
    fn insert_companion_character(database: &Database) -> CharacterId {
        let id = CharacterId::new();
        insert_character(database, id);
        id
    }

    /// Adds a `user`-role participant so a `user`-role message can be authored.
    fn insert_user_participant(
        database: &Database,
        conversation_id: ConversationId,
    ) -> lettuce_types::ConversationParticipantId {
        let participant = lettuce_types::ConversationParticipantId::new();
        let connection = database.connection().expect("connection");
        connection
            .execute(
                "INSERT INTO conversation_participants
                   (conversation_id, id, role, ordinal, source_kind, source_id, enabled, muted,
                    display_name, model_selection_json, revision, created_at, updated_at)
                 VALUES (?1, ?2, 'user', 1, 'user', NULL, 1, 0, 'User',
                         '{\"format_version\":1,\"value\":null}', 1, 1, 1)",
                params![conversation_id.to_string(), participant.to_string()],
            )
            .expect("user participant");
        participant
    }

    fn active_branch(database: &Database, conversation_id: ConversationId) -> String {
        let connection = database.connection().expect("connection");
        connection
            .query_row(
                "SELECT active_branch_id FROM conversations WHERE id = ?1",
                [conversation_id.to_string()],
                |row| row.get(0),
            )
            .expect("branch")
    }

    /// Seeds one legacy direct-chat turn (the old write path): a user message, its
    /// turn, the reply message, and a user + companion draft in the legacy tables —
    /// without touching the new log. Returns `(user_message, assistant_message)`.
    fn seed_legacy_direct_turn(
        database: &Database,
        conversation_id: ConversationId,
    ) -> (lettuce_types::MessageId, lettuce_types::MessageId) {
        use lettuce_companions::{
            CompanionEmotionDelta, CompanionSignalChanges, CompanionTurnEffectSeed, EffectActor,
            RelationshipDelta,
        };
        use lettuce_types::{GenerationTurnId, MessageId, MessageRevisionId};

        let branch_id = active_branch(database, conversation_id);
        let user_participant = insert_user_participant(database, conversation_id);
        let user_message = MessageId::new();
        let assistant_message = MessageId::new();
        let turn_id = GenerationTurnId::new();
        insert_anchor_message(
            database,
            conversation_id,
            &branch_id,
            user_message,
            MessageRevisionId::new(),
            1,
            None,
            "user",
            Some(user_participant.to_string()),
        );
        // The turn is created before its reply message exists (an insert-contract
        // trigger forbids a new_assistant turn whose target already exists), so
        // write it first, then materialise the assistant message.
        {
            let mut connection = database.connection().expect("connection");
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("turn tx");
            tx.execute(
                "INSERT INTO conversation_turns
                   (conversation_id, id, branch_id, operation, input_kind, user_message_id,
                    idempotency_key, status, target_kind, target_message_id,
                    target_parent_message_id, swap_roles, revision, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'send', 'user_message', ?4, ?5, 'created', 'new_assistant',
                         ?6, ?4, 0, 1, 1, 1)",
                params![
                    conversation_id.to_string(),
                    turn_id.to_string(),
                    branch_id,
                    user_message.to_string(),
                    format!("turn-{turn_id}"),
                    assistant_message.to_string()
                ],
            )
            .expect("turn");
            tx.commit().expect("commit turn");
        }
        insert_anchor_message(
            database,
            conversation_id,
            &branch_id,
            assistant_message,
            MessageRevisionId::new(),
            2,
            Some(user_message),
            "system",
            None,
        );

        let seed = |actor: EffectActor, trust: f64| CompanionTurnEffectSeed {
            relationship_delta: RelationshipDelta {
                closeness: 0.0,
                trust,
                affection: 0.0,
                tension: 0.0,
                stability: 0.0,
            },
            emotion_delta: CompanionEmotionDelta::default(),
            signal_changes: CompanionSignalChanges::default(),
            actor,
            pre_state: None,
            post_state: None,
        };
        {
            let mut connection = database.connection().expect("connection");
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("tx");
            tx.execute(
                "UPDATE conversation_branches SET head_message_id = ?1
                 WHERE conversation_id = ?2 AND id = ?3",
                params![
                    assistant_message.to_string(),
                    conversation_id.to_string(),
                    branch_id
                ],
            )
            .expect("head");
            // The legacy write path: a user draft and a companion draft, both under
            // the one turn, each anchored to its own message.
            super::insert_effect_draft_in(
                &tx,
                conversation_id,
                turn_id,
                Some(user_message),
                &seed(EffectActor::User, 0.2),
                None,
                TimestampMillis::new(2),
            )
            .expect("user draft");
            super::insert_effect_draft_in(
                &tx,
                conversation_id,
                turn_id,
                Some(assistant_message),
                &seed(EffectActor::Companion, 0.3),
                None,
                TimestampMillis::new(3),
            )
            .expect("companion draft");
            tx.commit().expect("commit legacy state");
        }
        (user_message, assistant_message)
    }

    /// A swipe or edit replaces the message's row in place; a seed without states writes nothing.
    #[test]
    fn writing_a_message_effect_upserts_its_row_and_skips_stateless_seeds() {
        use lettuce_companions::{
            CompanionEmotionDelta, CompanionRuntimeState, CompanionSignalChanges,
            CompanionTurnEffectSeed, EffectActor, RelationshipDelta,
        };
        use lettuce_types::{MessageId, MessageRevisionId};

        let database = Database::open_in_memory().expect("open database");
        let character_id = CharacterId::new();
        let conversation_id = ConversationId::new();
        insert_character(&database, character_id);
        insert_conversation(&database, conversation_id, character_id);
        let owner = owner(conversation_id, character_id, None);
        let branch_id = active_branch(&database, conversation_id);
        let message_id = MessageId::new();
        insert_anchor_message(
            &database,
            conversation_id,
            &branch_id,
            message_id,
            MessageRevisionId::new(),
            1,
            None,
            "system",
            None,
        );

        let pre = initial(0.2, 0.1);
        let post_one = {
            let mut state = pre.clone();
            state.relationship_state.trust = 0.3;
            state
        };
        // The companion's reply seeds its own row (actor = Companion).
        let first_seed = CompanionTurnEffectSeed {
            relationship_delta: RelationshipDelta {
                closeness: 0.0,
                trust: 0.2,
                affection: 0.0,
                tension: 0.0,
                stability: 0.0,
            },
            emotion_delta: CompanionEmotionDelta::default(),
            signal_changes: CompanionSignalChanges {
                added: vec!["emotion:love".to_owned()],
                removed: Vec::new(),
            },
            actor: EffectActor::Companion,
            pre_state: Some(pre.clone()),
            post_state: Some(post_one.clone()),
        };
        {
            let mut connection = database.connection().expect("connection");
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("tx");
            super::write_message_effect_in(
                &tx,
                owner,
                message_id,
                &first_seed,
                TimestampMillis::new(10),
            )
            .expect("write reply row");
            tx.commit().expect("commit");
        }

        #[allow(clippy::type_complexity)]
        let read = |database: &Database| -> (String, String, String, String, i64, i64) {
            let connection = database.connection().expect("connection");
            connection
                .query_row(
                    "SELECT actor, pre_state_json, draft_json, calculated_state_json,
                            created_at, updated_at
                     FROM companion_message_effects WHERE conversation_id = ?1 AND message_id = ?2",
                    params![conversation_id.to_string(), message_id.to_string()],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, i64>(4)?,
                            row.get::<_, i64>(5)?,
                        ))
                    },
                )
                .expect("row")
        };
        let parse =
            |json: &str| serde_json::from_str::<CompanionRuntimeState>(json).expect("state json");

        let row = read(&database);
        assert_eq!(row.0, "companion");
        assert_eq!(row.4, 10);
        assert_eq!(row.5, 10);
        assert_eq!(parse(&row.1), pre);
        assert_eq!(parse(&row.3), post_one);
        let draft: CompanionTurnEffectSeed = serde_json::from_str(&row.2).expect("draft json");
        assert!(
            draft.pre_state.is_none() && draft.post_state.is_none(),
            "draft_json keeps deltas only; checkpoints live in their own columns"
        );
        assert_eq!(draft.relationship_delta.trust, 0.2);
        assert_eq!(draft.actor, EffectActor::Companion);
        assert_eq!(draft.signal_changes.added, vec!["emotion:love".to_owned()]);

        // A swipe/edit re-runs the same reply: the companion row is replaced in
        // place with the freshly recomputed effect, not duplicated.
        let post_two = {
            let mut state = pre.clone();
            state.relationship_state.trust = 0.5;
            state
        };
        let swipe_seed = CompanionTurnEffectSeed {
            relationship_delta: RelationshipDelta {
                closeness: 0.0,
                trust: 0.4,
                affection: 0.0,
                tension: 0.0,
                stability: 0.0,
            },
            emotion_delta: CompanionEmotionDelta::default(),
            signal_changes: CompanionSignalChanges::default(),
            actor: EffectActor::Companion,
            pre_state: Some(pre.clone()),
            post_state: Some(post_two.clone()),
        };
        {
            let mut connection = database.connection().expect("connection");
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("tx");
            super::write_message_effect_in(
                &tx,
                owner,
                message_id,
                &swipe_seed,
                TimestampMillis::new(20),
            )
            .expect("rewrite row");
            tx.commit().expect("commit");
        }
        let count = |database: &Database| -> i64 {
            let connection = database.connection().expect("connection");
            connection
                .query_row(
                    "SELECT COUNT(*) FROM companion_message_effects WHERE conversation_id = ?1",
                    [conversation_id.to_string()],
                    |row| row.get(0),
                )
                .expect("count")
        };
        assert_eq!(
            count(&database),
            1,
            "the swipe replaced the row, not added one"
        );
        let row = read(&database);
        assert_eq!(row.0, "companion");
        assert_eq!(parse(&row.3), post_two);
        assert_eq!(row.4, 10, "created_at stays at the original insert");
        assert_eq!(row.5, 20, "updated_at advances on the rewrite");

        // The zero-delta Continue placeholder carries no checkpoints: skipped.
        {
            let mut connection = database.connection().expect("connection");
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("tx");
            super::write_message_effect_in(
                &tx,
                owner,
                MessageId::new(),
                &CompanionTurnEffectSeed::default(),
                TimestampMillis::new(30),
            )
            .expect("skip stateless");
            tx.commit().expect("commit");
        }
        assert_eq!(count(&database), 1, "a stateless seed writes nothing");
    }

    /// Writers that set the companion state outside a turn mirror it onto the branch tail; a chat without a message is skipped.
    #[test]
    fn seed_tail_effect_mirrors_the_directly_written_state_onto_the_tail() {
        use lettuce_companions::CompanionRuntimeState;
        use lettuce_types::{MessageId, MessageRevisionId};

        let database = Database::open_in_memory().expect("open database");
        let character_id = CharacterId::new();
        insert_character(&database, character_id);

        // A conversation with cache state but no message: nothing to anchor on.
        let empty_id = ConversationId::new();
        let empty_owner = owner(empty_id, character_id, None);

        // A conversation with cache state and a tail message: the seed anchors there.
        let conversation_id = ConversationId::new();
        insert_conversation(&database, conversation_id, character_id);
        let owner = owner(conversation_id, character_id, None);
        let seeded = initial(0.37, 0.42);
        database
            .create(owner, seeded.clone(), TimestampMillis::new(1))
            .expect("seed session state");
        let branch_id = active_branch(&database, conversation_id);
        let tail_message = MessageId::new();
        insert_anchor_message(
            &database,
            conversation_id,
            &branch_id,
            tail_message,
            MessageRevisionId::new(),
            1,
            None,
            "system",
            None,
        );

        insert_conversation(&database, empty_id, character_id);
        let empty_seeded = initial(0.2, 0.1);
        database
            .create(empty_owner, empty_seeded.clone(), TimestampMillis::new(1))
            .expect("seed empty session state");

        let count = |conversation: ConversationId| -> i64 {
            let connection = database.connection().expect("connection");
            connection
                .query_row(
                    "SELECT COUNT(*) FROM companion_message_effects WHERE conversation_id = ?1",
                    [conversation.to_string()],
                    |row| row.get(0),
                )
                .expect("count")
        };

        let legacy = {
            let mut connection = database.connection().expect("connection");
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("tx");
            let legacy = seeded.clone();
            super::seed_tail_effect_in(&tx, owner, &legacy, TimestampMillis::new(5))
                .expect("seed tail");
            super::seed_tail_effect_in(&tx, empty_owner, &empty_seeded, TimestampMillis::new(5))
                .expect("seed empty tail");
            tx.commit().expect("commit");
            legacy
        };

        assert_eq!(count(conversation_id), 1, "the tail message got one row");
        assert_eq!(
            count(empty_id),
            0,
            "a conversation without a message is skipped"
        );

        let (actor, calculated): (String, String) = {
            let connection = database.connection().expect("connection");
            connection
                .query_row(
                    "SELECT actor, calculated_state_json
                     FROM companion_message_effects
                     WHERE conversation_id = ?1 AND message_id = ?2",
                    params![conversation_id.to_string(), tail_message.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("tail row")
        };
        assert_eq!(actor, "companion");
        assert_eq!(
            serde_json::from_str::<CompanionRuntimeState>(&calculated).expect("state"),
            legacy,
            "the seeded tail carries exactly the given state"
        );
        assert_eq!(
            database.get(owner).expect("get").expect("state").state,
            legacy,
            "the overlay read now resolves to the seeded tail"
        );

        // Re-seeding upserts in place rather than duplicating the row. A later
        // seed with an EARLIER timestamp (device sync can apply an out-of-order
        // snapshot) must not drive updated_at below created_at and trip the
        // created_at <= updated_at CHECK — updated_at is monotone via max().
        {
            let mut connection = database.connection().expect("connection");
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("tx");
            super::seed_tail_effect_in(&tx, owner, &legacy, TimestampMillis::new(9))
                .expect("re-seed");
            super::seed_tail_effect_in(&tx, owner, &legacy, TimestampMillis::new(3))
                .expect("earlier re-seed stays within the timestamp CHECK");
            tx.commit().expect("commit");
        }
        assert_eq!(
            count(conversation_id),
            1,
            "re-seeding replaced the row, not added one"
        );
    }

    fn insert_legacy_session(
        database: &Database,
        conversation_id: ConversationId,
        character_id: CharacterId,
        persona: Option<&str>,
    ) {
        let connection = database.connection().expect("connection");
        connection
            .execute_batch("PRAGMA foreign_keys = OFF")
            .expect("allow a dangling persona");
        connection
            .execute(
                "INSERT INTO companion_session_states (
                   conversation_id, character_id, persona_key, persona_id, initial_hash,
                   confidence, emotional_updated_at, state_updated_at, revision, created_at,
                   updated_at
                 ) VALUES (?1, ?2, COALESCE(?3, '__default__'), ?3, zeroblob(32), 0.5, 1, 1, 1, 1, 1)",
                params![conversation_id.to_string(), character_id.to_string(), persona],
            )
            .expect("legacy session");
        connection
            .execute_batch("PRAGMA foreign_keys = ON")
            .expect("foreign keys back on");
    }

    #[test]
    fn migration_0061_falls_back_to_the_baseline_for_missing_cache_rows() {
        let database = Database::open_in_memory_before_migration(61).expect("open database");
        let character_id = insert_companion_character(&database);
        let conversation_id = ConversationId::new();
        insert_conversation(&database, conversation_id, character_id);
        database
            .connection()
            .expect("connection")
            .execute(
                "INSERT INTO companion_relationship_states (
                   character_id, persona_key, persona_id, closeness, trust, affection, tension,
                   stability, interaction_count, last_interaction_at, revision, created_at,
                   updated_at
                 ) VALUES (?1, '__default__', NULL, 0.1, 0.1, 0.1, 0.1, 0.5, 0, 1, 1, 1, 1)",
                [character_id.to_string()],
            )
            .expect("legacy relationship");
        insert_legacy_session(&database, conversation_id, character_id, None);
        let (_, assistant_message) = seed_legacy_direct_turn(&database, conversation_id);

        database
            .apply_remaining_migrations()
            .expect("a chat without emotion vector rows still migrates");

        let mut connection = database.connection().expect("connection");
        let tx = connection.transaction().expect("tx");
        let baseline = super::soul_baseline_runtime_state_in(&tx, character_id).expect("baseline");
        let calculated: String = tx
            .query_row(
                "SELECT calculated_state_json FROM companion_message_effects
                 WHERE conversation_id = ?1 AND message_id = ?2 ORDER BY id DESC LIMIT 1",
                params![conversation_id.to_string(), assistant_message.to_string()],
                |row| row.get(0),
            )
            .expect("tail row");
        let tail: lettuce_companions::CompanionRuntimeState =
            serde_json::from_str(&calculated).expect("tail state");
        assert_eq!(tail.emotional_state.levels, baseline.emotional_state.levels);
        assert!(tail.emotional_state.fading.is_empty());
    }

    #[test]
    fn migration_0061_keeps_the_live_state_of_a_chat_without_stored_deltas() {
        let database = Database::open_in_memory_before_migration(61).expect("open database");
        let character_id = insert_companion_character(&database);
        let conversation_id = ConversationId::new();
        insert_conversation(&database, conversation_id, character_id);
        let mut live = initial(0.2, 0.1);
        live.relationship_state.trust = 0.7;
        {
            let connection = database.connection().expect("connection");
            let relationship = &live.relationship_state;
            connection
                .execute(
                    "INSERT INTO companion_relationship_states (
                       character_id, persona_key, persona_id, closeness, trust, affection, tension,
                       stability, interaction_count, last_interaction_at, revision, created_at,
                       updated_at
                     ) VALUES (?1, '__default__', NULL, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, 1, 1)",
                    params![
                        character_id.to_string(),
                        relationship.closeness,
                        relationship.trust,
                        relationship.affection,
                        relationship.tension,
                        relationship.stability,
                        i64::from(relationship.interaction_count),
                        relationship.last_interaction_at.get()
                    ],
                )
                .expect("legacy relationship");
        }
        insert_legacy_session(&database, conversation_id, character_id, None);
        seed_legacy_session_cache(&database, conversation_id, &live);
        let branch_id = active_branch(&database, conversation_id);
        let message_id = lettuce_types::MessageId::new();
        insert_anchor_message(
            &database,
            conversation_id,
            &branch_id,
            message_id,
            lettuce_types::MessageRevisionId::new(),
            1,
            None,
            "system",
            None,
        );
        database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversation_branches SET head_message_id = ?2 WHERE conversation_id = ?1",
                params![conversation_id.to_string(), message_id.to_string()],
            )
            .expect("branch head");

        database.apply_remaining_migrations().expect("migrations");

        let state = database
            .get(owner(conversation_id, character_id, None))
            .expect("read")
            .expect("state")
            .state;
        assert_eq!(state.emotional_state.levels, resting());
        assert_eq!(state.relationship_state.trust, 0.7);
    }

    const RETIRED_SHARED_TABLES: [&str; 2] = [
        "companion_relationship_states",
        "group_companion_persona_applications",
    ];

    fn retired_shared_tables_left(database: &Database) -> i64 {
        database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE tbl_name IN (?1, ?2)",
                RETIRED_SHARED_TABLES,
                |row| row.get(0),
            )
            .expect("schema")
    }

    fn foreign_key_violations(database: &Database) -> usize {
        let connection = database.connection().expect("connection");
        let mut statement = connection
            .prepare("PRAGMA foreign_key_check")
            .expect("check");
        let mut rows = statement.query([]).expect("rows");
        let mut violations = 0;
        while rows.next().expect("row").is_some() {
            violations += 1;
        }
        violations
    }

    /// Every schema object and every row outside the two retired tables and the migration ledger.
    fn schema_and_rows(database: &Database) -> Vec<String> {
        let connection = database.connection().expect("connection");
        let objects: Vec<(String, String, String, Option<String>)> = connection
            .prepare(
                "SELECT type, name, tbl_name, sql FROM sqlite_master
                  WHERE tbl_name NOT IN (?1, ?2) ORDER BY type, name",
            )
            .expect("schema")
            .query_map(RETIRED_SHARED_TABLES, |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .expect("objects")
            .collect::<Result<_, _>>()
            .expect("schema objects");
        let mut dump = Vec::new();
        for (kind, name, _, sql) in &objects {
            dump.push(format!("{kind} {name}: {sql:?}"));
            if kind != "table" || name == "schema_migrations" {
                continue;
            }
            let mut statement = connection
                .prepare(&format!("SELECT * FROM \"{name}\""))
                .expect("table");
            let columns = statement.column_count();
            let mut rows = statement.query([]).expect("rows");
            let mut lines = Vec::new();
            while let Some(row) = rows.next().expect("row") {
                let values: Vec<String> = (0..columns)
                    .map(|index| format!("{:?}", row.get_ref(index).expect("value")))
                    .collect();
                lines.push(format!("{name}: {}", values.join(" | ")));
            }
            lines.sort();
            dump.extend(lines);
        }
        dump
    }

    #[test]
    fn migration_0072_drops_the_retired_shared_tables_and_leaves_everything_else() {
        let database = Database::open_in_memory_before_migration(72).expect("open database");
        let character_id = insert_companion_character(&database);
        let conversation_id = ConversationId::new();
        insert_conversation(&database, conversation_id, character_id);
        let owner = owner(conversation_id, character_id, None);
        database
            .create(owner, initial(0.2, 0.1), TimestampMillis::new(10))
            .expect("chat state");
        let branch_id = active_branch(&database, conversation_id);
        let message_id = lettuce_types::MessageId::new();
        insert_anchor_message(
            &database,
            conversation_id,
            &branch_id,
            message_id,
            lettuce_types::MessageRevisionId::new(),
            1,
            None,
            "system",
            None,
        );
        {
            let connection = database.connection().expect("connection");
            connection
                .execute(
                    "INSERT INTO companion_relationship_states (
                       character_id, persona_key, persona_id, closeness, trust, affection, tension,
                       stability, interaction_count, last_interaction_at, revision, created_at,
                       updated_at
                     ) VALUES (?1, '__default__', NULL, 0.3, 0.7, 0.2, 0.1, 0.5, 4, 5, 1, 1, 5)",
                    [character_id.to_string()],
                )
                .expect("shared relationship");
            connection
                .execute(
                    "INSERT INTO group_companion_persona_applications (
                       conversation_id, message_id, character_id, persona_key, applied_at
                     ) VALUES (?1, ?2, ?3, '__default__', 20)",
                    params![
                        conversation_id.to_string(),
                        message_id.to_string(),
                        character_id.to_string()
                    ],
                )
                .expect("persona application");
        }
        assert_eq!(
            retired_shared_tables_left(&database),
            4,
            "two tables with their key indexes"
        );
        let before = schema_and_rows(&database);
        let state = database.get(owner).expect("read").expect("state");

        database.apply_migrations_before(73).expect("upgrade");

        assert_eq!(retired_shared_tables_left(&database), 0);
        assert_eq!(foreign_key_violations(&database), 0);
        assert_eq!(schema_and_rows(&database), before);
        let mentions: i64 = database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT count(*) FROM sqlite_master
                  WHERE sql LIKE '%companion_relationship_states%'
                     OR sql LIKE '%group_companion_persona_applications%'",
                [],
                |row| row.get(0),
            )
            .expect("schema");
        assert_eq!(
            mentions, 0,
            "no table, trigger or view still names a retired table"
        );
        assert_eq!(database.get(owner).expect("read").expect("state"), state);
        let applied: bool = database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE id = 72)",
                [],
                |row| row.get(0),
            )
            .expect("ledger");
        assert!(applied);
        database
            .apply_remaining_migrations()
            .expect("a second start changes nothing");
    }

    /// From a schema before the message log: 0061 still reads the shared relationship, then 0072 drops it.
    #[test]
    fn an_upgrade_across_0061_and_0072_keeps_the_shared_relationship_in_the_chat() {
        let database = Database::open_in_memory_before_migration(61).expect("open database");
        let character_id = insert_companion_character(&database);
        let conversation_id = ConversationId::new();
        insert_conversation(&database, conversation_id, character_id);
        let mut live = initial(0.2, 0.1);
        live.relationship_state.trust = 0.7;
        live.relationship_state.interaction_count = 4;
        {
            let connection = database.connection().expect("connection");
            let relationship = &live.relationship_state;
            connection
                .execute(
                    "INSERT INTO companion_relationship_states (
                       character_id, persona_key, persona_id, closeness, trust, affection, tension,
                       stability, interaction_count, last_interaction_at, revision, created_at,
                       updated_at
                     ) VALUES (?1, '__default__', NULL, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, 1, 1)",
                    params![
                        character_id.to_string(),
                        relationship.closeness,
                        relationship.trust,
                        relationship.affection,
                        relationship.tension,
                        relationship.stability,
                        i64::from(relationship.interaction_count),
                        relationship.last_interaction_at.get()
                    ],
                )
                .expect("legacy relationship");
        }
        insert_legacy_session(&database, conversation_id, character_id, None);
        seed_legacy_session_cache(&database, conversation_id, &live);
        let branch_id = active_branch(&database, conversation_id);
        let message_id = lettuce_types::MessageId::new();
        insert_anchor_message(
            &database,
            conversation_id,
            &branch_id,
            message_id,
            lettuce_types::MessageRevisionId::new(),
            1,
            None,
            "system",
            None,
        );
        database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversation_branches SET head_message_id = ?2 WHERE conversation_id = ?1",
                params![conversation_id.to_string(), message_id.to_string()],
            )
            .expect("branch head");

        database.apply_remaining_migrations().expect("migrations");

        assert_eq!(retired_shared_tables_left(&database), 0);
        assert_eq!(foreign_key_violations(&database), 0);
        let state = database
            .get(owner(conversation_id, character_id, None))
            .expect("read")
            .expect("state")
            .state;
        assert_eq!(state.relationship_state, live.relationship_state);
        assert_eq!(state.emotional_state.levels, resting());
    }

    /// From a schema with the log but before chat-owned state: 0067 pins the shared relationship, then 0072 drops it.
    #[test]
    fn an_upgrade_across_0067_and_0072_keeps_the_shared_relationship_in_the_chat() {
        let database = Database::open_in_memory_before_migration(67).expect("open database");
        let character_id = insert_companion_character(&database);
        let conversation_id = ConversationId::new();
        insert_conversation(&database, conversation_id, character_id);
        {
            let connection = database.connection().expect("connection");
            connection
                .execute(
                    "INSERT INTO companion_relationship_states (
                       character_id, persona_key, persona_id, closeness, trust, affection, tension,
                       stability, interaction_count, last_interaction_at, revision, created_at,
                       updated_at
                     ) VALUES (?1, '__default__', NULL, 0.3, 0.7, 0.2, 0.1, 0.5, 4, 5, 1, 1, 5)",
                    [character_id.to_string()],
                )
                .expect("shared relationship");
            connection
                .execute(
                    "INSERT INTO companion_session_states (
                       conversation_id, character_id, persona_key, persona_id, initial_hash,
                       private_relationship, created_at, updated_at
                     ) VALUES (?1, ?2, '__default__', NULL, zeroblob(32), 0, 1, 1)",
                    params![conversation_id.to_string(), character_id.to_string()],
                )
                .expect("session");
        }
        let branch_id = active_branch(&database, conversation_id);
        insert_anchor_message(
            &database,
            conversation_id,
            &branch_id,
            lettuce_types::MessageId::new(),
            lettuce_types::MessageRevisionId::new(),
            1,
            None,
            "system",
            None,
        );

        database.apply_remaining_migrations().expect("migrations");

        assert_eq!(retired_shared_tables_left(&database), 0);
        assert_eq!(foreign_key_violations(&database), 0);
        let relationship = database
            .get(owner(conversation_id, character_id, None))
            .expect("read")
            .expect("state")
            .state
            .relationship_state;
        assert_eq!(relationship.trust, 0.7);
        assert_eq!(relationship.interaction_count, 4);
        let rows: i64 = database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT count(*) FROM companion_message_effects WHERE conversation_id = ?1",
                [conversation_id.to_string()],
                |row| row.get(0),
            )
            .expect("log rows");
        assert_eq!(rows, 1);
    }

    #[test]
    fn migration_0061_aborts_as_a_whole_when_a_chat_cannot_be_rebuilt() {
        let database = Database::open_in_memory_before_migration(61).expect("open database");
        let character_id = insert_companion_character(&database);
        let conversation_id = ConversationId::new();
        insert_conversation(&database, conversation_id, character_id);
        insert_legacy_session(
            &database,
            conversation_id,
            character_id,
            Some("not-a-persona-id"),
        );

        database
            .apply_remaining_migrations()
            .expect_err("a chat that cannot be rebuilt fails the migration");

        let connection = database.connection().expect("connection");
        let (recorded, legacy): (bool, bool) = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE id = 61),
                        EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'companion_emotion_vectors')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("ledger");
        assert!(!recorded, "a failed migration is not recorded as applied");
        assert!(
            legacy,
            "the legacy tables stay until the migration succeeds"
        );
    }

    /// Migration 0061 rebuilds the log from seeded legacy tables and drops them; 0066 leaves the log without memory columns.
    #[test]
    fn migration_0061_rebuilds_the_log_and_retires_the_legacy_tables() {
        let database = Database::open_in_memory_before_migration(61).expect("open database");
        let character_id = insert_companion_character(&database);
        let conversation_id = ConversationId::new();
        insert_conversation(&database, conversation_id, character_id);
        let owner = owner(conversation_id, character_id, None);
        let seeded = initial(0.2, 0.1);
        {
            let connection = database.connection().expect("connection");
            let relationship = &seeded.relationship_state;
            connection
                .execute(
                    "INSERT INTO companion_relationship_states (
                       character_id, persona_key, persona_id, closeness, trust, affection, tension,
                       stability, interaction_count, last_interaction_at, revision, created_at,
                       updated_at
                     ) VALUES (?1, '__default__', NULL, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, 1, 1)",
                    params![
                        character_id.to_string(),
                        relationship.closeness,
                        relationship.trust,
                        relationship.affection,
                        relationship.tension,
                        relationship.stability,
                        i64::from(relationship.interaction_count),
                        relationship.last_interaction_at.get()
                    ],
                )
                .expect("legacy relationship");
            connection
                .execute(
                    "INSERT INTO companion_session_states (
                       conversation_id, character_id, persona_key, persona_id, initial_hash,
                       confidence, emotional_updated_at, state_updated_at, revision, created_at,
                       updated_at
                     ) VALUES (?1, ?2, '__default__', NULL, zeroblob(32), ?3, ?4, ?5, 1, 1, 1)",
                    params![
                        conversation_id.to_string(),
                        character_id.to_string(),
                        1.0_f64,
                        seeded.emotional_state.updated_at.get(),
                        seeded.updated_at.get()
                    ],
                )
                .expect("legacy session");
        }
        seed_legacy_session_cache(&database, conversation_id, &seeded);
        let (user_message, assistant_message) = seed_legacy_direct_turn(&database, conversation_id);

        {
            let mut connection = database.connection().expect("connection");
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("tx");
            let turn_id: String = tx
                .query_row(
                    "SELECT id FROM conversation_turns WHERE conversation_id = ?1",
                    [conversation_id.to_string()],
                    |row| row.get(0),
                )
                .expect("turn id");
            super::finalize_turn_effect_in(
                &tx,
                conversation_id,
                turn_id.parse().expect("turn id"),
                assistant_message,
                TimestampMillis::new(10),
            )
            .expect("legacy head");
            let effect_id: String = tx
                .query_row(
                    "SELECT id FROM companion_turn_effects WHERE assistant_message_id = ?1",
                    [assistant_message.to_string()],
                    |row| row.get(0),
                )
                .expect("head id");
            for (ordinal, message) in [user_message, assistant_message].iter().enumerate() {
                tx.execute(
                    "INSERT INTO companion_turn_effect_source_messages
                       (effect_id, ordinal, message_id) VALUES (?1, ?2, ?3)",
                    params![
                        effect_id,
                        i64::try_from(ordinal).expect("ordinal"),
                        message.to_string()
                    ],
                )
                .expect("source message");
            }
            tx.execute(
                "UPDATE companion_turn_effects SET status = 'ready', summary = ?2, enqueued_at = 15
                 WHERE id = ?1",
                params![effect_id, "legacy summary"],
            )
            .expect("settle head");
            tx.commit().expect("commit");
        }
        database
            .apply_remaining_migrations()
            .expect("migrations 0061 to current");

        let columns: Vec<String> = {
            let connection = database.connection().expect("connection");
            let mut statement = connection
                .prepare("SELECT name FROM pragma_table_info('companion_message_effects')")
                .expect("columns");
            statement
                .query_map([], |row| row.get(0))
                .expect("query")
                .collect::<Result<_, _>>()
                .expect("names")
        };
        assert_eq!(
            columns,
            [
                "id",
                "conversation_id",
                "message_id",
                "character_id",
                "persona_key",
                "persona_id",
                "actor",
                "counterpart_character_id",
                "source",
                "ordinal",
                "run_id",
                "event_json",
                "pre_state_json",
                "draft_json",
                "calculated_state_json",
                "created_at",
                "updated_at"
            ],
            "the log keeps the state before, the delta, the state after and where the row comes from"
        );

        // The rows count back from the live state: before the last message the relationship is the live one minus that message's delta.
        let (pre_json, draft_json): (String, String) = {
            let connection = database.connection().expect("connection");
            connection
                .query_row(
                    "SELECT pre_state_json, draft_json FROM companion_message_effects
                     WHERE conversation_id = ?1 ORDER BY id DESC LIMIT 1",
                    [conversation_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("last row")
        };
        let pre: lettuce_companions::CompanionRuntimeState =
            serde_json::from_str(&pre_json).expect("pre state");
        let draft: lettuce_companions::CompanionTurnEffectSeed =
            serde_json::from_str(&draft_json).expect("draft");
        assert!(
            (seeded.relationship_state.trust
                - pre.relationship_state.trust
                - draft.relationship_delta.trust)
                .abs()
                < 1e-9,
            "live {} pre {} delta {}",
            seeded.relationship_state.trust,
            pre.relationship_state.trust,
            draft.relationship_delta.trust
        );

        let count: i64 = {
            let connection = database.connection().expect("connection");
            connection
                .query_row(
                    "SELECT COUNT(*) FROM companion_message_effects WHERE conversation_id = ?1",
                    [conversation_id.to_string()],
                    |row| row.get(0),
                )
                .expect("count")
        };
        assert_eq!(count, 2, "both legacy drafts are rebuilt into the log");

        let table_exists = |name: &str| -> bool {
            let connection = database.connection().expect("connection");
            connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                    [name],
                    |row| row.get(0),
                )
                .expect("exists")
        };
        for name in [
            "companion_turn_effects",
            "companion_turn_effect_drafts",
            "companion_turn_effect_emotion_deltas",
            "companion_turn_effect_signal_changes",
            "companion_turn_effect_memory_changes",
            "companion_turn_effect_source_messages",
            "companion_turn_effect_invalidations",
            "companion_emotion_vectors",
            "companion_state_signals",
        ] {
            assert!(!table_exists(name), "{name} is dropped by the migration");
        }
        assert!(
            table_exists("companion_message_effects"),
            "the log survives"
        );
        assert!(
            table_exists("companion_session_states"),
            "the session row survives"
        );

        let live = database.get(owner).expect("state").expect("live state");
        assert_eq!(
            live.state.relationship_state, seeded.relationship_state,
            "the live read reflects the reconciled tail"
        );

        let columns: Vec<String> = {
            let connection = database.connection().expect("connection");
            let mut statement = connection
                .prepare("SELECT name FROM pragma_table_info('companion_session_states')")
                .expect("columns");
            statement
                .query_map([], |row| row.get(0))
                .expect("rows")
                .collect::<rusqlite::Result<_>>()
                .expect("names")
        };
        assert_eq!(
            columns,
            [
                "conversation_id",
                "character_id",
                "persona_key",
                "persona_id",
                "initial_hash",
                "created_at",
                "updated_at"
            ],
            "migrations 0063 and 0068 leave the session row as the chat registration"
        );
    }

    fn lines(database: &Database, sql: &str) -> Vec<String> {
        let connection = database.connection().expect("connection");
        let mut statement = connection.prepare(sql).expect(sql);
        let width = statement.column_count();
        statement
            .query_map([], |row| {
                (0..width)
                    .map(|index| {
                        Ok(format!(
                            "{:?}",
                            row.get::<_, rusqlite::types::Value>(index)?
                        ))
                    })
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map(|values| values.join("|"))
            })
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    }

    const SCHEMA: &str = "SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name";
    const ROWS_OF_0064: &str = "SELECT id, conversation_id, character_id, persona_key, persona_id,
                message_id, actor, pre_state_json, draft_json, calculated_state_json, created_at,
                updated_at
           FROM companion_message_effects ORDER BY id";

    /// Every value of a stored row survives 0074, and the chat goes on writing one row per message.
    #[test]
    fn migration_0074_keeps_every_row_of_the_direct_chats() {
        use lettuce_companions::{CompanionTurnEffectSeed, EffectActor};
        use lettuce_types::{MessageId, MessageRevisionId};

        let database = Database::open_in_memory_before_migration(74).expect("open database");
        let character_id = insert_companion_character(&database);
        let chat = ConversationId::new();
        insert_conversation(&database, chat, character_id);
        let [persona_a, persona_b] = [PersonaId::new(), PersonaId::new()];
        let as_a = owner(chat, character_id, Some(persona_a));
        let active = active_branch(&database, chat);
        let forked = ConversationBranchId::new().to_string();
        let [root, tail, forked_tail] = [MessageId::new(), MessageId::new(), MessageId::new()];
        let message = |branch: &str, id: MessageId, ordinal: i64, parent: Option<MessageId>| {
            insert_anchor_message(
                &database,
                chat,
                branch,
                id,
                MessageRevisionId::new(),
                ordinal,
                parent,
                "system",
                None,
            );
        };
        message(&active, root, 1, None);
        message(&active, tail, 2, Some(root));
        {
            let connection = database.connection().expect("connection");
            connection
                .execute(
                    "INSERT INTO companion_session_states (conversation_id, character_id, persona_key,
                       persona_id, initial_hash, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?3, zeroblob(32), 1, 1)",
                    params![chat.to_string(), character_id.to_string(), persona_a.to_string()],
                )
                .expect("session");
            connection
                .execute(
                    "INSERT INTO conversation_branches (
                       conversation_id, id, parent_branch_id, fork_message_id, status, revision,
                       created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, 'active', 1, 1, 1)",
                    params![chat.to_string(), forked, active, root.to_string()],
                )
                .expect("forked branch");
        }
        message(&forked, forked_tail, 3, Some(root));
        let state = |trust: f64| {
            let mut state = initial(0.2, 0.1);
            state.relationship_state.trust = trust;
            state
        };
        // Ids with gaps and JSON laid out in another way: both have to come through as they are.
        for (id, message, persona, actor, trust, created, updated) in [
            (3, root, Some(persona_a), "user", 0.31, 10, 10),
            (7, root, Some(persona_b), "user", 0.37, 11, 15),
            (12, tail, Some(persona_a), "companion", 0.42, 20, 29),
            (20, forked_tail, Some(persona_b), "companion", 0.50, 30, 30),
            (21, forked_tail, None, "companion", 0.51, 31, 31),
        ] {
            let persona = persona.map(|id| id.to_string());
            database
                .connection()
                .expect("connection")
                .execute(
                    "INSERT INTO companion_message_effects (
                       id, conversation_id, character_id, persona_key, persona_id, message_id, actor,
                       pre_state_json, draft_json, calculated_state_json, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, COALESCE(?4, '__default__'), ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        id,
                        chat.to_string(),
                        character_id.to_string(),
                        persona,
                        message.to_string(),
                        actor,
                        serde_json::to_string_pretty(&state(trust - 0.01)).expect("pre"),
                        serde_json::to_string_pretty(&CompanionTurnEffectSeed::default()).expect("draft"),
                        serde_json::to_string_pretty(&state(trust)).expect("state"),
                        created,
                        updated
                    ],
                )
                .expect("row of the older schema");
        }
        let before = lines(&database, ROWS_OF_0064);
        assert_eq!(before.len(), 5);
        let marks =
            "SELECT conversation_id, changed, scanned FROM sync_conversation_marks ORDER BY 1";
        let marks_before = lines(&database, marks);

        database.apply_remaining_migrations().expect("upgrade");

        assert_eq!(lines(&database, ROWS_OF_0064), before);
        assert_eq!(
            lines(&database, marks),
            marks_before,
            "the rebuild is no change to sync"
        );
        assert_eq!(
            lines(
                &database,
                "SELECT DISTINCT counterpart_character_id, source, ordinal, run_id, event_json
                   FROM companion_message_effects",
            ),
            vec!["Null|Text(\"turn\")|Integer(0)|Null|Null".to_owned()]
        );
        assert!(lines(&database, "PRAGMA foreign_key_check").is_empty());
        let schema = lines(&database, SCHEMA);
        assert_eq!(
            schema,
            lines(&Database::open_in_memory().expect("new database"), SCHEMA)
        );
        let history = "SELECT id, checksum, applied_at FROM schema_migrations ORDER BY id";
        let applied = lines(&database, history);
        database
            .apply_remaining_migrations()
            .expect("a second start changes nothing");
        assert_eq!(lines(&database, ROWS_OF_0064), before);
        assert_eq!(lines(&database, SCHEMA), schema);
        assert_eq!(lines(&database, history), applied);

        let trust = |database: &Database| {
            database
                .get(as_a)
                .expect("read")
                .expect("state")
                .state
                .relationship_state
                .trust
        };
        assert_eq!(trust(&database), 0.42);

        // An edit and two swipes of the last message replace its row; the other rows stay.
        for (at, after) in [(40, 0.6), (41, 0.7), (42, 0.8)] {
            let seed = CompanionTurnEffectSeed {
                actor: EffectActor::Companion,
                pre_state: Some(state(0.41)),
                post_state: Some(state(after)),
                ..CompanionTurnEffectSeed::default()
            };
            let mut connection = database.connection().expect("connection");
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("tx");
            super::write_message_effect_in(&tx, as_a, tail, &seed, TimestampMillis::new(at))
                .expect("rewrite");
            tx.commit().expect("commit");
        }
        assert_eq!(trust(&database), 0.8);
        let after = lines(&database, ROWS_OF_0064);
        assert_eq!(after.len(), 5);
        for index in [0, 1, 3, 4] {
            assert_eq!(after[index], before[index]);
        }
        assert!(after[2].starts_with("Integer(12)|"));
        assert!(
            after[2].ends_with("|Integer(20)|Integer(42)"),
            "{}",
            after[2]
        );
        let marked = lines(&database, marks);
        assert_ne!(marked, marks_before, "a write marks the chat for sync");
        database
            .connection()
            .expect("connection")
            .execute("DELETE FROM companion_message_effects WHERE id = 12", [])
            .expect("delete");
        assert_ne!(
            lines(&database, marks),
            marked,
            "a delete marks the chat for sync"
        );
        assert_eq!(
            trust(&database),
            0.31,
            "the state goes back to the message before"
        );
    }

    /// From before the message log to today: no reference is left dangling and the schema is the one of a new install.
    #[test]
    fn an_upgrade_from_before_the_log_ends_at_the_schema_of_a_new_database() {
        let database = Database::open_in_memory_before_migration(61).expect("open database");
        let character_id = insert_companion_character(&database);
        let chat = ConversationId::new();
        insert_conversation(&database, chat, character_id);
        insert_legacy_session(&database, chat, character_id, None);
        seed_legacy_session_cache(&database, chat, &initial(0.2, 0.1));
        seed_legacy_direct_turn(&database, chat);

        database.apply_remaining_migrations().expect("upgrade");

        assert_eq!(lines(&database, ROWS_OF_0064).len(), 2);
        assert!(lines(&database, "PRAGMA foreign_key_check").is_empty());
        assert_eq!(
            lines(&database, SCHEMA),
            lines(&Database::open_in_memory().expect("new database"), SCHEMA)
        );
    }

    /// What the log table refuses, and what a 1:1 chat never reads as its own state.
    #[test]
    fn the_log_refuses_invalid_rows_and_a_direct_chat_reads_only_its_own_turns() {
        use lettuce_companions::CompanionTurnEffectRepository;
        use lettuce_types::{MessageId, MessageRevisionId};

        let database = Database::open_in_memory().expect("open database");
        let character_id = insert_companion_character(&database);
        let [direct, group] = [ConversationId::new(), ConversationId::new()];
        insert_conversation(&database, direct, character_id);
        let group_branch = ConversationBranchId::new().to_string();
        {
            let mut connection = database.connection().expect("connection");
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("tx");
            tx.execute(
                "INSERT INTO conversations (id, kind, lifecycle, title, active_branch_id, kind_json,
                   revision, created_at, updated_at)
                 VALUES (?1, 'group', 'active', 'Group', ?2, '{\"format_version\":1,\"value\":null}', 1, 1, 1)",
                params![group.to_string(), group_branch],
            )
            .expect("group");
            tx.execute(
                "INSERT INTO conversation_branches (conversation_id, id, status, revision, created_at, updated_at)
                 VALUES (?1, ?2, 'active', 1, 1, 1)",
                params![group.to_string(), group_branch],
            )
            .expect("branch");
            tx.commit().expect("commit");
        }
        let [direct_message, group_message] = [MessageId::new(), MessageId::new()];
        for (chat, branch, message) in [
            (direct, active_branch(&database, direct), direct_message),
            (group, group_branch, group_message),
        ] {
            insert_anchor_message(
                &database,
                chat,
                &branch,
                message,
                MessageRevisionId::new(),
                1,
                None,
                "system",
                None,
            );
        }
        let own = owner(direct, character_id, None);
        database
            .create(own, initial(0.2, 0.1), TimestampMillis::new(1))
            .expect("session");
        let baseline = database.get(own).expect("read").expect("state").state;

        let other = CharacterId::new().to_string();
        let own_id = character_id.to_string();
        let personas = [PersonaId::new().to_string(), PersonaId::new().to_string()];
        let state = serde_json::to_string(&initial(0.2, 0.9)).expect("state");
        let draft = serde_json::to_string(&lettuce_companions::CompanionTurnEffectSeed::default())
            .expect("draft");
        let insert = |chat: ConversationId,
                      persona: Option<&str>,
                      actor: &str,
                      counterpart: Option<&str>,
                      source: &str,
                      ordinal: i64,
                      event: Option<&str>| {
            let message = if chat == direct {
                direct_message
            } else {
                group_message
            };
            database.connection().expect("connection").execute(
                "INSERT INTO companion_message_effects (
                   conversation_id, message_id, character_id, persona_key, persona_id, actor,
                   counterpart_character_id, source, ordinal, event_json, pre_state_json, draft_json,
                   calculated_state_json, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, COALESCE(?4, '__default__'), ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?10, 1, 1)",
                params![
                    chat.to_string(), message.to_string(), own_id, persona, actor, counterpart,
                    source, ordinal, event, state, draft
                ],
            )
        };
        let [first, second] = [Some(personas[0].as_str()), Some(personas[1].as_str())];

        for (what, refused) in [
            (
                "source",
                insert(group, first, "member", None, "growth", 0, None),
            ),
            (
                "actor",
                insert(group, first, "narrator", None, "turn", 0, None),
            ),
            (
                "counterpart",
                insert(group, first, "member", Some(&own_id), "turn", 0, None),
            ),
            (
                "ordinal",
                insert(group, first, "member", None, "social", -1, None),
            ),
            (
                "turn ordinal",
                insert(group, first, "member", None, "turn", 1, None),
            ),
            (
                "event",
                insert(group, first, "member", None, "social", 0, Some("{")),
            ),
        ] {
            assert!(refused.is_err(), "{what}");
        }

        insert(group, first, "member", Some(&other), "turn", 0, Some("{}"))
            .expect("turn of a group");
        for persona in [first, second, None] {
            assert!(
                insert(group, persona, "user", None, "turn", 0, None).is_err(),
                "a member has one turn row per group message, whichever persona it names"
            );
        }
        insert(group, first, "member", Some(&other), "social", 0, None).expect("a social event");
        insert(group, second, "member", Some(&other), "social", 1, None).expect("another one");
        assert!(insert(group, second, "member", Some(&other), "social", 0, None).is_err());
        let update = |sql: &str| {
            database
                .connection()
                .expect("connection")
                .execute(sql, params![group.to_string(), personas[1]])
        };
        assert!(
            update(
                "UPDATE companion_message_effects SET ordinal = 0
                  WHERE conversation_id = ?1 AND persona_id = ?2",
            )
            .is_err()
        );
        assert_eq!(
            update(
                "UPDATE companion_message_effects SET persona_key = ?2, persona_id = ?2
                  WHERE conversation_id = ?1 AND source = 'turn'",
            ),
            Ok(1),
            "the row itself may change its persona"
        );

        // A 1:1 chat keeps a row per persona, as before.
        insert(direct, first, "companion", None, "turn", 0, None).expect("first persona");
        insert(direct, second, "companion", None, "turn", 0, None).expect("second persona");
        assert!(insert(direct, second, "companion", None, "turn", 0, None).is_err());

        insert(direct, None, "companion", None, "carry", 0, None).expect("a row of another source");
        assert_eq!(
            database.get(own).expect("read").expect("state").state,
            baseline
        );
        assert_eq!(
            database
                .companion_pre_state_for_message(own, direct_message)
                .expect("pre state"),
            None
        );
        insert(direct, None, "member", Some(&other), "turn", 0, None)
            .expect("a row about a member");
        assert_eq!(
            database.get(own).expect("read").expect("state").state,
            baseline
        );
        assert_eq!(
            database
                .companion_pre_state_for_message(own, direct_message)
                .expect("pre state"),
            None
        );
        assert_eq!(
            database
                .sheet_for_message(group, group_message)
                .expect("sheet"),
            None
        );
    }

    #[test]
    fn sync_replace_session_validates_owner_creates_missing_episode_clamps_ended_at_and_updates_persona()
     {
        use crate::sync::companion_sync_adapter::{
            SyncCompanionSession, sync_load_session, sync_replace_session,
        };
        use lettuce_conversations::ConversationRepositoryError;

        let database = Database::open_in_memory().expect("open database");
        let character_id = insert_companion_character(&database);
        let other_character_id = insert_companion_character(&database);
        let direct = ConversationId::new();
        let other_direct = ConversationId::new();
        let skewed_chat = ConversationId::new();
        let group = ConversationId::new();
        insert_conversation(&database, direct, character_id);
        insert_conversation(&database, other_direct, other_character_id);
        insert_conversation(&database, skewed_chat, character_id);
        let group_branch = ConversationBranchId::new().to_string();
        {
            let mut connection = database.connection().expect("connection");
            let tx = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("tx");
            tx.execute(
                "INSERT INTO conversations (id, kind, lifecycle, title, active_branch_id, kind_json,
                   revision, created_at, updated_at)
                 VALUES (?1, 'group', 'active', 'Group', ?2, '{\"format_version\":1,\"value\":null}', 1, 1, 1)",
                params![group.to_string(), group_branch],
            )
            .expect("group");
            tx.execute(
                "INSERT INTO conversation_branches (conversation_id, id, status, revision, created_at, updated_at)
                 VALUES (?1, ?2, 'active', 1, 1, 1)",
                params![group.to_string(), group_branch],
            )
            .expect("branch");
            tx.commit().expect("commit");
        }

        let initial_hash = blake3::hash(b"seed").to_hex().to_string();
        let base_session = SyncCompanionSession {
            character_id,
            persona_id: None,
            initial_hash: initial_hash.clone(),
            episode_started_at: None,
            episode_ended_at: None,
        };

        let mut connection = database.connection().expect("connection");
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("tx");

        // Missing conversation or character waits as NotFound.
        assert!(matches!(
            sync_replace_session(&tx, ConversationId::new(), &base_session),
            Err(ConversationRepositoryError::NotFound)
        ));
        assert!(matches!(
            sync_replace_session(
                &tx,
                direct,
                &SyncCompanionSession {
                    character_id: CharacterId::new(),
                    ..base_session.clone()
                },
            ),
            Err(ConversationRepositoryError::NotFound)
        ));

        // Existing group chat or chat of another character is rejected as Invalid.
        assert!(matches!(
            sync_replace_session(&tx, group, &base_session),
            Err(ConversationRepositoryError::Invalid(_))
        ));
        assert!(matches!(
            sync_replace_session(&tx, other_direct, &base_session),
            Err(ConversationRepositoryError::Invalid(_))
        ));

        // A synced session with no episode timestamp still creates a continuity episode.
        sync_replace_session(&tx, direct, &base_session).expect("sync without episode timestamp");
        let loaded = sync_load_session(&tx, direct)
            .expect("load")
            .expect("session");
        assert!(
            loaded.episode_started_at.is_some(),
            "synced session must not be left without a continuity episode"
        );

        // Updating persona on an existing synced session moves the stored session persona.
        let new_persona = PersonaId::new();
        sync_replace_session(
            &tx,
            direct,
            &SyncCompanionSession {
                persona_id: Some(new_persona),
                ..loaded.clone()
            },
        )
        .expect("update persona");
        let after_persona = sync_load_session(&tx, direct)
            .expect("load")
            .expect("session");
        assert_eq!(after_persona.persona_id, Some(new_persona));

        // Clock skew on UPDATE: ended_at earlier than started_at is clamped to started_at.
        let started_at = after_persona.episode_started_at.expect("started_at");
        sync_replace_session(
            &tx,
            direct,
            &SyncCompanionSession {
                episode_ended_at: Some(TimestampMillis::new(started_at.get() - 500)),
                ..after_persona.clone()
            },
        )
        .expect("clamp ended_at on update");
        let (ep_started, ep_ended, ep_updated): (i64, Option<i64>, i64) = tx
            .query_row(
                "SELECT started_at, ended_at, updated_at FROM companion_continuity_episodes WHERE conversation_id = ?1",
                [direct.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("episode row");
        assert_eq!(ep_ended, Some(ep_started));
        assert!(ep_updated >= ep_started);

        // Clearing ended_at to None stays NULL and preserves valid updated_at.
        sync_replace_session(
            &tx,
            direct,
            &SyncCompanionSession {
                episode_ended_at: None,
                ..after_persona.clone()
            },
        )
        .expect("clear ended_at on update");
        let (_, ep_ended_cleared, ep_updated_cleared): (i64, Option<i64>, i64) = tx
            .query_row(
                "SELECT started_at, ended_at, updated_at FROM companion_continuity_episodes WHERE conversation_id = ?1",
                [direct.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("episode row");
        assert_eq!(ep_ended_cleared, None);
        assert!(ep_updated_cleared >= ep_started);

        // Clock skew on INSERT: ended_at earlier than started_at is clamped to started_at.
        sync_replace_session(
            &tx,
            skewed_chat,
            &SyncCompanionSession {
                character_id,
                persona_id: None,
                initial_hash,
                episode_started_at: Some(TimestampMillis::new(500)),
                episode_ended_at: Some(TimestampMillis::new(100)),
            },
        )
        .expect("clamp ended_at on insert");
        let (ins_started, ins_ended, ins_updated): (i64, Option<i64>, i64) = tx
            .query_row(
                "SELECT started_at, ended_at, updated_at FROM companion_continuity_episodes WHERE conversation_id = ?1",
                [skewed_chat.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("inserted episode row");
        assert_eq!(ins_started, 500);
        assert_eq!(ins_ended, Some(500));
        assert_eq!(ins_updated, 500);
    }

    #[test]
    fn sync_replace_message_effects_and_seed_tail_reject_invalid_draft_or_state() {
        use crate::sync::companion_sync_adapter::{
            SyncCompanionMessageEffect, load_message_effects, replace_message_effects,
        };
        use lettuce_companions::{CompanionTurnEffectSeed, EffectActor, MessageEffectOrigin};
        use lettuce_conversations::ConversationRepositoryError;
        use lettuce_types::{MessageId, MessageRevisionId};

        let database = Database::open_in_memory().expect("open database");
        let character_id = insert_companion_character(&database);
        let chat = ConversationId::new();
        insert_conversation(&database, chat, character_id);
        let owner = owner(chat, character_id, None);
        let valid_state = initial(0.2, 0.3);
        database
            .create(owner, valid_state.clone(), TimestampMillis::new(10))
            .expect("create session");
        let branch_id = active_branch(&database, chat);
        let message_id = MessageId::new();
        insert_anchor_message(
            &database,
            chat,
            &branch_id,
            message_id,
            MessageRevisionId::new(),
            1,
            None,
            "system",
            None,
        );

        let valid_effect = SyncCompanionMessageEffect {
            character_id,
            persona_id: None,
            actor: EffectActor::Companion,
            origin: MessageEffectOrigin::default(),
            pre_state: valid_state.clone(),
            draft: CompanionTurnEffectSeed::default(),
            calculated_state: valid_state.clone(),
            created_at: TimestampMillis::new(20),
        };

        let mut bad_draft = valid_effect.clone();
        bad_draft.draft.relationship_delta.trust = 9.0;

        let mut bad_pre = valid_effect.clone();
        bad_pre.pre_state.relationship_state.trust = 2.5;

        let mut bad_calc = valid_effect.clone();
        bad_calc.calculated_state.emotional_state.updated_at = TimestampMillis::new(999);
        bad_calc.calculated_state.updated_at = TimestampMillis::new(10);

        let mut connection = database.connection().expect("connection");
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("tx");

        for (label, bad) in [
            ("draft", bad_draft),
            ("pre_state", bad_pre),
            ("calculated_state", bad_calc.clone()),
        ] {
            assert!(
                matches!(
                    replace_message_effects(&tx, chat, message_id, &[bad]),
                    Err(ConversationRepositoryError::Invalid(_))
                ),
                "{label} must be rejected by replace_message_effects"
            );
        }
        assert!(
            load_message_effects(&tx, chat, message_id)
                .expect("load")
                .is_empty()
        );

        assert!(matches!(
            super::seed_tail_effect_in(
                &tx,
                owner,
                &bad_calc.calculated_state,
                TimestampMillis::new(20),
            ),
            Err(CompanionStateRepositoryError::Invalid { .. })
        ));
    }
}
