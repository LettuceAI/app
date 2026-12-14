//! Memory exchanged by sync.
//!
//! Each device picks its own space ids, so memory is exchanged under the
//! space's owner: `conversation:<id>:branch:<id>` for a branch's own space and
//! `pool:<character id>` for a companion character's shared pool. Every item
//! is its own entity (`<owner>/<memory id>`), so a retrieval that touches a
//! few items journals only those, concurrent additions on two devices are
//! both kept and a deleted item stays deleted. Short ids (the numbers memory
//! tools use) and ordinals are numbered by each device. The summary is one
//! entity per owner. The dynamic-memory cursor is the summary window, which
//! counts path messages, so the summary's owner conversation continues where
//! the other device stopped.

use lettuce_memory::{MemoryItem, MemoryRepositoryError, MemoryShortId, MemorySummary};
use lettuce_types::{MemoryId, MemorySpaceId};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::memory::memory_adapter;

fn storage(error: impl std::fmt::Debug) -> MemoryRepositoryError {
    MemoryRepositoryError::Failure(format!("{error:?}"))
}

fn exchanged_space_id() -> MemorySpaceId {
    MemorySpaceId::from_uuid(uuid::Uuid::nil())
}

const OWNERS: &str = "SELECT 'pool:' || character_id AS owner, space_id FROM companion_memory_pools
     UNION ALL
     SELECT 'conversation:' || conversation_id || ':branch:' || branch_id AS owner, space_id FROM conversation_memory_spaces
      WHERE pooled = 0
     UNION ALL
     SELECT 'perspective:' || conversation_id || ':branch:' || branch_id || ':character:' || character_id AS owner, space_id
       FROM group_companion_memory_spaces";

pub(crate) fn branch_owner(
    owner: &str,
) -> Option<(
    lettuce_types::ConversationId,
    lettuce_types::ConversationBranchId,
)> {
    let rest = owner.strip_prefix("conversation:")?;
    let (conversation, branch) = rest.split_once(":branch:")?;
    Some((conversation.parse().ok()?, branch.parse().ok()?))
}

pub(crate) fn perspective_owner(
    owner: &str,
) -> Option<(
    lettuce_types::ConversationId,
    lettuce_types::ConversationBranchId,
    lettuce_types::CharacterId,
)> {
    let rest = owner.strip_prefix("perspective:")?;
    let (conversation, rest) = rest.split_once(":branch:")?;
    let (branch, character) = rest.split_once(":character:")?;
    Some((
        conversation.parse().ok()?,
        branch.parse().ok()?,
        character.parse().ok()?,
    ))
}

pub(crate) fn owner_branch(
    owner: &str,
) -> Option<(
    lettuce_types::ConversationId,
    lettuce_types::ConversationBranchId,
)> {
    branch_owner(owner).or_else(|| {
        perspective_owner(owner).map(|(conversation, branch, _)| (conversation, branch))
    })
}

pub(crate) fn valid_owner(owner: &str) -> bool {
    match owner.split_once(':') {
        Some(("pool", id)) => id.parse::<lettuce_types::CharacterId>().is_ok(),
        Some(("conversation", _)) => branch_owner(owner).is_some(),
        Some(("perspective", _)) => perspective_owner(owner).is_some(),
        _ => false,
    }
}

pub(crate) fn split_item_id(id: &str) -> Option<(&str, MemoryId)> {
    let (owner, item) = id.split_once('/')?;
    valid_owner(owner).then_some(())?;
    Some((owner, item.parse().ok()?))
}

