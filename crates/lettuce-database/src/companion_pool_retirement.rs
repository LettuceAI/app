//! Migration 0073: the companion memory pools and the character-wide Souls go.
//!
//! Migrations 0067, 0070 and 0071 handed every chat its own copy, and no chat reads or
//! writes the shared originals any more. This step deletes them with everything recorded in
//! a pool, the tables and columns that only served sharing, and makes the database refuse a
//! pooled binding from now on.
//!
//! A chat whose companion did not share its memory, and one whose pool runs could not be
//! moved, loses the runs it still has in the pool; their ids are logged. The pool of a chat
//! that could not even take the memories along is kept, unread.
//!
//! The migration never stops the start over stored rows: what cannot be carried over or
//! deleted is logged and stays, and nothing reads it ([`PARKED_SPACES`]). A restore or an
//! import fails instead and takes everything back.
//!
//! Data written before the split (older backups, the old app) still arrives shared.
//! [`PoolStaging`] lets the same migration steps hand out its shares: for the length of one
//! transaction the pools live in temporary tables, and closing it runs the same clean-up.

use lettuce_transfer::{BackupMemoryProjection, BackupMemorySpace};
use lettuce_types::CharacterId;
use rusqlite::{Transaction, params};

use crate::DatabaseError;
use crate::companion_chat_state_migration::sharing_in;

/// Stable identity for the migration ledger; bump only on a deliberate change to what this routine produces.
pub(crate) const TAG: &str = "companion-memory-pool-retirement-v1";

/// Spaces migration 0073 had to leave behind: they belong to no chat and are neither read nor exported.
pub(crate) const PARKED_SPACES: &str = "(SELECT parked.id FROM memory_spaces parked
    WHERE parked.id NOT IN (
        SELECT space_id FROM conversation_memory_spaces WHERE pooled = 0
        UNION ALL SELECT space_id FROM group_companion_memory_spaces))";

/// The rows of a pool, children before parents: POOLS are the pools to delete, RUNS the runs made in them, KEPT the pools that stay.
const POOL_ROWS: [(&str, &str); 25] = [
    (
        "companion_consolidation_runs",
        "growth_job_id IN (SELECT job_id FROM companion_growth_runs WHERE memory_run_id IN RUNS
            OR memory_attempt_id IN (SELECT id FROM dynamic_memory_run_attempts WHERE run_id IN RUNS))",
    ),
    (
        "companion_growth_runs",
        "memory_run_id IN RUNS
            OR memory_attempt_id IN (SELECT id FROM dynamic_memory_run_attempts WHERE run_id IN RUNS)",
    ),
    (
        "memory_summary_unit_inputs",
        "parent_id IN (SELECT id FROM memory_summary_units WHERE space_id IN POOLS OR created_by_run_id IN RUNS)
            OR child_id IN (SELECT id FROM memory_summary_units WHERE space_id IN POOLS OR created_by_run_id IN RUNS)",
    ),
    (
        "memory_summary_unit_embeddings",
        "unit_id IN (SELECT id FROM memory_summary_units WHERE space_id IN POOLS OR created_by_run_id IN RUNS)",
    ),
    ("memory_summary_units", "space_id IN POOLS OR created_by_run_id IN RUNS"),
    ("dynamic_memory_changed_items", "run_id IN RUNS"),
    ("dynamic_memory_duplicate_consolidations", "run_id IN RUNS"),
    ("dynamic_memory_background_tool_results", "run_id IN RUNS"),
    ("dynamic_memory_background_round_settlements", "run_id IN RUNS OR space_id IN POOLS"),
    ("dynamic_memory_admitted_tool_calls", "run_id IN RUNS"),
    ("dynamic_memory_inference_rounds", "run_id IN RUNS"),
    ("dynamic_memory_summary_checkpoints", "run_id IN RUNS OR space_id IN POOLS"),
    ("dynamic_memory_run_source_messages", "run_id IN RUNS"),
    (
        "dynamic_memory_run_attempts",
        "run_id IN RUNS AND NOT EXISTS (
            SELECT 1 FROM dynamic_memory_run_attempts AS child
             WHERE child.retry_parent_id = dynamic_memory_run_attempts.id)",
    ),
    (
        "dynamic_memory_suffix_rewinds",
        "space_id IN POOLS OR invalid_run_id IN RUNS OR restored_summary_run_id IN RUNS",
    ),
    (
        "dynamic_memory_cycle_reverts",
        "space_id IN POOLS OR run_id IN RUNS OR restored_summary_run_id IN RUNS",
    ),
    ("memory_manual_edits", "space_id IN POOLS"),
    ("memory_error_dismissals", "space_id IN POOLS"),
    ("dynamic_memory_runs", "id IN RUNS"),
    (
        "memory_retrieval_accesses",
        "space_id IN POOLS OR EXISTS (
            SELECT 1 FROM conversation_memory_spaces binding
             WHERE binding.conversation_id = memory_retrieval_accesses.conversation_id
               AND binding.space_id = memory_retrieval_accesses.space_id AND binding.pooled = 1
               AND binding.space_id NOT IN KEPT)",
    ),
    ("memory_inherited_summary_source_messages", "space_id IN POOLS"),
    ("memory_inherited_summaries", "space_id IN POOLS"),
    ("memory_summary_source_messages", "space_id IN POOLS"),
    ("memory_summaries", "space_id IN POOLS"),
    ("conversation_memory_spaces", "(pooled = 1 AND space_id NOT IN KEPT) OR space_id IN POOLS"),
];

