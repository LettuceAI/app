use lettuce_companions::{CompanionRuntimeState, CompanionStateOwner};
use lettuce_transfer::{
    ChatImportRepositoryError, LegacyCompanionConversation,
    LegacyCompanionEpisodeRecord, LegacyConversationRecord,
};
use lettuce_types::{ContentHash, TimestampMillis};
use rusqlite::{OptionalExtension, Transaction, params};


fn storage<E>(_: E) -> ChatImportRepositoryError {
    ChatImportRepositoryError::Storage {
        reason: "storage: stored data failed a consistency check",
    }
}

impl crate::ApiOperationTransaction<'_, '_> {
    pub fn import_chat(
        &self,
        group: Option<lettuce_characters::CreateGroupPlan>,
        record: LegacyConversationRecord,
        companion: Option<(CompanionStateOwner, CompanionRuntimeState)>,
        now: TimestampMillis,
    ) -> Result<(), ChatImportRepositoryError> {
        if let Some(group) = group {
            self.save_group(group, None, now).map_err(|error| {
                tracing::warn!(%error, "import chat failed");
                ChatImportRepositoryError::InvalidInput {
                    reason: "import chat: a value could not be read or converted",
                }
            })?;
        }
        import_chat_in(self.transaction, record, companion, now)
    }
}

pub(crate) fn import_chat_in(
    tx: &Transaction<'_>,
    record: LegacyConversationRecord,
    companion: Option<(CompanionStateOwner, CompanionRuntimeState)>,
    now: TimestampMillis,
) -> Result<(), ChatImportRepositoryError> {
    let companion = companion
        .map(|(owner, initial)| {
            Ok::<_, ChatImportRepositoryError>(LegacyCompanionConversation {
                episode: next_episode(tx, owner, now)?,
                owner,
                initial,
            })
        })
        .transpose()?;
    let conversation_id = record.history.aggregate.conversation.id;
    let operation = lettuce_conversations::OperationToken {
        key: lettuce_conversations::IdempotencyKey::new(format!("chat-import.{conversation_id}"))
            .map_err(|error| {
            tracing::warn!(%error, "import chat in failed");
            ChatImportRepositoryError::InvalidInput {
                reason: "import chat in: a value could not be read or converted",
            }
        })?,
        request_digest: ContentHash::parse(
            blake3::hash(conversation_id.to_string().as_bytes())
                .to_hex()
                .to_string(),
        )
        .map_err(|error| {
            tracing::warn!(%error, "import chat in failed");
            ChatImportRepositoryError::InvalidInput {
                reason: "import chat in: a value could not be read or converted",
            }
        })?,
    };
    crate::conversation::conversation_history_writer::insert_historical_conversation(
        tx,
        crate::conversation::conversation_history_writer::HistoricalConversation {
            history: &record.history,
            turns: &record.turns,
            usage: &record.usage,
            snapshots: record.snapshots,
            creation:
                crate::conversation::conversation_history_writer::HistoricalCreation::Generated(
                    operation,
                ),
            memory: record.memory.as_ref(),
            memory_projections: &record.memory_projections,
            runtime: &[],
            companion: companion.as_ref(),
        },
    )
    .map_err(|error| match error {
        lettuce_conversations::ConversationRepositoryError::Conflict => {
            ChatImportRepositoryError::Conflict
        }
        lettuce_conversations::ConversationRepositoryError::Invalid(_)
        | lettuce_conversations::ConversationRepositoryError::ArtifactReference(_) => {
            ChatImportRepositoryError::InvalidInput {
                reason: "import chat in: a value failed validation",
            }
        }
        _ => ChatImportRepositoryError::Storage {
            reason: "import chat in: a stored value is not recognised",
        },
    })?;
    // A state other than the companion's baseline lives on the chat's log, on its newest message.
    if let Some(companion) = &companion {
        let storage = |_| ChatImportRepositoryError::Storage {
            reason: "import chat in: the companion state could not be stored",
        };
        let baseline = crate::conversation::state_adapter::soul_baseline_runtime_state_in(
            tx,
            companion.owner.character_id,
        )
        .map_err(storage)?;
        if companion.initial != baseline {
            crate::conversation::state_adapter::seed_tail_effect_in(
                tx,
                companion.owner,
                &companion.initial,
                now,
            )
            .map_err(storage)?;
        }
    }
    Ok(())
}

