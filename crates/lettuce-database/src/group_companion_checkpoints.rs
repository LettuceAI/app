//! The tables group chats kept their state in before the message log: one checkpoint per
//! message and member with its effects. Migration 0075 turned them into log rows and 0076
//! dropped them; a restored older backup still brings checkpoints, which pass through
//! temporary tables of the same shape so the same migration steps read them.

use std::collections::{BTreeMap, HashSet};

use lettuce_companions::{GroupCompanionCheckpoint, GroupCompanionRepositoryError as Error};
use lettuce_transfer::GroupCompanionBackup;
use lettuce_types::{ConversationId, MessageId};
use rusqlite::{Transaction, params};

use crate::DatabaseError;
use crate::{group_companion_chat_state_migration, group_companion_log_migration};

/// Stable identity for the migration ledger; bump only on a deliberate change to what this routine produces.
pub(crate) const TAG: &str = "group-companion-checkpoint-retirement-v1";

const OPEN_STAGING: &str = "
CREATE TEMP TABLE group_companion_checkpoints (
    conversation_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    character_id TEXT NOT NULL,
    source_revision_id TEXT,
    source_candidate_id TEXT,
    emotional_state_json TEXT NOT NULL,
    member_relationships_json TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    persona_relationships_json TEXT NOT NULL,
    PRIMARY KEY (conversation_id, message_id, character_id)
) STRICT;
CREATE TEMP TABLE group_companion_effects (
    conversation_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    character_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    effect_json TEXT NOT NULL,
    PRIMARY KEY (conversation_id, message_id, character_id, ordinal)
) STRICT;
";

const CLOSE_STAGING: &str = "
DROP TABLE temp.group_companion_effects;
DROP TABLE temp.group_companion_checkpoints;
";

/// No device exchanges checkpoints any more; what sync still remembers of them could never be settled.
const FORGET_SYNC: &str = "
DELETE FROM sync_deleted_entities WHERE entity_kind = 'group_companion_message';
DROP TRIGGER IF EXISTS sync_conflicts_no_delete;
DELETE FROM sync_conflicts WHERE entity_kind = 'group_companion_message';
CREATE TRIGGER sync_conflicts_no_delete
BEFORE DELETE ON sync_conflicts
BEGIN
    SELECT RAISE(ABORT, 'sync conflicts are durable');
END;
DELETE FROM sync_carried_conflicts WHERE entity_kind = 'group_companion_message';
DELETE FROM sync_deferred_changes WHERE entity_kind = 'group_companion_message';
DELETE FROM purge_notices
 WHERE entity_kind = 'sync_entity' AND entity_id LIKE 'group_companion_message/%';
";

fn storage(error: impl std::fmt::Debug) -> DatabaseError {
    DatabaseError::DataMigration(format!("{error:?}"))
}

/// Migration 0076: drops the checkpoint tables. A chat that has no log yet is converted first; whatever cannot be is logged and goes.
pub(crate) fn run(transaction: &Transaction<'_>) -> Result<(), DatabaseError> {
    let chat = "every group chat";
    crate::companion_chat_state_migration::guarded_step(
        transaction,
        chat,
        "late group history",
        || group_companion_log_migration::run(transaction),
    )?;
    crate::companion_chat_state_migration::guarded_step(
        transaction,
        chat,
        "list of lost checkpoints",
        || report_left_behind(transaction),
    )?;
    crate::companion_chat_state_migration::guarded_step(
        transaction,
        chat,
        "sync records of checkpoints",
        || transaction.execute_batch(FORGET_SYNC).map_err(storage),
    )?;
    transaction
        .execute_batch(
            "DROP TABLE group_companion_effects; DROP TABLE group_companion_checkpoints;",
        )
        .map_err(storage)
}