/// The memories themselves, once nothing recorded in the pool points at them.
const POOL_CONTENT: [(&str, &str); 4] = [
    ("companion_memory_pools", "1 = 1"),
    ("memory_embedding_projections", "space_id IN POOLS"),
    ("memory_items", "space_id IN POOLS"),
    ("memory_spaces", "id IN POOLS"),
];

/// The Soul a character shared across its chats, children before parents.
const SHARED_SOUL_TABLES: [&str; 5] = [
    "companion_soul_apply_receipts",
    "companion_soul_fact_supersedes",
    "companion_soul_fact_sources",
    "companion_soul_facts",
    "companion_soul_states",
];

/// Sync named a pool's memory by its character; no device exchanges it or its cursor any more.
const FORGET_POOL_SYNC: &str = "
DELETE FROM sync_deleted_entities WHERE entity_id LIKE 'pool:%' OR entity_kind = 'memory_cursor';
DROP TRIGGER IF EXISTS sync_conflicts_no_delete;
DELETE FROM sync_conflicts WHERE entity_id LIKE 'pool:%' OR entity_kind = 'memory_cursor';
CREATE TRIGGER sync_conflicts_no_delete
BEFORE DELETE ON sync_conflicts
BEGIN
    SELECT RAISE(ABORT, 'sync conflicts are durable');
END;
DELETE FROM sync_carried_conflicts WHERE entity_id LIKE 'pool:%' OR entity_kind = 'memory_cursor';
DELETE FROM sync_deferred_changes WHERE entity_id LIKE 'pool:%' OR entity_kind = 'memory_cursor';
DELETE FROM purge_notices
 WHERE entity_kind = 'sync_entity'
   AND (entity_id LIKE 'memory%/pool:%' OR entity_id LIKE 'memory_cursor/%');
";

const RETIRE_SCHEMA: &str = "
DROP TRIGGER IF EXISTS dynamic_memory_run_space_guard;
DROP TRIGGER IF EXISTS conversation_memory_spaces_own_guard;
DROP TRIGGER IF EXISTS conversation_memory_spaces_pool_guard;
DROP TRIGGER IF EXISTS sync_deleted_memory_items;
DROP INDEX IF EXISTS conversation_memory_spaces_pool_idx;
DROP TABLE companion_memory_pools;
CREATE TRIGGER dynamic_memory_run_space_guard
BEFORE INSERT ON dynamic_memory_runs
WHEN NOT EXISTS (
    SELECT 1 FROM conversation_memory_spaces binding
    WHERE binding.conversation_id = NEW.conversation_id AND binding.space_id = NEW.space_id
      AND binding.branch_id = NEW.branch_id AND binding.pooled = 0
)
BEGIN SELECT RAISE(ABORT, 'dynamic-memory run memory-space ownership mismatch'); END;
CREATE TRIGGER conversation_memory_spaces_own_guard
BEFORE INSERT ON conversation_memory_spaces
WHEN EXISTS (SELECT 1 FROM conversation_memory_spaces WHERE space_id = NEW.space_id)
BEGIN
    SELECT RAISE(ABORT, 'a conversation owns its memory space alone');
END;
CREATE TRIGGER conversation_memory_spaces_unpooled_insert
BEFORE INSERT ON conversation_memory_spaces
WHEN NEW.pooled <> 0
BEGIN
    SELECT RAISE(ABORT, 'memory is never shared across conversations');
