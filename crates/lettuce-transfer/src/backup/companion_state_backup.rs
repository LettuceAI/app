use std::collections::{BTreeMap, BTreeSet};

use lettuce_companions::{
    CompanionContinuityEpisode, CompanionStateApplyReceipt, CompanionStateOwner, EmotionalState,
    RelationshipState, validate_runtime_state,
};
use lettuce_conversations::ConversationKind;
use lettuce_types::{CharacterId, ContentHash, PersonaId, Revision, TimestampMillis};
use serde::{Deserialize, Serialize};

pub const COMPANION_STATE_BACKUP_VERSION: u32 = 4;

/// The first version whose 1:1 chats own their relationship, Soul and memory; an older backup shared them across a companion's chats.
pub const COMPANION_STATE_BACKUP_CHAT_OWNED_VERSION: u32 = 4;

/// The oldest backup version this build still restores.
pub const COMPANION_STATE_BACKUP_MIN_VERSION: u32 = 3;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionStateBackup {
    pub version: u32,
    /// Only older backups carry these; a chat now keeps its relationship in its message log.
    #[serde(default)]
    pub relationships: Vec<BackupCompanionRelationship>,
    pub sessions: Vec<BackupCompanionSession>,
    pub episodes: Vec<CompanionContinuityEpisode>,
    pub receipts: Vec<BackupCompanionStateReceipt>,
    #[serde(default)]
    pub souls: Vec<BackupCompanionSoul>,
    #[serde(default)]
    pub scheduled_notes: Vec<lettuce_companions::CompanionScheduledNote>,
    #[serde(default)]
    pub group_scheduled_notes: Vec<lettuce_companions::GroupScheduledNote>,
    #[serde(default)]
    pub growth_runs: Vec<lettuce_companions::CompanionGrowthRun>,
    #[serde(default)]
    pub consolidation_runs: Vec<lettuce_companions::CompanionConsolidationRun>,
    #[serde(default)]
    pub soul_writer_runs: Vec<lettuce_companions::CompanionSoulWriterRun>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupCompanionSoul {
    pub character_id: CharacterId,
    /// The chat that owns the Soul; absent only for the character-wide Soul of a backup older than chat-owned state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<lettuce_types::ConversationId>,
    pub revision: Revision,
    pub created_at: TimestampMillis,
    pub updated_at: TimestampMillis,
    pub facts: Vec<lettuce_companions::SoulFact>,
    pub receipts: Vec<BackupSoulReceipt>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupSoulReceipt {
    pub operation_id: lettuce_types::OperationRecordId,
    pub expected_revision: Revision,
    pub resulting_revision: Revision,
    pub applied_at: TimestampMillis,
    pub change_hash: ContentHash,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupCompanionRelationship {
    pub character_id: CharacterId,
    pub persona_id: Option<PersonaId>,
    pub state: RelationshipState,
    pub revision: Revision,
    pub created_at: TimestampMillis,
    pub updated_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupCompanionSession {
    pub owner: CompanionStateOwner,
    pub initial_state_hash: ContentHash,
    pub private_relationships: Option<Vec<BackupCompanionRelationship>>,
    pub emotional_state: EmotionalState,
    pub active_signals: Vec<String>,
    pub state_updated_at: TimestampMillis,
    pub revision: Revision,
    pub created_at: TimestampMillis,
    pub updated_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupCompanionStateReceipt {
    pub receipt: CompanionStateApplyReceipt,
    pub change_hash: ContentHash,
}

impl CompanionStateBackup {
    pub fn canonicalize_and_validate(
        &mut self,
        authored: &crate::AuthoredProfileBackup,
        history: &crate::ConversationHistoryBackup,
    ) -> Result<(), CompanionStateBackupError> {
        if !(COMPANION_STATE_BACKUP_MIN_VERSION..=COMPANION_STATE_BACKUP_VERSION)
            .contains(&self.version)
        {
            return Err(CompanionStateBackupError::InvalidData {
                reason: "backup version is not the supported version",
            });
        }
        self.relationships
            .sort_by_key(|value| (value.character_id, value.persona_id));
        self.sessions
            .sort_by_key(|value| value.owner.conversation_id);
        self.episodes.sort_by_key(|value| value.conversation_id);
        self.receipts
            .sort_by_key(|value| (value.receipt.applied_at, value.receipt.operation_id));
        let character_ids = authored
            .characters
            .iter()
            .map(|value| value.character.id)
            .collect::<BTreeSet<_>>();
        let persona_ids = authored
            .personas
            .iter()
            .map(|value| value.id)
            .collect::<BTreeSet<_>>();
        let conversations = history
            .conversations
            .iter()
            .map(|value| {
                (
                    value.aggregate.conversation.id,
                    &value.aggregate.conversation.kind,
                )
            })
            .collect::<BTreeMap<_, _>>();
        let mut relationships = BTreeMap::new();
        for relationship in &self.relationships {
            let key = (relationship.character_id, relationship.persona_id);
            if !character_ids.contains(&relationship.character_id)
                || relationship
                    .persona_id
                    .is_some_and(|id| !persona_ids.contains(&id))
                || relationship.revision.get() == 0
                || relationship.created_at > relationship.updated_at
                || !valid_relationship(&relationship.state)
                || relationships.insert(key, relationship).is_some()
            {
                return Err(CompanionStateBackupError::InvalidData {
                    reason: "relationship references an unknown character or persona, has an invalid state or timestamps, or is duplicated",
                });
            }
        }
        let mut sessions = BTreeMap::new();
        for session in &self.sessions {
            let owner = session.owner;
            // Older backups carry a relationship beside the session; newer ones keep it in the log.
            let relationship = relationships
                .get(&(owner.character_id, owner.persona_id))
                .copied();
            let kind = conversations.get(&owner.conversation_id).ok_or(
                CompanionStateBackupError::InvalidData {
                    reason: "session conversation is not in the history backup",
                },
            )?;
            let private_relationship = if let Some(values) = &session.private_relationships {
                let mut keys = BTreeSet::new();
                if values.is_empty()
                    || values.iter().any(|value| {
                        value.character_id != owner.character_id
                            || value
                                .persona_id
                                .is_some_and(|id| !persona_ids.contains(&id))
                            || !keys.insert(value.persona_id)
                            || value.revision.get() == 0
                            || value.created_at > value.updated_at
                            || !valid_relationship(&value.state)
                    })
                {
                    return Err(CompanionStateBackupError::InvalidData {
                        reason: "private relationship entries are empty, duplicated or invalid",
                    });
                }
                Some(
                    values
                        .iter()
                        .find(|value| value.persona_id == owner.persona_id)
                        .ok_or(CompanionStateBackupError::InvalidData {
                            reason: "session has no private relationship for its persona",
                        })?,
                )
            } else {
                None
            };
            let runtime = lettuce_companions::CompanionRuntimeState {
                emotional_state: session.emotional_state.clone(),
                relationship_state: private_relationship.or(relationship).map_or_else(
                    || RelationshipState {
                        closeness: 0.0,
                        trust: 0.0,
                        affection: 0.0,
                        tension: 0.0,
                        stability: 0.5,
                        interaction_count: 0,
                        last_interaction_at: TimestampMillis::UNIX_EPOCH,
                    },
                    |value| value.state.clone(),
                ),
                active_signals: session.active_signals.clone(),
                updated_at: session.state_updated_at,
            };
            let reason = if !conversation_matches_owner(kind, owner) {
                Some("session does not belong to a direct chat with its character")
            } else if session.revision.get() == 0 || session.created_at > session.updated_at {
                Some("session revision or timestamps are invalid")
            } else if validate_runtime_state(&runtime).is_err() {
                Some("session state is invalid")
            } else if sessions.insert(owner.conversation_id, owner).is_some() {
                Some("session conversation is duplicated")
            } else {
                None
            };
            if let Some(reason) = reason {
                tracing::warn!(conversation_id = %owner.conversation_id, reason, "companion session failed the backup check");
                return Err(CompanionStateBackupError::InvalidData { reason });
            }
        }
        if self.episodes.len() != self.sessions.len() {
            return Err(CompanionStateBackupError::InvalidData {
                reason: "episode count does not match the session count",
            });
        }
        let mut episode_keys = BTreeSet::new();
        let mut episode_conversations = BTreeSet::new();
        for episode in &self.episodes {
            let owner = sessions.get(&episode.conversation_id).ok_or(
                CompanionStateBackupError::InvalidData {
                    reason: "episode conversation has no session",
                },
            )?;
            // The episode keeps the persona the chat started with; the session follows the current one.
            if owner.character_id != episode.character_id
                || episode.episode_index == 0
                || episode.started_at > episode.updated_at
                || episode
                    .ended_at
                    .is_some_and(|at| at < episode.started_at || at > episode.updated_at)
                || episode
                    .previous_conversation_id
                    .is_some_and(|id| !sessions.contains_key(&id))
                || !episode_keys.insert((
                    episode.character_id,
                    episode.persona_id,
                    episode.episode_index,
                ))
                || !episode_conversations.insert(episode.conversation_id)
            {
                return Err(CompanionStateBackupError::InvalidData {
                    reason: "episode does not match its session or is duplicated or out of order",
                });
            }
        }
        let mut receipt_ids = BTreeSet::new();
        for value in &self.receipts {
            let receipt = &value.receipt;
            if sessions.get(&receipt.owner.conversation_id) != Some(&receipt.owner)
                || receipt.resulting_session_revision
                    != receipt.expected_session_revision.next().map_err(|_| {
                        CompanionStateBackupError::InvalidData {
                            reason: "session revision overflowed",
                        }
                    })?
                || receipt.resulting_relationship_revision
                    != receipt.expected_relationship_revision.next().map_err(|_| {
                        CompanionStateBackupError::InvalidData {
                            reason: "relationship revision overflowed",
                        }
                    })?
                || !receipt_ids.insert(receipt.operation_id)
            {
                return Err(CompanionStateBackupError::InvalidData {
                    reason: "receipt revisions do not match or the operation id is duplicated",
                });
            }
        }
        self.souls
            .sort_by_key(|soul| (soul.character_id, soul.conversation_id));
        for soul in &mut self.souls {
            soul.receipts
                .sort_by_key(|receipt| (receipt.applied_at, receipt.operation_id));
        }
        let mut soul_ids = BTreeSet::new();
        let mut soul_receipt_ids = BTreeSet::new();
        for soul in &self.souls {
            let state = lettuce_companions::SoulState {
                revision: soul.revision,
                facts: soul.facts.clone(),
            };
            if !character_ids.contains(&soul.character_id)
                || soul
                    .conversation_id
                    .is_some_and(|id| !conversations.contains_key(&id))
                || soul.revision.get() == 0
                || soul.created_at > soul.updated_at
                || lettuce_companions::validate_state(&state).is_err()
                || !soul_ids.insert((soul.character_id, soul.conversation_id))
                || soul.receipts.iter().any(|receipt| {
                    receipt.expected_revision.get() == 0
                        || receipt.expected_revision.next().ok() != Some(receipt.resulting_revision)
                        || receipt.resulting_revision > soul.revision
                        || !soul_receipt_ids.insert(receipt.operation_id)
                })
            {
                return Err(CompanionStateBackupError::InvalidData {
                    reason: "soul state, revision, timestamps or receipts are invalid or duplicated",
                });
            }
        }
        self.scheduled_notes.sort_by_key(|note| note.id);
        let mut note_ids = BTreeSet::new();
        for note in &self.scheduled_notes {
            if !character_ids.contains(&note.character_id)
                || note.validate().is_err()
                || !note_ids.insert(note.id)
            {
                return Err(CompanionStateBackupError::InvalidData {
                    reason: "soul note references an unknown character or is invalid or duplicated",
                });
            }
        }
        self.group_scheduled_notes.sort_by_key(|note| note.id);
        let group_ids = authored
            .groups
            .iter()
            .map(|value| value.group.id)
            .collect::<BTreeSet<_>>();
        let mut group_note_ids = BTreeSet::new();
        for note in &self.group_scheduled_notes {
            if !group_ids.contains(&note.group_id)
                || note.validate().is_err()
                || !group_note_ids.insert(note.id)
            {
                return Err(CompanionStateBackupError::InvalidData {
                    reason: "group note references an unknown group or is invalid or duplicated",
                });
            }
        }
        self.growth_runs.sort_by_key(|run| run.job_id);
        self.consolidation_runs.sort_by_key(|run| run.job_id);
        // A backup of an older version holds Soul-writer runs in its draft format.
        self.soul_writer_runs = std::mem::take(&mut self.soul_writer_runs)
            .into_iter()
            .map(lettuce_companions::CompanionSoulWriterRun::carried_over)
            .collect();
        self.soul_writer_runs.sort_by_key(|run| run.request_id);
        if self.growth_runs.iter().any(|run| {
            !character_ids.contains(&run.character_id)
                || !conversations.contains_key(&run.conversation_id)
                || run.validate().is_err()
        }) || self.consolidation_runs.iter().any(|run| {
            !character_ids.contains(&run.character_id)
                || !conversations.contains_key(&run.conversation_id)
                || run.validate().is_err()
        }) || self
            .soul_writer_runs
            .iter()
            .any(|run| run.validate().is_err())
        {
            return Err(CompanionStateBackupError::InvalidData {
                reason: "soul writer run is invalid",
            });
        }
        Ok(())
    }
}

fn valid_relationship(state: &RelationshipState) -> bool {
    [state.closeness, state.trust, state.affection]
        .into_iter()
        .all(|value| value.is_finite() && (-1.0..=1.0).contains(&value))
        && [state.tension, state.stability]
            .into_iter()
            .all(|value| value.is_finite() && (0.0..=1.0).contains(&value))
}

// A chat follows the persona it uses now, so the session may name another persona than the launch.
fn conversation_matches_owner(kind: &ConversationKind, owner: CompanionStateOwner) -> bool {
    matches!(kind, ConversationKind::Direct(details) if details.character.source_id == owner.character_id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CompanionStateBackupError {
    #[error("companion state backup is invalid: {reason}")]
    InvalidData { reason: &'static str },
}