fn local_space(
    transaction: &Transaction<'_>,
    owner: &str,
) -> Result<Option<MemorySpaceId>, MemoryRepositoryError> {
    let space: Option<String> = transaction
        .query_row(
            &format!("SELECT space_id FROM ({OWNERS}) WHERE owner = ?1"),
            [owner],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    space.map(|id| id.parse().map_err(storage)).transpose()
}

/// Resolves an owner for a write, creating a perspective space's binding when
/// the imported owner arrives before its local binding exists.
fn local_space_for_write(
    transaction: &Transaction<'_>,
    owner: &str,
) -> Result<Option<MemorySpaceId>, MemoryRepositoryError> {
    if let Some(space_id) = local_space(transaction, owner)? {
        return Ok(Some(space_id));
    }
    let Some((conversation_id, branch_id, character_id)) = perspective_owner(owner) else {
        return Ok(None);
    };
    let present: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM conversation_branches
                            WHERE conversation_id = ?1 AND id = ?2)
                AND EXISTS(SELECT 1 FROM characters WHERE id = ?3)",
            params![
                conversation_id.to_string(),
                branch_id.to_string(),
                character_id.to_string()
            ],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if !present {
        return Ok(None);
    }
    memory_adapter::create_perspective_space_in(
        transaction,
        conversation_id,
        branch_id,
        character_id,
    )
    .map(Some)
    .map_err(storage)
}

pub(crate) fn sync_memory_item_ids(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare(&format!(
            "SELECT owners.owner || '/' || item.id FROM memory_items item
               JOIN ({OWNERS}) owners ON owners.space_id = item.space_id
              ORDER BY 1"
        ))?
        .query_map([], |row| row.get(0))?
        .collect()
}

pub(crate) fn sync_memory_summary_owners(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare(&format!(
            "SELECT owners.owner FROM memory_summaries summary
               JOIN ({OWNERS}) owners ON owners.space_id = summary.space_id
              ORDER BY 1"
        ))?
        .query_map([], |row| row.get(0))?
        .collect()
}

fn exchanged_item(item: &MemoryItem) -> MemoryItem {
    MemoryItem {
        short_id: MemoryShortId::new(0).unwrap_or(item.short_id),
        ..item.clone()
    }
}

pub(crate) fn sync_load_memory_item(
    transaction: &Transaction<'_>,
    id: &str,
) -> Result<Option<MemoryItem>, MemoryRepositoryError> {
    let (owner, item_id) = split_item_id(id).ok_or_else(|| storage("invalid memory item id"))?;
    let Some(space_id) = local_space(transaction, owner)? else {
        return Ok(None);
    };
    Ok(memory_adapter::get_item_in(transaction, space_id, item_id)?
        .map(|item| exchanged_item(&item)))
}