END;
CREATE TRIGGER conversation_memory_spaces_unpooled_update
BEFORE UPDATE OF pooled ON conversation_memory_spaces
WHEN NEW.pooled <> 0
BEGIN
    SELECT RAISE(ABORT, 'memory is never shared across conversations');
END;
CREATE TRIGGER sync_deleted_memory_items
AFTER DELETE ON memory_items
WHEN EXISTS (SELECT 1 FROM conversation_memory_spaces WHERE space_id = OLD.space_id AND pooled = 0)
BEGIN
    INSERT INTO sync_deleted_entities (entity_kind, entity_id, deleted_at)
    VALUES ('memory_item', (
     SELECT 'conversation:' || conversation_id || ':branch:' || branch_id FROM conversation_memory_spaces
      WHERE space_id = OLD.space_id AND pooled = 0
     LIMIT 1) || '/' || OLD.id, CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER))
    ON CONFLICT(entity_kind, entity_id) DO NOTHING;
END;
ALTER TABLE groups DROP COLUMN companion_personal_memories;
ALTER TABLE groups DROP COLUMN companion_memory_write_back;
ALTER TABLE conversation_settings DROP COLUMN companion_personal_memories;
ALTER TABLE conversation_settings DROP COLUMN companion_memory_write_back;
";

/// What forbids a pool once this step ran; lifted while older data is staged and restored verbatim.
const STAGING_GUARDS: [&str; 4] = [
    "dynamic_memory_run_space_guard",
    "conversation_memory_spaces_own_guard",
    "conversation_memory_spaces_unpooled_insert",
    "conversation_memory_spaces_unpooled_update",
];

/// The staged tables and the guards as they stood while pools existed.
const OPEN_STAGING: &str = "
CREATE TEMP TABLE companion_memory_pools (
    character_id TEXT PRIMARY KEY,
    space_id TEXT NOT NULL UNIQUE
) STRICT;
CREATE TEMP TABLE companion_memory_switches (
    owner_id TEXT PRIMARY KEY,
    personal_memories INTEGER
) STRICT;
CREATE TRIGGER staged_memory_run_space_guard
BEFORE INSERT ON dynamic_memory_runs
WHEN NOT EXISTS (
    SELECT 1 FROM conversation_memory_spaces binding
    WHERE binding.conversation_id = NEW.conversation_id AND binding.space_id = NEW.space_id
      AND (binding.pooled = 1 OR binding.branch_id = NEW.branch_id)
)
BEGIN SELECT RAISE(ABORT, 'dynamic-memory run memory-space ownership mismatch'); END;
CREATE TRIGGER staged_memory_space_own_guard
BEFORE INSERT ON conversation_memory_spaces
WHEN NEW.pooled = 0 AND EXISTS (
    SELECT 1 FROM conversation_memory_spaces WHERE space_id = NEW.space_id
)
BEGIN
    SELECT RAISE(ABORT, 'a conversation owns its memory space alone');
END;
";

const CLOSE_STAGING: &str = "
DROP TRIGGER staged_memory_run_space_guard;
DROP TRIGGER staged_memory_space_own_guard;
DROP TABLE temp.companion_memory_pools;
DROP TABLE temp.companion_memory_switches;
";

fn storage(error: impl std::fmt::Debug) -> DatabaseError {
    DatabaseError::DataMigration(format!("{error:?}"))
}

pub(crate) fn run(transaction: &Transaction<'_>) -> Result<(), DatabaseError> {
    clear_shared_in(transaction, OnFailure::Leave)?;
    OnFailure::Leave.attempt(
        transaction,
        "the sync records of the pools stay",
        "",
        || transaction.execute_batch(FORGET_POOL_SYNC).map_err(storage),
    )?;
    // The switches said what a chat shared; nothing reads them past this point.
    OnFailure::Leave.attempt(transaction, "the former sharing switches stay", "", || {
        transaction
            .execute(
                "UPDATE characters
                    SET defaults_json = json_remove(defaults_json,
                          '$.value.companion_soul.shareMemoryAcrossChats',
                          '$.value.companion_soul.shareSoulGrowthAcrossChats')
                  WHERE CASE WHEN json_valid(defaults_json)
                             THEN json_type(defaults_json, '$.value.companion_soul.shareMemoryAcrossChats') IS NOT NULL
                               OR json_type(defaults_json, '$.value.companion_soul.shareSoulGrowthAcrossChats') IS NOT NULL
                             ELSE 0 END",
                [],
            )
            .map(|_| ())
            .map_err(storage)
    })?;
    transaction.execute_batch(RETIRE_SCHEMA).map_err(storage)
}