/// The episode after the companion's latest one for this persona, ending
/// that one at `now`.
fn next_episode(
    tx: &Transaction<'_>,
    owner: CompanionStateOwner,
    now: TimestampMillis,
) -> Result<LegacyCompanionEpisodeRecord, ChatImportRepositoryError> {
    let persona_key = owner
        .persona_id
        .map_or_else(|| "__default__".to_owned(), |id| id.to_string());
    let previous = tx
        .query_row(
            "SELECT conversation_id FROM companion_continuity_episodes
             WHERE character_id = ?1 AND persona_key = ?2
             ORDER BY started_at DESC, episode_index DESC LIMIT 1",
            params![owner.character_id.to_string(), persona_key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(storage)?;
    let next_index: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(episode_index), 0) + 1 FROM companion_continuity_episodes
             WHERE character_id = ?1 AND persona_key = ?2",
            params![owner.character_id.to_string(), persona_key],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if let Some(previous) = &previous {
        tx.execute(
            "UPDATE companion_continuity_episodes
             SET ended_at = max(started_at, ?1),
                 updated_at = max(updated_at, started_at, ?1)
             WHERE conversation_id = ?2 AND ended_at IS NULL",
            params![now.get(), previous],
        )
        .map_err(storage)?;
    }
    Ok(LegacyCompanionEpisodeRecord {
        episode_index: u32::try_from(next_index).map_err(|error| {
            tracing::warn!(%error, "next episode failed");
            ChatImportRepositoryError::InvalidInput {
                reason: "next episode: a value could not be read or converted",
            }
        })?,
        previous_conversation_id: previous.map(|id| id.parse()).transpose().map_err(|error| {
            tracing::warn!(%error, "next episode failed");
            ChatImportRepositoryError::Storage {
                reason: "next episode: a storage step failed",
            }
        })?,
        started_at: now,
        ended_at: None,
        updated_at: now,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;
    use lettuce_types::{CharacterId, ConversationBranchId, ConversationId};
    use rusqlite::TransactionBehavior;

    #[test]
    fn next_episode_clamps_previous_ended_at_to_started_at_under_clock_skew() {
        use lettuce_characters::{
            Character, CharacterDefaults, CharacterMedia, CharacterPresentationV1,
            CharacterProfile, CharacterProvenance, CharacterRepository, CreateCharacterPlan,
            InteractionMode, MemoryPolicy,
        };

        let database = Database::open_in_memory().expect("open database");
        let character_id = CharacterId::new();
        let character = Character::new(
            character_id,
            CharacterProfile {
                name: "Companion".into(),
                nickname: None,
                description: None,
                definition: None,
                design_description: None,
                scenario: None,
            },
            CharacterProvenance::default(),
            CharacterDefaults {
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
            },
            CharacterPresentationV1::default(),
            None,
            CharacterMedia::default(),
            TimestampMillis::new(1),
        )
        .expect("character");
        CharacterRepository::create(
            &database,
            CreateCharacterPlan {
                character,
                scenes: Vec::new(),
                variants: Vec::new(),
                starters: Vec::new(),
            },
        )
        .expect("create character");

        let first_chat = ConversationId::new();
        let second_chat = ConversationId::new();
        let mut connection = database.connection().expect("connection");
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("tx");
        let branch = ConversationBranchId::new().to_string();
        tx.execute(
            "INSERT INTO conversations (id, kind, lifecycle, title, active_branch_id, kind_json,
               revision, created_at, updated_at)
             VALUES (?1, 'direct', 'active', 'Chat', ?2, '{\"format_version\":1,\"value\":null}', 1, 1, 1)",
            params![first_chat.to_string(), branch],
        )
        .expect("conversation");
        tx.execute(
            "INSERT INTO companion_continuity_episodes (
               conversation_id, character_id, persona_key, persona_id, episode_index,
               previous_conversation_id, started_at, ended_at, updated_at
             ) VALUES (?1, ?2, '__default__', NULL, 1, NULL, 500, NULL, 500)",
            params![first_chat.to_string(), character_id.to_string()],
        )
        .expect("previous episode");

        let owner = CompanionStateOwner {
            conversation_id: second_chat,
            character_id,
            persona_id: None,
        };
        let next = next_episode(&tx, owner, TimestampMillis::new(100)).expect("next episode");
        assert_eq!(next.episode_index, 2);
        assert_eq!(next.previous_conversation_id, Some(first_chat));

        let (started_at, ended_at, updated_at): (i64, Option<i64>, i64) = tx
            .query_row(
                "SELECT started_at, ended_at, updated_at FROM companion_continuity_episodes WHERE conversation_id = ?1",
                [first_chat.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("previous episode after update");
        assert_eq!(started_at, 500);
        assert_eq!(ended_at, Some(500));
        assert_eq!(updated_at, 500);
    }
}