/// Writes one synced item into its owner's space: an existing item takes the
/// synced values in place (keeping its local short id and ordinal), a new one
/// takes a free ordinal and its derived short id, or the first free one. A
/// full space waits until a synced deletion or a local trim frees room.
/// Returns `false` for an item id that belongs to another space here.
pub(crate) fn sync_put_memory_item(
    transaction: &Transaction<'_>,
    id: &str,
    item: &MemoryItem,
) -> Result<bool, MemoryRepositoryError> {
    let (owner, item_id) = split_item_id(id).ok_or_else(|| storage("invalid memory item id"))?;
    if item.id != item_id {
        return Err(MemoryRepositoryError::Invalid(
            lettuce_memory::MemoryValidationError::DuplicateItemId,
        ));
    }
    let Some(space_id) = local_space_for_write(transaction, owner)? else {
        return Err(MemoryRepositoryError::NotFound);
    };
    lettuce_memory::MemorySpaceSnapshot {
        id: space_id,
        revision: lettuce_types::Revision::INITIAL,
        items: vec![item.clone()],
    }
    .validate()?;
    let placed: Option<(String, i64, i64, String, Option<u32>)> = transaction
        .query_row(
            "SELECT space_id, ordinal, short_id, text, token_count FROM memory_items WHERE id = ?1",
            [item_id.to_string()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(storage)?;
    let token_count = match &placed {
        Some((_, _, _, text, stored)) if *text == item.text => *stored,
        _ => item.token_count,
    };
    let (ordinal, short_id) = match placed {
        Some((space, _, _, _, _)) if space != space_id.to_string() => return Ok(false),
        Some((_, ordinal, short_id, _, _)) => {
            transaction
                .execute(
                    "DELETE FROM memory_items WHERE space_id = ?1 AND id = ?2",
                    params![space_id.to_string(), item_id.to_string()],
                )
                .map_err(storage)?;
            (
                ordinal,
                u32::try_from(short_id)
                    .ok()
                    .and_then(MemoryShortId::new)
                    .ok_or_else(|| storage("invalid memory short id"))?,
            )
        }
        None => {
            let used =
                |sql: &str| -> Result<std::collections::HashSet<i64>, MemoryRepositoryError> {
                    transaction
                        .prepare(sql)
                        .and_then(|mut statement| {
                            statement
                                .query_map([space_id.to_string()], |row| row.get::<_, i64>(0))?
                                .collect::<rusqlite::Result<std::collections::HashSet<_>>>()
                        })
                        .map_err(storage)
                };
            let ordinals = used("SELECT ordinal FROM memory_items WHERE space_id = ?1")?;
            let short_ids = used("SELECT short_id FROM memory_items WHERE space_id = ?1")?;
            let ordinal = (0..)
                .find(|candidate| !ordinals.contains(candidate))
                .ok_or_else(|| storage("no free memory ordinal"))?;
            let derived = MemoryShortId::derived(item_id);
            let short_id = if short_ids.contains(&i64::from(derived.get())) {
                (0..MemoryShortId::SPACE)
                    .find(|candidate| !short_ids.contains(&i64::from(*candidate)))
                    .and_then(MemoryShortId::new)
                    .ok_or_else(|| storage("no free memory short id"))?
            } else {
                derived
            };
            (ordinal, short_id)
        }
    };
    memory_adapter::insert_item_at(
        transaction,
        space_id,
        ordinal,
        &MemoryItem {
            short_id,
            token_count,
            ..item.clone()
        },
    )?;
    bump_revision(transaction, space_id)?;
    Ok(true)
}

fn bump_revision(
    transaction: &Transaction<'_>,
    space_id: MemorySpaceId,
) -> Result<(), MemoryRepositoryError> {
    transaction
        .execute(
            "UPDATE memory_spaces SET revision = revision + 1 WHERE id = ?1",
            [space_id.to_string()],
        )
        .map_err(storage)?;
    Ok(())
}

pub(crate) fn sync_delete_memory_item(
    transaction: &Transaction<'_>,
    id: &str,
) -> Result<bool, MemoryRepositoryError> {
    let (owner, item_id) = split_item_id(id).ok_or_else(|| storage("invalid memory item id"))?;
    let Some(space_id) = local_space(transaction, owner)? else {
        return Ok(true);
    };
    let removed = transaction
        .execute(
            "DELETE FROM memory_items WHERE space_id = ?1 AND id = ?2",
            params![space_id.to_string(), item_id.to_string()],
        )
        .map_err(storage)?;
    if removed > 0 {
        bump_revision(transaction, space_id)?;
    }
    Ok(true)
}

pub(crate) fn sync_load_memory_summary(
    transaction: &Transaction<'_>,
    owner: &str,
) -> Result<Option<MemorySummary>, MemoryRepositoryError> {
    let Some(space_id) = local_space(transaction, owner)? else {
        return Ok(None);
    };
    Ok(
        memory_adapter::get_summary_in(transaction, space_id)?.map(|summary| MemorySummary {
            space_id: exchanged_space_id(),
            ..summary
        }),
    )
}

/// Replaces the owner's summary once its space and source messages exist.
pub(crate) fn sync_replace_memory_summary(
    transaction: &Transaction<'_>,
    owner: &str,
    summary: &MemorySummary,
) -> Result<(), MemoryRepositoryError> {
    summary.validate()?;
    let Some(space_id) = local_space_for_write(transaction, owner)? else {
        return Err(MemoryRepositoryError::NotFound);
    };
    let branch_present: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM conversation_branches branch
                WHERE branch.id = ?1
                  AND (EXISTS(SELECT 1 FROM conversation_memory_spaces binding
                               WHERE binding.conversation_id = branch.conversation_id
                                 AND binding.branch_id = branch.id
                                 AND binding.space_id = ?2)
                       OR EXISTS(SELECT 1 FROM group_companion_memory_spaces binding
                              WHERE binding.conversation_id = branch.conversation_id
                                AND binding.branch_id = branch.id
                                AND binding.space_id = ?2)))",
            params![summary.branch_id.to_string(), space_id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if !branch_present {
        return Err(MemoryRepositoryError::NotFound);
    }
    for message in &summary.source_message_ids {
        let present: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM conversation_messages message
                    JOIN conversation_branches branch
                      ON branch.conversation_id = message.conversation_id
                    WHERE message.id = ?1 AND branch.id = ?2)",
                params![message.to_string(), summary.branch_id.to_string()],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if !present {
            return Err(MemoryRepositoryError::NotFound);
        }
    }
    if sync_load_memory_summary(transaction, owner)?.as_ref() == Some(summary) {
        return Ok(());
    }
    memory_adapter::replace_summary_in(
        transaction,
        space_id,
        Some(&MemorySummary {
            space_id,
            ..summary.clone()
        }),
    )?;
    bump_revision(transaction, space_id)
}

pub(crate) fn sync_delete_memory_summary(
    transaction: &Transaction<'_>,
    owner: &str,
) -> Result<bool, MemoryRepositoryError> {
    let Some(space_id) = local_space(transaction, owner)? else {
        return Ok(true);
    };
    if memory_adapter::get_summary_in(transaction, space_id)?.is_some() {
        memory_adapter::replace_summary_in(transaction, space_id, None)?;
        bump_revision(transaction, space_id)?;
    }
    Ok(true)
}

pub(crate) fn sync_inherited_summary_owners(
    connection: &Connection,
) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare(&format!(
            "SELECT owners.owner FROM memory_inherited_summaries summary
               JOIN ({OWNERS}) owners ON owners.space_id = summary.space_id
              ORDER BY 1"
        ))?
        .query_map([], |row| row.get(0))?
        .collect()
}