/// What a step that cannot be done means: a restore or an import stops, the migration logs it and leaves the rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnFailure {
    Stop,
    Leave,
}

impl OnFailure {
    /// Runs one step; under [`Self::Leave`] a failed one is undone and logged with the ids it was about.
    fn attempt(
        self,
        transaction: &Transaction<'_>,
        stays: &str,
        ids: &str,
        step: impl FnOnce() -> Result<(), DatabaseError>,
    ) -> Result<(), DatabaseError> {
        if self == Self::Stop {
            return step();
        }
        transaction
            .execute_batch("SAVEPOINT pool_retirement")
            .map_err(storage)?;
        match step() {
            Ok(()) => transaction
                .execute_batch("RELEASE pool_retirement")
                .map_err(storage),
            Err(error) => {
                tracing::warn!(?error, ids, "{stays}");
                transaction
                    .execute_batch("ROLLBACK TO pool_retirement; RELEASE pool_retirement")
                    .map_err(storage)
            }
        }
    }
}

/// Keeps the pool of a chat that could not take its memories along, or every pool, from being deleted in this transaction.
pub(crate) fn keep_pools_in(
    transaction: &Transaction<'_>,
    conversation: Option<&str>,
) -> Result<(), DatabaseError> {
    open_kept_pools(transaction)?;
    transaction
        .execute(
            "INSERT OR IGNORE INTO temp.companion_memory_kept_pools (space_id)
             SELECT space_id FROM conversation_memory_spaces
              WHERE pooled = 1 AND (?1 IS NULL OR conversation_id = ?1)
             UNION SELECT space_id FROM companion_memory_pools WHERE ?1 IS NULL",
            [conversation],
        )
        .map_err(storage)?;
    Ok(())
}

/// Keeps the pool of a character whose memories a group chat could not take along from being deleted in this transaction.
pub(crate) fn keep_pool_of_in(
    transaction: &Transaction<'_>,
    character: &str,
) -> Result<(), DatabaseError> {
    open_kept_pools(transaction)?;
    transaction
        .execute(
            "INSERT OR IGNORE INTO temp.companion_memory_kept_pools (space_id)
             SELECT space_id FROM companion_memory_pools WHERE character_id = ?1",
            [character],
        )
        .map_err(storage)?;
    Ok(())
}

fn open_kept_pools(transaction: &Transaction<'_>) -> Result<(), DatabaseError> {
    transaction
        .execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS companion_memory_kept_pools (space_id TEXT PRIMARY KEY) STRICT",
        )
        .map_err(storage)
}

/// The pools named by [`keep_pools_in`] and [`keep_pool_of_in`]; the note ends with this read.
fn take_kept_pools(transaction: &Transaction<'_>) -> Result<String, DatabaseError> {
    let noted: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_temp_master WHERE name = 'companion_memory_kept_pools')",
            [],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if !noted {
        return Ok("[]".to_owned());
    }
    let kept = json_list(
        transaction,
        "SELECT space_id FROM temp.companion_memory_kept_pools ORDER BY space_id",
        [],
    )?;
    transaction
        .execute_batch("DROP TABLE temp.companion_memory_kept_pools")
        .map_err(storage)?;
    Ok(kept)
}

/// Why a chat still has runs in a pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Leftover {
    /// The companion did not share its memory, so the chat never took the pool along.
    NotShared,
    /// The runs could not be moved to the chat.
    NotMoved,
}

#[derive(Debug, PartialEq, Eq)]
struct LeftoverRuns {
    conversation: String,
    reason: Leftover,
    runs: Vec<String>,
}