/// Names the chats with checkpoints the log does not know; those of deleted messages never counted.
fn report_left_behind(transaction: &Transaction<'_>) -> Result<(), DatabaseError> {
    let mut statement = transaction
        .prepare(
            "SELECT checkpoint.conversation_id, count(*), min(checkpoint.message_id)
               FROM group_companion_checkpoints checkpoint
               JOIN conversation_messages message
                 ON message.conversation_id = checkpoint.conversation_id
                AND message.id = checkpoint.message_id AND message.visibility <> 'tombstoned'
              WHERE NOT EXISTS (SELECT 1 FROM companion_message_effects row
                                 WHERE row.message_id = checkpoint.message_id
                                   AND row.character_id = checkpoint.character_id)
              GROUP BY checkpoint.conversation_id ORDER BY checkpoint.conversation_id",
        )
        .map_err(storage)?;
    let mut rows = statement.query([]).map_err(storage)?;
    while let Some(row) = rows.next().map_err(storage)? {
        let chat: String = row.get(0).map_err(storage)?;
        let count: i64 = row.get(1).map_err(storage)?;
        let example: String = row.get(2).map_err(storage)?;
        tracing::warn!(
            chat,
            count,
            example,
            "checkpoints of a group chat were not taken into its log and are dropped"
        );
    }
    Ok(())
}

/// Takes the checkpoints of an older backup into the log; needs the restored messages with their deletions. A chat that cannot be read costs only its own history.
pub(crate) fn restore_in(
    transaction: &Transaction<'_>,
    backup: &GroupCompanionBackup,
) -> Result<(), DatabaseError> {
    if backup.checkpoints.is_empty() {
        return Ok(());
    }
    transaction.execute_batch(OPEN_STAGING).map_err(storage)?;
    let mut messages =
        BTreeMap::<(ConversationId, MessageId), Vec<GroupCompanionCheckpoint>>::new();
    for checkpoint in &backup.checkpoints {
        messages
            .entry((checkpoint.conversation_id, checkpoint.message_id))
            .or_default()
            .push(checkpoint.to_checkpoint());
    }
    for ((conversation_id, message_id), checkpoints) in messages {
        replace_message_checkpoints_in(transaction, conversation_id, message_id, &checkpoints)
            .map_err(storage)?;
    }
    if backup.version < lettuce_transfer::GROUP_COMPANION_BACKUP_CHAT_OWNED_VERSION {
        group_companion_chat_state_migration::recompute_restored_in(transaction)?;
    }
    group_companion_log_migration::run(transaction)?;
    transaction.execute_batch(CLOSE_STAGING).map_err(storage)
}

fn failure(error: impl std::fmt::Debug) -> Error {
    Error::Failure {
        reason: format!("{error:?}"),
    }
}

pub(crate) fn replace_message_checkpoints_in(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
    checkpoints: &[GroupCompanionCheckpoint],
) -> Result<(), Error> {
    let mut characters = HashSet::new();
    for checkpoint in checkpoints {
        if checkpoint.message_id != message_id || !characters.insert(checkpoint.character_id) {
            return Err(Error::Invalid {
                reason: "a checkpoint belongs to another message or repeats a character".into(),
            });
        }
        checkpoint.validate()?;
    }
    tx.execute(
        "DELETE FROM group_companion_checkpoints
         WHERE conversation_id = ?1 AND message_id = ?2",
        params![conversation_id.to_string(), message_id.to_string()],
    )
    .map_err(failure)?;
    for checkpoint in checkpoints {
        let emotional_state =
            serde_json::to_string(&checkpoint.emotional_state).map_err(failure)?;
        let member_relationships =
            serde_json::to_string(&checkpoint.member_relationships).map_err(failure)?;
        let persona_relationships =
            serde_json::to_string(&checkpoint.persona_relationships).map_err(failure)?;
        tx.execute(
            "INSERT INTO group_companion_checkpoints (
               conversation_id, message_id, character_id, source_revision_id,
               source_candidate_id, emotional_state_json, member_relationships_json,
               created_at, persona_relationships_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                conversation_id.to_string(),
                message_id.to_string(),
                checkpoint.character_id.to_string(),
                checkpoint.source.revision_id.map(|value| value.to_string()),
                checkpoint
                    .source
                    .candidate_id
                    .map(|value| value.to_string()),
                emotional_state,
                member_relationships,
                checkpoint.created_at.get(),
                persona_relationships
            ],
        )
        .map_err(failure)?;
        for (ordinal, effect) in checkpoint.effects.iter().enumerate() {
            let effect_json = serde_json::to_string(effect).map_err(failure)?;
            tx.execute(
                "INSERT INTO group_companion_effects (
                   conversation_id, message_id, character_id, ordinal, effect_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    conversation_id.to_string(),
                    message_id.to_string(),
                    checkpoint.character_id.to_string(),
                    i64::try_from(ordinal).map_err(failure)?,
                    effect_json
                ],
            )
            .map_err(failure)?;
        }
    }
    Ok(())
}