fn branch_space(
    transaction: &Transaction<'_>,
    owner: &str,
) -> Result<Option<(MemorySpaceId, lettuce_types::ConversationBranchId)>, MemoryRepositoryError> {
    let Some((_, branch)) = owner_branch(owner) else {
        return Err(storage("invalid inherited summary owner"));
    };
    Ok(local_space(transaction, owner)?.map(|space| (space, branch)))
}

fn branch_space_for_write(
    transaction: &Transaction<'_>,
    owner: &str,
) -> Result<Option<(MemorySpaceId, lettuce_types::ConversationBranchId)>, MemoryRepositoryError> {
    let Some((_, branch)) = owner_branch(owner) else {
        return Err(storage("invalid inherited summary owner"));
    };
    Ok(local_space_for_write(transaction, owner)?.map(|space| (space, branch)))
}

pub(crate) fn sync_load_inherited_summary(
    transaction: &Transaction<'_>,
    owner: &str,
) -> Result<Option<MemorySummary>, MemoryRepositoryError> {
    let Some((space_id, branch_id)) = branch_space(transaction, owner)? else {
        return Ok(None);
    };
    Ok(
        crate::memory::memory_branch_adapter::load_materialised_summary_in(
            transaction,
            space_id,
            branch_id,
        )
        .map_err(storage)?
        .map(|summary| MemorySummary {
            space_id: exchanged_space_id(),
            ..summary
        }),
    )
}

/// Replaces the branch's inherited summary once its space and source messages exist.
pub(crate) fn sync_replace_inherited_summary(
    transaction: &Transaction<'_>,
    owner: &str,
    summary: &MemorySummary,
) -> Result<(), MemoryRepositoryError> {
    summary.validate()?;
    let Some((space_id, branch_id)) = branch_space_for_write(transaction, owner)? else {
        return Err(MemoryRepositoryError::NotFound);
    };
    let conversation_id = owner_branch(owner)
        .map(|(conversation, _)| conversation)
        .ok_or_else(|| storage("invalid inherited summary owner"))?;
    if !crate::memory::memory_branch_adapter::branch_has_parent(
        transaction,
        conversation_id,
        branch_id,
    )
    .map_err(storage)?
    {
        return Err(MemoryRepositoryError::Invalid(
            lettuce_memory::MemoryValidationError::InvalidSpaceId {
                reason: "inherited summary branch has no parent link to the conversation",
            },
        ));
    }
    for message in &summary.source_message_ids {
        let present: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM conversation_messages WHERE conversation_id = ?1 AND id = ?2)",
                params![conversation_id.to_string(), message.to_string()],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if !present {
            return Err(MemoryRepositoryError::NotFound);
        }
    }
    if sync_load_inherited_summary(transaction, owner)?.as_ref() == Some(summary) {
        return Ok(());
    }
    delete_inherited_rows(transaction, space_id)?;
    crate::memory::memory_branch_adapter::store_materialised_summary_in(
        transaction,
        conversation_id,
        branch_id,
        space_id,
        &MemorySummary {
            space_id,
            branch_id,
            ..summary.clone()
        },
    )
    .map_err(storage)
}