/// Deletes every pool with all that was recorded in it and every character-wide Soul; needs the table of pools, staged or stored.
fn clear_shared_in(
    transaction: &Transaction<'_>,
    on_failure: OnFailure,
) -> Result<(), DatabaseError> {
    let kept = take_kept_pools(transaction)?;
    if kept != "[]" {
        if on_failure == OnFailure::Stop {
            return Err(storage(
                "a chat could not take its companion's memories along",
            ));
        }
        tracing::warn!(pools = %kept, "companion pools are kept because a chat could not take their memories along");
    }
    let listed = json_list(
        transaction,
        // A space a chat or a group member owns is never taken for a pool.
        "SELECT space_id FROM (
            SELECT space_id FROM companion_memory_pools
            UNION SELECT space_id FROM conversation_memory_spaces WHERE pooled = 1)
          WHERE space_id NOT IN (SELECT space_id FROM conversation_memory_spaces WHERE pooled = 0)
            AND space_id NOT IN (SELECT space_id FROM group_companion_memory_spaces)",
        [],
    );
    match listed {
        Ok(pools) => clear_pools(transaction, &pools, &kept, on_failure)?,
        Err(error) if on_failure == OnFailure::Stop => return Err(error),
        Err(error) => tracing::warn!(?error, "the companion pools stay: they could not be listed"),
    }
    on_failure.attempt(
        transaction,
        "the Souls shared by a character's chats stay",
        "",
        || {
            authorized(transaction, "[]", || {
                for table in SHARED_SOUL_TABLES {
                    transaction
                        .execute(&format!("DELETE FROM {table} WHERE scope = ''"), [])
                        .map_err(storage)?;
                }
                Ok(())
            })
        },
    )
}

fn clear_pools(
    transaction: &Transaction<'_>,
    pools: &str,
    kept: &str,
    on_failure: OnFailure,
) -> Result<(), DatabaseError> {
    let about = |sql: &str| {
        json_list(transaction, sql, [pools]).unwrap_or_else(|_| format!("pools {pools}"))
    };
    on_failure.attempt(
        transaction,
        "dismissed memory errors of the pools were not carried over",
        &about("SELECT job_id FROM memory_error_dismissals WHERE space_id IN (SELECT value FROM json_each(?1))"),
        || keep_dismissals(transaction, pools),
    )?;
    keep_user_summaries(transaction, pools, on_failure)?;
    on_failure.attempt(
        transaction,
        "the sources of Soul facts were not renamed to the chats' own memories",
        &about(
            "SELECT DISTINCT source.scope || '/' || source.fact_id FROM companion_soul_fact_sources source
               JOIN memory_items item ON item.id = source.memory_id
              WHERE source.scope <> '' AND item.space_id IN (SELECT value FROM json_each(?1))",
        ),
        || rename_soul_sources(transaction, pools),
    )?;
    on_failure.attempt(
        transaction,
        "the companion pools stay with all that was recorded in them",
        pools,
        || delete_pools(transaction, pools, kept, on_failure),
    )
}

fn delete_pools(
    transaction: &Transaction<'_>,
    pools: &str,
    kept: &str,
    on_failure: OnFailure,
) -> Result<(), DatabaseError> {
    let pools = json_list(
        transaction,
        "SELECT value FROM json_each(?1) WHERE value NOT IN (SELECT value FROM json_each(?2))",
        [pools, kept],
    )?;
    let runs = json_list(
        transaction,
        "SELECT id FROM dynamic_memory_runs WHERE space_id IN (SELECT value FROM json_each(?1))",
        [&pools],
    )?;
    let leftovers = leftover_runs(transaction, &runs).unwrap_or_else(|error| {
        tracing::warn!(
            ?error,
            runs,
            "memory runs left in a companion's pool could not be told apart"
        );
        Vec::new()
    });
    // With foreign keys off, as in an upgrade that rebuilds tables, a row left without its parent shows only here.
    let before = match on_failure {
        OnFailure::Leave => violations(transaction)?,
        OnFailure::Stop => 0,
    };
    authorized(transaction, &pools, || {
        for (table, rows) in POOL_ROWS.iter().chain(&POOL_CONTENT) {
            let sql = format!(
                "DELETE FROM {table} WHERE (?1 IS NOT NULL OR ?2 IS NOT NULL OR ?3 IS NOT NULL) AND ({})",
                rows.replace("POOLS", "(SELECT value FROM json_each(?1))")
                    .replace("RUNS", "(SELECT value FROM json_each(?2))")
                    .replace("KEPT", "(SELECT value FROM json_each(?3))")
            );
            // An attempt can retry another one, so those go from the latest back.
            while transaction
                .execute(&sql, params![pools, runs, kept])
                .map_err(storage)?
                > 0
                && *table == "dynamic_memory_run_attempts"
            {}
        }
        Ok(())
    })?;
    if on_failure == OnFailure::Leave && violations(transaction)? > before {
        return Err(storage("deleting the pools left a foreign key violation"));
    }
    for leftover in leftovers {
        tracing::warn!(
            conversation = %leftover.conversation,
            reason = ?leftover.reason,
            count = leftover.runs.len(),
            runs = ?leftover.runs,
            "memory runs left in a companion's pool were deleted with it"
        );
    }
    Ok(())
}