fn delete_inherited_rows(
    transaction: &Transaction<'_>,
    space_id: MemorySpaceId,
) -> Result<(), MemoryRepositoryError> {
    for table in [
        "memory_inherited_summary_source_messages",
        "memory_inherited_summaries",
    ] {
        transaction
            .execute(
                &format!("DELETE FROM {table} WHERE space_id = ?1"),
                [space_id.to_string()],
            )
            .map_err(storage)?;
    }
    Ok(())
}

pub(crate) fn sync_delete_inherited_summary(
    transaction: &Transaction<'_>,
    owner: &str,
) -> Result<bool, MemoryRepositoryError> {
    if let Some((space_id, _)) = branch_space(transaction, owner)? {
        delete_inherited_rows(transaction, space_id)?;
    }
    Ok(true)
}

pub(crate) fn sync_memory_cursor_ids(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare(
            "SELECT 'conversation:' || binding.conversation_id || ':branch:' || branch.id FROM conversation_memory_spaces binding JOIN conversation_branches branch ON branch.conversation_id = binding.conversation_id WHERE binding.pooled = 1 ORDER BY 1",
        )?
        .query_map([], |row| row.get(0))?
        .collect()
}

/// A pool conversation's dynamic-memory cursor from this device's own runs,
/// when it has one. Only run cursors are exchanged, so a cursor received from
/// another device is never echoed back.
pub(crate) fn sync_load_memory_cursor(
    transaction: &Transaction<'_>,
    conversation_id: lettuce_types::ConversationId,
    branch_id: lettuce_types::ConversationBranchId,
) -> Result<Option<u64>, MemoryRepositoryError> {
    let space: Option<String> = transaction
        .query_row(
            "SELECT space_id FROM conversation_memory_spaces
              WHERE conversation_id = ?1 AND pooled = 1",
            [conversation_id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    let Some(space) = space else {
        return Ok(None);
    };
    let cursor = memory_adapter::run_cursor_in(
        transaction,
        space.parse().map_err(storage)?,
        conversation_id,
        branch_id,
    )?;
    Ok((cursor > 0).then_some(cursor))
}

/// Stores the pool cursor another device reported. Pools no longer advance for 1:1 chats, so a report can only be an older stand and never lowers the local one.
pub(crate) fn sync_store_memory_cursor(
    transaction: &Transaction<'_>,
    conversation_id: lettuce_types::ConversationId,
    branch_id: lettuce_types::ConversationBranchId,
    window_end: u64,
) -> Result<(), MemoryRepositoryError> {
    let present: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM conversation_branches WHERE conversation_id = ?1 AND id = ?2)",
            params![conversation_id.to_string(), branch_id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if !present {
        return Err(MemoryRepositoryError::NotFound);
    }
    transaction
        .execute(
            "INSERT INTO memory_synced_cursors (conversation_id, branch_id, window_end) VALUES (?1, ?3, ?2)
             ON CONFLICT(conversation_id, branch_id) DO UPDATE SET window_end = max(window_end, excluded.window_end)",
            params![
                conversation_id.to_string(),
                i64::try_from(window_end).map_err(storage)?,
                branch_id.to_string(),
            ],
        )
        .map_err(storage)?;
    Ok(())
}

pub(crate) fn manual_owner(id: &str) -> Option<(&str, lettuce_types::OperationId)> {
    let (owner, operation) = id.split_once('/')?;
    valid_owner(owner).then_some(())?;
    Some((owner, operation.parse().ok()?))
}

pub(crate) fn sync_manual_edit_ids(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    connection.prepare(&format!("SELECT owners.owner || '/' || edit.id FROM memory_manual_edits edit JOIN ({OWNERS}) owners ON owners.space_id=edit.space_id ORDER BY 1"))?
        .query_map([], |row| row.get(0))?.collect()
}

fn exchanged_manual_record(
    record: &lettuce_memory::MemoryManualEditRecord,
) -> lettuce_memory::MemoryManualEditRecord {
    let mut record = record.clone();
    let history = &mut record.history;
    history.sequence = 1;
    history.space_id = exchanged_space_id();
    history.edit.space_id = exchanged_space_id();
    for item in history
        .before_item
        .iter_mut()
        .chain(history.after_item.iter_mut())
    {
        *item = exchanged_item(item);
    }
    for summary in history
        .before_summary
        .iter_mut()
        .chain(history.after_summary.iter_mut())
    {
        summary.space_id = exchanged_space_id();
    }
    match &mut history.edit.mutation {
        lettuce_memory::MemoryManualMutation::Add { item } => *item = exchanged_item(item),
        lettuce_memory::MemoryManualMutation::Summary {
            summary: Some(summary),
        } => summary.space_id = exchanged_space_id(),
        _ => {}
    }
    record
}

pub(crate) fn sync_load_manual_edit(
    transaction: &Transaction<'_>,
    id: &str,
) -> Result<Option<lettuce_memory::MemoryManualEditRecord>, MemoryRepositoryError> {
    let (owner, operation) = manual_owner(id).ok_or_else(|| storage("invalid manual edit id"))?;
    let Some(space_id) = local_space(transaction, owner)? else {
        return Ok(None);
    };
    let row: Option<(String, Option<i64>)> = transaction
        .query_row(
            "SELECT history_json,undone_at FROM memory_manual_edits WHERE id=?1 AND space_id=?2",
            params![operation.to_string(), space_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(storage)?;
    row.map(|(history, undone_at)| {
        let record = lettuce_memory::MemoryManualEditRecord {
            history: serde_json::from_str(&history).map_err(storage)?,
            undone_at: undone_at.map(lettuce_types::TimestampMillis::new),
        };
        record.history.validate()?;
        Ok(exchanged_manual_record(&record))
    })
    .transpose()
}

pub(crate) fn sync_put_manual_edit(
    transaction: &Transaction<'_>,
    id: &str,
    record: &lettuce_memory::MemoryManualEditRecord,
) -> Result<bool, MemoryRepositoryError> {
    let (owner, operation) = manual_owner(id).ok_or_else(|| storage("invalid manual edit id"))?;
    record.history.validate()?;
    if operation != record.history.edit.id || record != &exchanged_manual_record(record) {
        return Err(MemoryRepositoryError::Conflict);
    }
    let Some(space_id) = local_space_for_write(transaction, owner)? else {
        return Err(MemoryRepositoryError::NotFound);
    };
    let branch_exists: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM conversation_branches WHERE conversation_id=?1 AND id=?2)",
            params![
                record.history.edit.conversation_id.to_string(),
                record.history.edit.branch_id.to_string()
            ],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if !branch_exists {
        return Err(MemoryRepositoryError::NotFound);
    }
    if let Some(anchor) = record.history.anchor_message_id {
        let present: bool = transaction.query_row("SELECT EXISTS(SELECT 1 FROM conversation_messages WHERE conversation_id=?1 AND id=?2)", params![record.history.edit.conversation_id.to_string(),anchor.to_string()], |row| row.get(0)).map_err(storage)?;
        if !present {
            return Err(MemoryRepositoryError::NotFound);
        }
    }
    if let Some(current) = sync_load_manual_edit(transaction, id)? {
        if current.history != record.history {
            return Err(MemoryRepositoryError::Conflict);
        }
        transaction
            .execute(
                "UPDATE memory_manual_edits SET undone_at=?2 WHERE id=?1",
                params![operation.to_string(), record.undone_at.map(|at| at.get())],
            )
            .map_err(storage)?;
        return Ok(true);
    }
    let exists_elsewhere: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM memory_manual_edits WHERE id=?1)",
            [operation.to_string()],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if exists_elsewhere {
        return Err(MemoryRepositoryError::Conflict);
    }
    let mut local = record.clone();
    let history = &mut local.history;
    let sequence: i64 = transaction
        .query_row(
            "SELECT coalesce(max(sequence),0)+1 FROM memory_manual_edits",
            [],
            |row| row.get(0),
        )
        .map_err(storage)?;
    history.sequence = u64::try_from(sequence).map_err(storage)?;
    history.space_id = space_id;
    history.edit.space_id = space_id;
    for summary in history
        .before_summary
        .iter_mut()
        .chain(history.after_summary.iter_mut())
    {
        summary.space_id = space_id;
    }
    if let lettuce_memory::MemoryManualMutation::Summary {
        summary: Some(summary),
    } = &mut history.edit.mutation
    {
        summary.space_id = space_id;
    }
    for item in history
        .before_item
        .iter_mut()
        .chain(history.after_item.iter_mut())
    {
        item.short_id = memory_adapter::get_item_in(transaction, space_id, item.id)?
            .map_or_else(|| MemoryShortId::derived(item.id), |stored| stored.short_id);
    }
    if let lettuce_memory::MemoryManualMutation::Add { item } = &mut history.edit.mutation {
        item.short_id = history
            .after_item
            .as_ref()
            .ok_or(MemoryRepositoryError::Conflict)?
            .short_id;
    }
    crate::memory::memory_manual_adapter::insert_manual_record_in(transaction, &local)?;
    Ok(true)
}

pub(crate) fn sync_delete_manual_edit(
    transaction: &Transaction<'_>,
    id: &str,
) -> Result<(), MemoryRepositoryError> {
    let (owner, operation) = manual_owner(id).ok_or_else(|| storage("invalid manual edit id"))?;
    if let Some(space_id) = local_space(transaction, owner)? {
        transaction
            .execute(
                "DELETE FROM memory_manual_edits WHERE id=?1 AND space_id=?2",
                params![operation.to_string(), space_id.to_string()],
            )
            .map_err(storage)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;
    use lettuce_memory::{MemoryCategory, MemorySpaceSnapshot, Score};
    use lettuce_types::{
        CharacterId, ConversationBranchId, ConversationId, MemoryId, Revision, TimestampMillis,
    };
    use rusqlite::params;

    fn item(id: MemoryId, text: &str) -> MemoryItem {
        MemoryItem {
            id,
            short_id: MemoryShortId::derived(id),
            text: text.to_owned(),
            origin: lettuce_memory::MemoryOrigin::Model,
            category: Some(MemoryCategory::Other),
            source_message_id: None,
            source_role: None,
            observed_at: None,
            observed_time_precision: None,
            superseded_by: None,
            superseded_at: None,
            supersedes: Vec::new(),
            token_count: Some(3),
            is_cold: false,
            is_pinned: false,
            importance: Score::FULL,
            persistence_importance: Score::FULL,
            prompt_importance: Score::FULL,
            volatility: Score::LEGACY_VOLATILITY,
            access_count: 0,
            created_at: TimestampMillis::new(1),
            last_accessed_at: TimestampMillis::new(1),
        }
    }

    fn insert_fixture(
        database: &Database,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        character_id: CharacterId,
    ) {
        let mut connection = database.connection().expect("connection");
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .expect("transaction");
        transaction
            .execute(
                "INSERT INTO characters (
                   id, status, name, normalized_name, profile_json,
                   provenance_json, defaults_json, interaction_mode,
                   memory_policy, voice_autoplay, presentation_json, revision,
                   created_at, updated_at
                 ) VALUES (?1, 'active', 'Member', 'member', '{}', '{}', '{}',
                           'companion', 'manual', 0, '{}', 1, 1, 1)",
                [character_id.to_string()],
            )
            .expect("character");
        transaction
            .execute(
                "INSERT INTO conversations (
                   id, kind, lifecycle, title, active_branch_id, kind_json,
                   revision, created_at, updated_at
                 ) VALUES (?1, 'group', 'active', 'Group', ?2,
                           '{\"format_version\":1}', 1, 1, 1)",
                params![conversation_id.to_string(), branch_id.to_string()],
            )
            .expect("conversation");
        transaction
            .execute(
                "INSERT INTO conversation_branches (
                   conversation_id, id, status, revision, created_at, updated_at
                 ) VALUES (?1, ?2, 'active', 1, 1, 1)",
                params![conversation_id.to_string(), branch_id.to_string()],
            )
            .expect("branch");
        transaction.commit().expect("commit");
    }

    #[test]
    fn perspective_space_items_round_trip_between_databases() {
        let source = Database::open_in_memory().expect("source database");
        let target = Database::open_in_memory().expect("target database");
        let conversation_id = ConversationId::new();
        let branch_id = ConversationBranchId::new();
        let character_id = CharacterId::new();
        insert_fixture(&source, conversation_id, branch_id, character_id);
        insert_fixture(&target, conversation_id, branch_id, character_id);
        let memory = item(MemoryId::new(), "perspective memory");
        let source_space = lettuce_types::MemorySpaceId::new();
        {
            let mut connection = source.connection().expect("source connection");
            let transaction = connection.transaction().expect("source transaction");
            memory_adapter::insert_perspective_space_in(
                &transaction,
                conversation_id,
                branch_id,
                character_id,
                &MemorySpaceSnapshot {
                    id: source_space,
                    revision: Revision::INITIAL,
                    items: vec![memory.clone()],
                },
            )
            .expect("source perspective space");
            transaction.commit().expect("commit source");
        }
        let ids = {
            let connection = source.connection().expect("source connection");
            sync_memory_item_ids(&connection).expect("source item ids")
        };
        let expected_owner =
            format!("perspective:{conversation_id}:branch:{branch_id}:character:{character_id}");
        assert_eq!(ids, vec![format!("{expected_owner}/{}", memory.id)]);
        let loaded = {
            let mut connection = source.connection().expect("source connection");
            let transaction = connection.transaction().expect("source transaction");
            let loaded = sync_load_memory_item(&transaction, &ids[0])
                .expect("load item")
                .expect("synced item");
            transaction.commit().expect("commit source read");
            loaded
        };
        {
            let mut connection = target.connection().expect("target connection");
            let transaction = connection.transaction().expect("target transaction");
            assert!(
                sync_put_memory_item(&transaction, &ids[0], &loaded).expect("put imported item")
            );
            transaction.commit().expect("commit target");
        }
        let connection = target.connection().expect("target connection");
        let binding: (String, String) = connection
            .query_row(
                "SELECT character_id, space_id FROM group_companion_memory_spaces
                  WHERE conversation_id = ?1 AND branch_id = ?2",
                params![conversation_id.to_string(), branch_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("imported perspective binding");
        assert_eq!(binding.0, character_id.to_string());
        let text: String = connection
            .query_row(
                "SELECT text FROM memory_items WHERE space_id = ?1 AND id = ?2",
                params![binding.1, memory.id.to_string()],
                |row| row.get(0),
            )
            .expect("imported item");
        assert_eq!(text, memory.text);
    }

    #[test]
    fn a_synced_memory_cursor_never_lowers_the_local_one() {
        let database = Database::open_in_memory().expect("database");
        let conversation_id = ConversationId::new();
        let branch_id = ConversationBranchId::new();
        insert_fixture(&database, conversation_id, branch_id, CharacterId::new());
        let mut connection = database.connection().expect("connection");
        let transaction = connection.transaction().expect("transaction");
        transaction
            .execute(
                "INSERT INTO memory_synced_cursors (conversation_id, branch_id, window_end) VALUES (?1, ?2, 40)",
                params![conversation_id.to_string(), branch_id.to_string()],
            )
            .expect("local cursor");
        let stored = |transaction: &rusqlite::Transaction<'_>| -> i64 {
            transaction
                .query_row(
                    "SELECT window_end FROM memory_synced_cursors WHERE conversation_id = ?1 AND branch_id = ?2",
                    params![conversation_id.to_string(), branch_id.to_string()],
                    |row| row.get(0),
                )
                .expect("cursor")
        };
        sync_store_memory_cursor(&transaction, conversation_id, branch_id, 20).expect("older report");
        assert_eq!(stored(&transaction), 40);
        sync_store_memory_cursor(&transaction, conversation_id, branch_id, 55).expect("newer report");
        assert_eq!(stored(&transaction), 55);
    }
}