/// The rows are named exactly, so every owner may be authorized; a missing one would stop the deletion.
fn authorized(
    transaction: &Transaction<'_>,
    spaces: &str,
    delete: impl FnOnce() -> Result<(), DatabaseError>,
) -> Result<(), DatabaseError> {
    transaction
        .execute(
            "INSERT OR IGNORE INTO purge_authorizations (owner_id)
             SELECT value FROM json_each(?1)
             UNION SELECT id FROM conversations UNION SELECT id FROM characters",
            [spaces],
        )
        .map_err(storage)?;
    delete()?;
    transaction
        .execute("DELETE FROM purge_authorizations", [])
        .map_err(storage)?;
    Ok(())
}

fn violations(transaction: &Transaction<'_>) -> Result<usize, DatabaseError> {
    let mut statement = transaction
        .prepare("PRAGMA foreign_key_check")
        .map_err(storage)?;
    let mut rows = statement.query([]).map_err(storage)?;
    let mut count = 0;
    while rows.next().map_err(storage)?.is_some() {
        count += 1;
    }
    Ok(count)
}

fn json_list(
    transaction: &Transaction<'_>,
    sql: &str,
    parameters: impl rusqlite::Params,
) -> Result<String, DatabaseError> {
    let ids = transaction
        .prepare(sql)
        .and_then(|mut statement| {
            statement
                .query_map(parameters, |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(storage)?;
    serde_json::to_string(&ids).map_err(storage)
}

fn leftover_runs(
    transaction: &Transaction<'_>,
    runs: &str,
) -> Result<Vec<LeftoverRuns>, DatabaseError> {
    let rows = transaction
        .prepare(
            "SELECT run.conversation_id, run.id,
                    COALESCE(
                      (SELECT character_id FROM companion_session_states
                        WHERE conversation_id = run.conversation_id),
                      (SELECT character_id FROM companion_memory_pools WHERE space_id = run.space_id))
               FROM dynamic_memory_runs run
              WHERE run.id IN (SELECT value FROM json_each(?1))
              ORDER BY run.conversation_id, run.created_at, run.id",
        )
        .and_then(|mut statement| {
            statement
                .query_map([runs], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(storage)?;
    let mut leftovers = Vec::<LeftoverRuns>::new();
    for (conversation, run, character) in rows {
        match leftovers.last_mut() {
            Some(last) if last.conversation == conversation => last.runs.push(run),
            _ => leftovers.push(LeftoverRuns {
                reason: match character {
                    Some(character) if !sharing_in(transaction, &character).memory => {
                        Leftover::NotShared
                    }
                    _ => Leftover::NotMoved,
                },
                conversation,
                runs: vec![run],
            }),
        }
    }
    Ok(leftovers)
}

/// A failure the user dismissed while its run was in the pool stays dismissed on the space the run moved to.
fn keep_dismissals(transaction: &Transaction<'_>, pools: &str) -> Result<(), DatabaseError> {
    transaction
        .execute(
            "INSERT OR IGNORE INTO memory_error_dismissals (space_id, job_id, dismissed_at)
             SELECT run.space_id, dismissal.job_id, dismissal.dismissed_at
               FROM memory_error_dismissals dismissal
               JOIN dynamic_memory_run_attempts attempt ON attempt.job_id = dismissal.job_id
               JOIN dynamic_memory_runs run ON run.id = attempt.run_id
              WHERE dismissal.space_id IN (SELECT value FROM json_each(?1))
                AND run.space_id NOT IN (SELECT value FROM json_each(?1))",
            [pools],
        )
        .map_err(storage)?;
    Ok(())
}

/// A summary the user wrote in the pool replaces an older one of the model in the space of the chat it belongs to; migration 0067 left a summary the chat already had in place.
fn keep_user_summaries(
    transaction: &Transaction<'_>,
    pools: &str,
    on_failure: OnFailure,
) -> Result<(), DatabaseError> {
    let kept = transaction
        .prepare(
            "SELECT summary.space_id, own.space_id, session.character_id,
                    summary.conversation_id, summary.branch_id
               FROM memory_summaries summary
               JOIN conversation_memory_spaces binding
                 ON binding.conversation_id = summary.conversation_id
                AND binding.branch_id = summary.branch_id AND binding.pooled = 0
               JOIN memory_summaries own ON own.space_id = binding.space_id
               JOIN companion_session_states session
                 ON session.conversation_id = summary.conversation_id
              WHERE summary.space_id IN (SELECT value FROM json_each(?1))
                AND summary.origin = 'user' AND own.origin <> 'user'
                AND own.updated_at < summary.updated_at",
        )
        .and_then(|mut statement| {
            statement
                .query_map([pools], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(storage);
    let kept = match kept {
        Err(error) if on_failure == OnFailure::Leave => {
            tracing::warn!(
                ?error,
                pools,
                "summaries written by the user in a pool were not carried over"
            );
            return Ok(());
        }
        kept => kept?,
    };
    for (pool, own, character, conversation, branch) in kept {
        if !sharing_in(transaction, &character).memory {
            continue;
        }
        on_failure.attempt(
            transaction,
            "a summary written by the user in a pool was not carried over to its chat",
            &conversation,
            || keep_user_summary(transaction, &pool, &own, &conversation, &branch),
        )?;
    }
    Ok(())
}

fn keep_user_summary(
    transaction: &Transaction<'_>,
    pool: &str,
    own: &str,
    conversation: &str,
    branch: &str,
) -> Result<(), DatabaseError> {
    // A summary of the user covers no messages, so the progress of the replaced one is kept beside it.
    let cursor = crate::memory::memory_adapter::summary_cursor_in(
        transaction,
        own.parse().map_err(storage)?,
        conversation.parse().map_err(storage)?,
        branch.parse().map_err(storage)?,
    )
    .map_err(storage)?;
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
    transaction
        .execute(
            "DELETE FROM memory_summary_source_messages WHERE space_id = ?1",
            [own],
        )
        .map_err(storage)?;
    transaction
        .execute(
            "UPDATE memory_summaries
                SET (origin, text, token_count, window_start, window_end, updated_at) =
                    (SELECT origin, text, token_count, window_start, window_end, updated_at
                       FROM memory_summaries WHERE space_id = ?1)
              WHERE space_id = ?2",
            [pool, own],
        )
        .map_err(storage)?;
    Ok(())
}

/// A chat's Soul fact that still names a pool memory names the chat's own copy of it, the active branch's first.
fn rename_soul_sources(transaction: &Transaction<'_>, pools: &str) -> Result<(), DatabaseError> {
    const COPY: &str = "SELECT own.id
           FROM memory_items pooled
           JOIN memory_items own ON own.text = pooled.text
           JOIN (SELECT conversation_id, branch_id, space_id, NULL AS character_id
                   FROM conversation_memory_spaces WHERE pooled = 0
                 UNION ALL
                 SELECT conversation_id, branch_id, space_id, character_id
                   FROM group_companion_memory_spaces) space ON space.space_id = own.space_id
           JOIN conversations chat ON chat.id = space.conversation_id
          WHERE pooled.id = companion_soul_fact_sources.memory_id
            AND pooled.space_id IN (SELECT value FROM json_each(?1))
            AND space.conversation_id = companion_soul_fact_sources.scope
            AND COALESCE(space.character_id, companion_soul_fact_sources.character_id)
                = companion_soul_fact_sources.character_id
          ORDER BY space.branch_id = chat.active_branch_id DESC, space.character_id IS NULL, own.id
          LIMIT 1";
    transaction
        .execute(
            &format!(
                "UPDATE companion_soul_fact_sources SET memory_id = ({COPY})
                  WHERE scope <> '' AND EXISTS ({COPY})"
            ),
            [pools],
        )
        .map_err(storage)?;
    Ok(())
}

/// Pools and sharing switches of older data for the length of one transaction; a transaction that fails takes all of it back.
pub(crate) struct PoolStaging {
    guards: Vec<String>,
}

impl PoolStaging {
    pub(crate) fn open(transaction: &Transaction<'_>) -> Result<Self, DatabaseError> {
        let mut guards = Vec::with_capacity(STAGING_GUARDS.len());
        for name in STAGING_GUARDS {
            let sql: String = transaction
                .query_row(
                    "SELECT sql FROM main.sqlite_master WHERE type = 'trigger' AND name = ?1",
                    [name],
                    |row| row.get(0),
                )
                .map_err(storage)?;
            transaction
                .execute_batch(&format!("DROP TRIGGER {name}"))
                .map_err(storage)?;
            guards.push(sql);
        }
        transaction.execute_batch(OPEN_STAGING).map_err(storage)?;
        Ok(Self { guards })
    }

    /// States whether a group, or a group chat of its own, read its members' pools.
    pub(crate) fn state_personal_memories(
        &self,
        transaction: &Transaction<'_>,
        owner: &str,
        personal_memories: Option<bool>,
    ) -> Result<(), DatabaseError> {
        transaction
            .execute(
                "INSERT OR REPLACE INTO companion_memory_switches (owner_id, personal_memories)
                 VALUES (?1, ?2)",
                params![owner, personal_memories],
            )
            .map_err(storage)?;
        Ok(())
    }

    /// Writes a pool with its memories and binds the conversations that shared it; they must be stored already.
    pub(crate) fn insert_pool(
        &self,
        transaction: &Transaction<'_>,
        character: CharacterId,
        snapshot: &lettuce_memory::MemorySpaceSnapshot,
        shared: Option<&BackupMemorySpace>,
        projections: &[BackupMemoryProjection],
    ) -> Result<(), DatabaseError> {
        snapshot.validate().map_err(storage)?;
        let space = snapshot.id.to_string();
        transaction
            .execute(
                "INSERT INTO memory_spaces (id, revision) VALUES (?1, ?2)",
                params![
                    space,
                    i64::try_from(snapshot.revision.get()).map_err(storage)?
                ],
            )
            .map_err(storage)?;
        transaction
            .execute(
                "INSERT INTO companion_memory_pools (character_id, space_id) VALUES (?1, ?2)",
                params![character.to_string(), space],
            )
            .map_err(storage)?;
        crate::memory::memory_adapter::insert_items(transaction, snapshot.id, &snapshot.items)
            .map_err(storage)?;
        crate::conversation::conversation_history_writer::insert_projections_in(
            transaction,
            snapshot.id,
            projections,
        )
        .map_err(storage)?;
        let Some(shared) = shared else {
            return Ok(());
        };
        for conversation in
            std::iter::once(&shared.conversation_id).chain(&shared.shared_conversation_ids)
        {
            let bound = transaction
                .execute(
                    "INSERT INTO conversation_memory_spaces (conversation_id, branch_id, space_id, pooled)
                     SELECT conversation_id, id, ?2, 1 FROM conversation_branches
                      WHERE conversation_id = ?1 AND parent_branch_id IS NULL",
                    params![conversation.to_string(), space],
                )
                .map_err(storage)?;
            if bound != 1 {
                return Err(storage("a pool names a conversation without a root branch"));
            }
        }
        if let Some(summary) = &shared.summary {
            crate::memory::memory_adapter::replace_summary_in(
                transaction,
                snapshot.id,
                Some(summary),
            )
            .map_err(storage)?;
        }
        Ok(())
    }

    /// Removes everything staged once each chat has its share, and puts the schema back as it was.
    pub(crate) fn close(self, transaction: &Transaction<'_>) -> Result<(), DatabaseError> {
        clear_shared_in(transaction, OnFailure::Stop)?;
        transaction.execute_batch(CLOSE_STAGING).map_err(storage)?;
        for sql in self.guards {
            transaction.execute_batch(&sql).map_err(storage)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    /// A table left out of the list would keep rows without a parent, or stop the start at the first one.
    #[test]
    fn every_table_that_names_a_pool_or_its_runs_is_cleared_before_them() {
        let database = Database::open_in_memory_before_migration(73).expect("database");
        let connection = database.connection().expect("connection");
        let cleared: Vec<&str> = POOL_ROWS
            .iter()
            .chain(&POOL_CONTENT)
            .map(|(table, _)| *table)
            .collect();
        let references: Vec<(String, String)> = connection
            .prepare(
                "SELECT DISTINCT child.name, parent.\"table\" FROM sqlite_master child
                   JOIN pragma_foreign_key_list(child.name) parent
                  WHERE child.type = 'table' ORDER BY 1, 2",
            )
            .expect("references")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("references");
        let place = |table: &str| cleared.iter().position(|name| *name == table);
        for (child, parent) in references {
            // A group member's perspective space is never a pool.
            if child == parent || child == "group_companion_memory_spaces" {
                continue;
            }
            if let Some(parent_place) = place(&parent) {
                let child_place = place(&child);
                assert!(
                    child_place.is_some_and(|place| place < parent_place),
                    "{child} names {parent} and has to be cleared before it"
                );
            }
        }
    }
}
