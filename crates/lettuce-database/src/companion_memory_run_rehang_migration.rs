//! Migration 0071: the memory runs a 1:1 companion chat made in its companion's pool move to the chat's own memory space.
//!
//! Migration 0067 copied the pool's memories into each chat but left the chat's runs, manual
//! edits and rewind receipts in the pool. This step rewrites them onto the own space of their
//! branch: the space id, and every memory id by the same rule that named the copies. The pool,
//! its memories and its bindings stay as they are.
//!
//! A chat whose companion had stopped sharing memory left the pool for its own space back
//! then; migration 0067 copied nothing for it, and its pool runs stay where they are.
//!
//! First every chat gets its own spaces and, where migration 0067 passed it over, the pool's
//! memories; that stands whatever happens to its runs. Then each chat is rewritten inside its
//! own savepoint; a chat that cannot be rewritten is rolled back, logged and left in the pool. The step is a frozen copy: stored JSON is edited as
//! plain values, not through runtime types.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::Value;

use crate::DatabaseError;
use crate::companion_chat_state_migration::{copied_memory_id, copy_pool_branch, sharing_in};
use crate::companion_pool_retirement::keep_pools_in;

/// Stable identity for the migration ledger; bump only on a deliberate change to what this routine produces.
pub(crate) const TAG: &str = "companion-memory-run-rehang-v1";

const POOLS: &str = "(SELECT space_id FROM companion_memory_pools)";

/// The triggers that forbid updating the rows this step moves; lifted for its duration and restored verbatim.
const GUARDS: [&str; 6] = [
    "dynamic_memory_run_immutable_update",
    "dynamic_memory_summary_checkpoints_no_update",
    "dynamic_memory_background_settlement_immutable",
    "dynamic_memory_background_result_immutable",
    "dynamic_memory_cycle_reverts_immutable",
    "dynamic_memory_suffix_rewinds_immutable",
];

const CHECKED: [&str; 12] = [
    "conversation_memory_spaces",
    "memory_items",
    "memory_summaries",
    "memory_summary_source_messages",
    "memory_synced_cursors",
    "memory_manual_edits",
    "memory_summary_units",
    "dynamic_memory_runs",
    "dynamic_memory_summary_checkpoints",
    "dynamic_memory_background_round_settlements",
    "dynamic_memory_cycle_reverts",
    "dynamic_memory_suffix_rewinds",
];

fn storage(error: impl std::fmt::Debug) -> DatabaseError {
    DatabaseError::DataMigration(format!("{error:?}"))
}

fn unexpected(what: &str) -> DatabaseError {
    DatabaseError::DataMigration(format!("unexpected stored value: {what}"))
}

/// Whatever cannot be moved stays in the pool, so the app still starts; only a pool that can neither be handed out nor marked to be kept is an error.
pub(crate) fn run(transaction: &Transaction<'_>) -> Result<(), DatabaseError> {
    // Messages deleted after migration 0067 were deleted while the pool runs were out of sight.
    let deleted_since = transaction
        .query_row(
            "SELECT applied_at FROM schema_migrations WHERE id = 67",
            [],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    hand_out(transaction, deleted_since)
}

/// Moves the pool runs of the chats an older backup restored onto their own spaces; a chat that has none is left alone.
pub(crate) fn rehang_restored_in(transaction: &Transaction<'_>) -> Result<(), DatabaseError> {
    hand_out(transaction, None)
}

fn hand_out(
    transaction: &Transaction<'_>,
    deleted_since: Option<i64>,
) -> Result<(), DatabaseError> {
    match pooled_chats(transaction) {
        Ok(chats) => {
            let secured = secure_chats(transaction, &chats)?;
            rehang_chats(transaction, &secured, deleted_since);
            Ok(())
        }
        Err(error) => {
            tracing::warn!(
                ?error,
                "memory run rehang skipped: the chats could not be listed"
            );
            keep_pools_in(transaction, None)
        }
    }
}

/// Gives every chat its own spaces with the memories it read, and names the chats that have them; the pool of any other chat is kept.
fn secure_chats(
    transaction: &Transaction<'_>,
    chats: &[String],
) -> Result<Vec<String>, DatabaseError> {
    if chats.is_empty() {
        return Ok(Vec::new());
    }
    let found = || violations(transaction).unwrap_or(usize::MAX);
    let before = found();
    transaction
        .execute_batch("SAVEPOINT memory_secure")
        .map_err(storage)?;
    let mut secured = secure_each(transaction, chats, false)?;
    if found() > before {
        // Only the chat that leaves a violation may lose its copy, so each one is checked by itself.
        transaction
            .execute_batch("ROLLBACK TO memory_secure")
            .map_err(storage)?;
        secured = secure_each(transaction, chats, true)?;
    }
    transaction
        .execute_batch("RELEASE memory_secure")
        .map_err(storage)?;
    Ok(secured)
}

fn secure_each(
    transaction: &Transaction<'_>,
    chats: &[String],
    checked: bool,
) -> Result<Vec<String>, DatabaseError> {
    let mut secured = Vec::with_capacity(chats.len());
    for chat in chats {
        let attempt = |copy: bool| -> Result<(), DatabaseError> {
            let before = if checked { violations(transaction)? } else { 0 };
            let shared = copy && shares_memory(transaction, chat)?;
            complete_own_spaces(transaction, chat, shared)?;
            if checked && violations(transaction)? > before {
                return Err(unexpected("the copy left a foreign key violation"));
            }
            Ok(())
        };
        transaction
            .execute_batch("SAVEPOINT memory_secure_chat")
            .map_err(storage)?;
        match attempt(true) {
            Ok(()) => secured.push(chat.clone()),
            Err(error) => {
                tracing::warn!(
                    conversation = chat,
                    ?error,
                    "a chat could not take its companion's memories along; the pool is kept"
                );
                transaction
                    .execute_batch("ROLLBACK TO memory_secure_chat")
                    .map_err(storage)?;
                // The chat goes on with an empty space.
                if let Err(error) = attempt(false) {
                    tracing::warn!(
                        conversation = chat,
                        ?error,
                        "a chat could not get its own memory space"
                    );
                    transaction
                        .execute_batch("ROLLBACK TO memory_secure_chat")
                        .map_err(storage)?;
                }
                keep_pools_in(transaction, Some(chat))?;
            }
        }
        transaction
            .execute_batch("RELEASE memory_secure_chat")
            .map_err(storage)?;
    }
    Ok(secured)
}

fn pooled_chats(transaction: &Transaction<'_>) -> Result<Vec<String>, DatabaseError> {
    let mut statement = transaction
        .prepare(&format!(
            "SELECT id FROM conversations
              WHERE kind = 'direct' AND id IN (
                    SELECT conversation_id FROM conversation_memory_spaces WHERE pooled = 1
                    UNION SELECT conversation_id FROM dynamic_memory_runs WHERE space_id IN {POOLS}
                    UNION SELECT conversation_id FROM memory_manual_edits WHERE space_id IN {POOLS}
                    UNION SELECT conversation_id FROM memory_summary_units WHERE space_id IN {POOLS}
                    UNION SELECT conversation_id FROM dynamic_memory_suffix_rewinds WHERE space_id IN {POOLS})
              ORDER BY id"
        ))
        .map_err(storage)?;
    statement
        .query_map([], |row| row.get(0))
        .map_err(storage)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(storage)
}

fn rehang_chats(transaction: &Transaction<'_>, chats: &[String], deleted_since: Option<i64>) {
    if chats.is_empty() {
        return;
    }
    if let Err(error) = transaction.execute_batch("SAVEPOINT memory_run_rehang") {
        tracing::warn!(?error, "memory run rehang skipped: no savepoint");
        return;
    }
    let outcome = (|| {
        let before = violations(transaction)?;
        let guards = lift_guards(transaction)?;
        for chat in chats {
            rehang_guarded(transaction, chat, deleted_since)?;
        }
        restore_guards(transaction, &guards)?;
        if violations(transaction)? > before {
            return Err(unexpected("the rehang left a foreign key violation"));
        }
        Ok::<_, DatabaseError>(())
    })();
    let end = match outcome {
        Ok(()) => "RELEASE memory_run_rehang",
        Err(error) => {
            tracing::warn!(?error, "memory run rehang undone as a whole");
            "ROLLBACK TO memory_run_rehang; RELEASE memory_run_rehang"
        }
    };
    if let Err(error) = transaction.execute_batch(end) {
        tracing::warn!(?error, "memory run rehang savepoint could not be closed");
    }
}

fn violations(transaction: &Transaction<'_>) -> Result<usize, DatabaseError> {
    let mut count = 0;
    for table in CHECKED {
        let mut statement = transaction
            .prepare(&format!("PRAGMA foreign_key_check({table})"))
            .map_err(storage)?;
        let mut rows = statement.query([]).map_err(storage)?;
        while rows.next().map_err(storage)?.is_some() {
            count += 1;
        }
    }
    Ok(count)
}

fn lift_guards(transaction: &Transaction<'_>) -> Result<Vec<String>, DatabaseError> {
    let mut lifted = Vec::new();
    for name in GUARDS {
        let sql: Option<String> = transaction
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = ?1",
                [name],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage)?;
        if let Some(sql) = sql {
            transaction
                .execute_batch(&format!("DROP TRIGGER {name}"))
                .map_err(storage)?;
            lifted.push(sql);
        }
    }
    Ok(lifted)
}

fn restore_guards(transaction: &Transaction<'_>, guards: &[String]) -> Result<(), DatabaseError> {
    for sql in guards {
        transaction.execute_batch(sql).map_err(storage)?;
    }
    Ok(())
}

/// Only a savepoint that cannot be opened or closed is an error here; a chat that fails is rolled back and skipped.
fn rehang_guarded(
    transaction: &Transaction<'_>,
    conversation: &str,
    deleted_since: Option<i64>,
) -> Result<(), DatabaseError> {
    transaction
        .execute_batch("SAVEPOINT memory_run_rehang_chat")
        .map_err(storage)?;
    match rehang_chat(transaction, conversation, deleted_since) {
        Ok(()) => transaction
            .execute_batch("RELEASE memory_run_rehang_chat")
            .map_err(storage),
        Err(error) => {
            tracing::warn!(
                conversation,
                ?error,
                "memory runs of a chat stay in the pool"
            );
            transaction
                .execute_batch("ROLLBACK TO memory_run_rehang_chat; RELEASE memory_run_rehang_chat")
                .map_err(storage)
        }
    }
}

fn rehang_chat(
    transaction: &Transaction<'_>,
    conversation: &str,
    deleted_since: Option<i64>,
) -> Result<(), DatabaseError> {
    let direct: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?1 AND kind = 'direct')",
            [conversation],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if !direct {
        return Ok(());
    }
    if !shares_memory(transaction, conversation)? {
        return Ok(());
    }
    let mut branches: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for branch in pool_branches(transaction, conversation)? {
        branches.entry(branch).or_default();
    }
    for (operation, branch) in pool_rewinds(transaction, conversation)? {
        branches.entry(branch).or_default().push(operation);
    }
    for (branch, rewinds) in &branches {
        if deleted_since.is_some_and(|since| {
            deleted_unseen(transaction, conversation, branch, since).unwrap_or(true)
        }) {
            tracing::warn!(
                conversation,
                branch,
                "memory runs of a branch stay in the pool: messages were deleted since"
            );
            continue;
        }
        rehang_branch(transaction, conversation, branch, rewinds)?;
    }
    Ok(())
}

/// Whether the chat read its companion's pool, by the switch migration 0067 read; a chat whose companion cannot be named did.
fn shares_memory(transaction: &Transaction<'_>, conversation: &str) -> Result<bool, DatabaseError> {
    let character: Option<String> = transaction
        .query_row(
            "SELECT COALESCE(
                (SELECT min(character_id) FROM companion_session_states WHERE conversation_id = ?1),
                (SELECT min(pool.character_id) FROM companion_memory_pools pool
                  WHERE pool.space_id IN (
                        SELECT space_id FROM conversation_memory_spaces
                         WHERE conversation_id = ?1 AND pooled = 1)),
                (SELECT min(pool.character_id) FROM companion_memory_pools pool
                  WHERE pool.space_id IN (
                        SELECT space_id FROM dynamic_memory_runs WHERE conversation_id = ?1
                        UNION SELECT space_id FROM memory_manual_edits WHERE conversation_id = ?1
                        UNION SELECT space_id FROM memory_summary_units WHERE conversation_id = ?1
                        UNION SELECT space_id FROM dynamic_memory_suffix_rewinds WHERE conversation_id = ?1)))",
            [conversation],
            |row| row.get(0),
        )
        .map_err(storage)?;
    Ok(character.is_none_or(|character| sharing_in(transaction, &character).memory))
}

/// Every branch gets the own space every chat has now. A space created here, and each space of a chat migration 0067 passed over for want of a companion session, is filled like that migration would have.
fn complete_own_spaces(
    transaction: &Transaction<'_>,
    conversation: &str,
    shared: bool,
) -> Result<(), DatabaseError> {
    let pool: Option<String> = transaction
        .query_row(
            "SELECT binding.space_id FROM conversation_memory_spaces binding
               JOIN companion_memory_pools pool ON pool.space_id = binding.space_id
              WHERE binding.conversation_id = ?1 AND binding.pooled = 1",
            [conversation],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    let Some(pool) = pool else {
        return Ok(());
    };
    let session: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM companion_session_states WHERE conversation_id = ?1)",
            [conversation],
            |row| row.get(0),
        )
        .map_err(storage)?;
    let branches: Vec<(String, Option<String>)> = {
        let mut statement = transaction
            .prepare(
                "SELECT branch.id, own.space_id FROM conversation_branches branch
                   LEFT JOIN conversation_memory_spaces own
                     ON own.conversation_id = branch.conversation_id
                    AND own.branch_id = branch.id AND own.pooled = 0
                  WHERE branch.conversation_id = ?1 AND branch.status <> 'tombstoned'
                  ORDER BY branch.id",
            )
            .map_err(storage)?;
        statement
            .query_map([conversation], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(storage)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(storage)?
    };
    for (branch, own) in branches {
        let space = match own {
            Some(_) if session => continue,
            Some(space) => space,
            None => create_space(transaction, conversation, &branch)?,
        };
        if shared {
            copy_pool_branch(transaction, conversation, &branch, &pool, &space)?;
        }
    }
    Ok(())
}

fn create_space(
    transaction: &Transaction<'_>,
    conversation: &str,
    branch: &str,
) -> Result<String, DatabaseError> {
    let known: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM conversation_branches WHERE conversation_id = ?1 AND id = ?2)",
            params![conversation, branch],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if !known {
        return Err(unexpected(
            "a pool run names a branch the chat does not have",
        ));
    }
    let name = format!("lettuce/chat-own-memory-space/{conversation}/{branch}");
    let space = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, name.as_bytes()).to_string();
    transaction
        .execute(
            "INSERT INTO memory_spaces (id, revision) VALUES (?1, 1)",
            [&space],
        )
        .map_err(storage)?;
    transaction
        .execute(
            "INSERT INTO conversation_memory_spaces (conversation_id, branch_id, space_id, pooled)
             VALUES (?1, ?2, ?3, 0)",
            params![conversation, branch, space],
        )
        .map_err(storage)?;
    Ok(space)
}

fn pool_branches(
    transaction: &Transaction<'_>,
    conversation: &str,
) -> Result<Vec<String>, DatabaseError> {
    let mut statement = transaction
        .prepare(&format!(
            "SELECT branch_id FROM dynamic_memory_runs WHERE conversation_id = ?1 AND space_id IN {POOLS}
             UNION SELECT branch_id FROM memory_manual_edits WHERE conversation_id = ?1 AND space_id IN {POOLS}
             UNION SELECT branch_id FROM memory_summary_units WHERE conversation_id = ?1 AND space_id IN {POOLS}"
        ))
        .map_err(storage)?;
    statement
        .query_map([conversation], |row| row.get(0))
        .map_err(storage)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(storage)
}

/// A rewind receipt names no branch: it is the branch of the run it undid, of the manual edits it undid, or the active one.
fn pool_rewinds(
    transaction: &Transaction<'_>,
    conversation: &str,
) -> Result<Vec<(String, String)>, DatabaseError> {
    let mut statement = transaction
        .prepare(&format!(
            "SELECT rewind.operation_id, COALESCE(
                        (SELECT branch_id FROM dynamic_memory_runs WHERE id = rewind.invalid_run_id),
                        (SELECT branch_id FROM memory_manual_edits edit
                          WHERE edit.conversation_id = rewind.conversation_id
                            AND edit.undone_at = rewind.applied_at
                          ORDER BY edit.sequence LIMIT 1),
                        (SELECT branch_id FROM dynamic_memory_runs WHERE id = rewind.restored_summary_run_id),
                        (SELECT active_branch_id FROM conversations WHERE id = rewind.conversation_id))
               FROM dynamic_memory_suffix_rewinds rewind
              WHERE rewind.conversation_id = ?1 AND rewind.space_id IN {POOLS}
              ORDER BY rewind.operation_id"
        ))
        .map_err(storage)?;
    statement
        .query_map([conversation], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(storage)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(storage)
}

/// Whether a pool run that nothing undid reads a message deleted since the given moment.
fn deleted_unseen(
    transaction: &Transaction<'_>,
    conversation: &str,
    branch: &str,
    since: i64,
) -> Result<bool, DatabaseError> {
    transaction
        .query_row(
            &format!(
                "SELECT EXISTS(
                    SELECT 1 FROM dynamic_memory_runs run
                      JOIN dynamic_memory_run_source_messages source ON source.run_id = run.id
                      JOIN conversation_messages message
                        ON message.conversation_id = source.conversation_id AND message.id = source.message_id
                     WHERE run.conversation_id = ?1 AND run.branch_id = ?2 AND run.space_id IN {POOLS}
                       AND message.visibility = 'tombstoned' AND message.updated_at >= ?3
                       AND NOT EXISTS (
                           SELECT 1 FROM dynamic_memory_cycle_reverts revert WHERE revert.run_id = run.id)
                       AND NOT EXISTS (
                           SELECT 1 FROM dynamic_memory_suffix_rewinds rewind
                             JOIN dynamic_memory_runs invalid ON invalid.id = rewind.invalid_run_id
                            WHERE rewind.conversation_id = run.conversation_id
                              AND invalid.branch_id = run.branch_id
                              AND invalid.created_at <= run.created_at
                              AND rewind.applied_at >= run.created_at))"
            ),
            params![conversation, branch, since],
            |row| row.get(0),
        )
        .map_err(storage)
}

struct Rehang<'a, 'c> {
    transaction: &'a Transaction<'c>,
    conversation: &'a str,
    branch: &'a str,
    space: String,
    own_messages: RefCell<HashMap<String, bool>>,
}

fn rehang_branch(
    transaction: &Transaction<'_>,
    conversation: &str,
    branch: &str,
    rewinds: &[String],
) -> Result<(), DatabaseError> {
    let own: Option<String> = transaction
        .query_row(
            "SELECT binding.space_id FROM conversation_memory_spaces binding
               JOIN memory_spaces space ON space.id = binding.space_id
              WHERE binding.conversation_id = ?1 AND binding.branch_id = ?2 AND binding.pooled = 0",
            params![conversation, branch],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    let space = match own {
        Some(space) => space,
        None => create_space(transaction, conversation, branch)?,
    };
    let rehang = Rehang {
        transaction,
        conversation,
        branch,
        space,
        own_messages: RefCell::new(HashMap::new()),
    };
    let mut pools = BTreeSet::new();
    let runs = rehang.runs(&mut pools)?;
    rehang.manual_edits(&mut pools)?;
    rehang.summary_units(&mut pools)?;
    for operation in rewinds {
        rehang.rewind(operation, &mut pools)?;
    }
    // The moved rows carry the pool's revisions; the own space must not lag behind them.
    for pool in &pools {
        transaction
            .execute(
                "UPDATE memory_spaces
                    SET revision = (SELECT revision FROM memory_spaces WHERE id = ?2)
                  WHERE id = ?1 AND revision < (SELECT revision FROM memory_spaces WHERE id = ?2)",
                params![rehang.space, pool],
            )
            .map_err(storage)?;
    }
    if runs > 0 {
        rehang.adopt_summary()?;
    }
    Ok(())
}

impl Rehang<'_, '_> {
    fn runs(&self, pools: &mut BTreeSet<String>) -> Result<usize, DatabaseError> {
        let runs: Vec<(String, String, String)> = self.rows(
            &format!(
                "SELECT id, space_id, starting_memory_json FROM dynamic_memory_runs
                  WHERE conversation_id = ?1 AND branch_id = ?2 AND space_id IN {POOLS} ORDER BY id"
            ),
            params![self.conversation, self.branch],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        for (run, pool, starting) in &runs {
            self.tool_results(run)?;
            self.changed_items(run)?;
            self.consolidation(run)?;
            self.growth_runs(run)?;
            for table in [
                "dynamic_memory_background_round_settlements",
                "dynamic_memory_summary_checkpoints",
                "dynamic_memory_cycle_reverts",
            ] {
                self.transaction
                    .execute(
                        &format!(
                            "UPDATE {table} SET space_id = ?1 WHERE run_id = ?2 AND space_id = ?3"
                        ),
                        params![self.space, run, pool],
                    )
                    .map_err(storage)?;
            }
            let starting = self.versioned(starting, |value| self.snapshot(value))?;
            self.transaction
                .execute(
                    "UPDATE dynamic_memory_runs SET space_id = ?1, starting_memory_json = ?2 WHERE id = ?3",
                    params![self.space, starting, run],
                )
                .map_err(storage)?;
            pools.insert(pool.clone());
        }
        Ok(runs.len())
    }

    fn tool_results(&self, run: &str) -> Result<(), DatabaseError> {
        let results: Vec<(String, String, String)> = self.rows(
            "SELECT attempt_id, call_id, outcome_json FROM dynamic_memory_background_tool_results
              WHERE run_id = ?1",
            [run],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        for (attempt, call, outcome) in results {
            let rewritten = self.versioned(&outcome, |value| {
                // A perspective memory lives in a group space and keeps its ids.
                let key = match value.get("status").and_then(Value::as_str) {
                    Some("created" | "deleted" | "soft_deleted" | "pinned" | "unpinned") => "id",
                    Some("duplicate_skipped") => "existing_id",
                    Some(_) => return Ok(()),
                    None => return Err(unexpected("a tool outcome without a status")),
                };
                self.memory_id(field(value, key)?)
            })?;
            self.transaction
                .execute(
                    "UPDATE dynamic_memory_background_tool_results SET outcome_json = ?1
                      WHERE run_id = ?2 AND attempt_id = ?3 AND call_id = ?4",
                    params![rewritten, run, attempt, call],
                )
                .map_err(storage)?;
        }
        Ok(())
    }

    fn changed_items(&self, run: &str) -> Result<(), DatabaseError> {
        let items: Vec<String> = self.rows(
            "SELECT memory_id FROM dynamic_memory_changed_items WHERE run_id = ?1",
            [run],
            |row| row.get(0),
        )?;
        for item in items {
            self.transaction
                .execute(
                    "UPDATE dynamic_memory_changed_items SET memory_id = ?1 WHERE run_id = ?2 AND memory_id = ?3",
                    params![self.copied(&item), run, item],
                )
                .map_err(storage)?;
        }
        Ok(())
    }

    fn consolidation(&self, run: &str) -> Result<(), DatabaseError> {
        let phase: Option<String> = self
            .transaction
            .query_row(
                "SELECT phase_json FROM dynamic_memory_duplicate_consolidations WHERE run_id = ?1",
                [run],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage)?;
        let Some(phase) = phase else {
            return Ok(());
        };
        let rewritten = self.versioned(&phase, |value| {
            for group in list(field(value, "groups")?)? {
                self.memory_id(field(group, "base_id")?)?;
                if let Some(base) = group.get_mut("base").filter(|base| !base.is_null()) {
                    self.item(base)?;
                }
                if let Some(replacements) = group.get_mut("replacement_ids") {
                    for id in list(replacements)? {
                        self.memory_id(id)?;
                    }
                }
            }
            Ok(())
        })?;
        self.transaction
            .execute(
                "UPDATE dynamic_memory_duplicate_consolidations SET phase_json = ?1 WHERE run_id = ?2",
                params![rewritten, run],
            )
            .map_err(storage)?;
        Ok(())
    }

    /// Only the memories a growth run saw as fresh are renamed; its Soul keeps the sources it recorded.
    fn growth_runs(&self, run: &str) -> Result<(), DatabaseError> {
        let runs: Vec<(String, String)> = self.rows(
            "SELECT job_id, run_json FROM companion_growth_runs WHERE memory_run_id = ?1",
            [run],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        for (job, json) in runs {
            let mut document: Value = serde_json::from_str(&json).map_err(storage)?;
            let Some(fresh) = document.pointer_mut("/value/fresh_memories") else {
                continue;
            };
            for memory in list(fresh)? {
                self.memory_id(field(memory, "id")?)?;
            }
            self.transaction
                .execute(
                    "UPDATE companion_growth_runs SET run_json = ?1 WHERE job_id = ?2",
                    params![document.to_string(), job],
                )
                .map_err(storage)?;
        }
        Ok(())
    }

    fn manual_edits(&self, pools: &mut BTreeSet<String>) -> Result<(), DatabaseError> {
        let edits: Vec<(i64, String, String)> = self.rows(
            &format!(
                "SELECT sequence, space_id, history_json FROM memory_manual_edits
                  WHERE conversation_id = ?1 AND branch_id = ?2 AND space_id IN {POOLS} ORDER BY sequence"
            ),
            params![self.conversation, self.branch],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        for (sequence, pool, json) in edits {
            let mut history: Value = serde_json::from_str(&json).map_err(storage)?;
            *field(&mut history, "space_id")? = Value::String(self.space.clone());
            for key in ["before_item", "after_item"] {
                if let Some(item) = history.get_mut(key).filter(|item| !item.is_null()) {
                    self.item(item)?;
                }
            }
            for key in ["before_summary", "after_summary"] {
                if let Some(summary) = history.get_mut(key) {
                    self.summary(summary)?;
                }
            }
            let edit = field(&mut history, "edit")?;
            *field(edit, "space_id")? = Value::String(self.space.clone());
            let mutation = field(edit, "mutation")?;
            let kind = mutation
                .get("type")
                .and_then(Value::as_str)
                .map(str::to_owned);
            match kind.as_deref() {
                Some("add") => self.item(field(mutation, "item")?)?,
                Some("summary") => self.summary(field(mutation, "summary")?)?,
                Some("update" | "delete" | "pin" | "temperature") => {
                    self.memory_id(field(mutation, "memory_id")?)?;
                }
                _ => return Err(unexpected("a manual edit of an unknown kind")),
            }
            self.transaction
                .execute(
                    "UPDATE memory_manual_edits SET space_id = ?1, history_json = ?2 WHERE sequence = ?3",
                    params![self.space, history.to_string(), sequence],
                )
                .map_err(storage)?;
            pools.insert(pool);
        }
        Ok(())
    }

    fn summary_units(&self, pools: &mut BTreeSet<String>) -> Result<(), DatabaseError> {
        let spaces: Vec<String> = self.rows(
            &format!(
                "SELECT DISTINCT space_id FROM memory_summary_units
                  WHERE conversation_id = ?1 AND branch_id = ?2 AND space_id IN {POOLS}"
            ),
            params![self.conversation, self.branch],
            |row| row.get(0),
        )?;
        for pool in spaces {
            self.transaction
                .execute(
                    "UPDATE memory_summary_units SET space_id = ?1
                      WHERE conversation_id = ?2 AND branch_id = ?3 AND space_id = ?4",
                    params![self.space, self.conversation, self.branch, pool],
                )
                .map_err(storage)?;
            pools.insert(pool);
        }
        Ok(())
    }

    fn rewind(&self, operation: &str, pools: &mut BTreeSet<String>) -> Result<(), DatabaseError> {
        let (pool, memory, summary): (String, String, Option<String>) = self
            .transaction
            .query_row(
                "SELECT space_id, resulting_memory_json, resulting_summary_json
                   FROM dynamic_memory_suffix_rewinds WHERE operation_id = ?1",
                [operation],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(storage)?;
        let memory = self.versioned(&memory, |value| self.snapshot(value))?;
        let summary = match summary {
            Some(summary) => {
                let mut document: Value = serde_json::from_str(&summary).map_err(storage)?;
                let value = field(&mut document, "value")?;
                self.summary(value)?;
                (!value.is_null()).then(|| document.to_string())
            }
            None => None,
        };
        self.transaction
            .execute(
                "UPDATE dynamic_memory_suffix_rewinds
                    SET space_id = ?1, resulting_memory_json = ?2, resulting_summary_json = ?3
                  WHERE operation_id = ?4",
                params![self.space, memory, summary, operation],
            )
            .map_err(storage)?;
        pools.insert(pool);
        Ok(())
    }

    /// The chat's latest valid summary replaces an own one that ends earlier, so the moved progress is not extracted again.
    fn adopt_summary(&self) -> Result<(), DatabaseError> {
        let candidate: Option<(String, String, i64, i64, i64, i64)> = self
            .transaction
            .query_row(
                "SELECT run.id, checkpoint.summary_text, checkpoint.token_count,
                        run.summary_window_start, run.summary_window_end, checkpoint.settled_at
                   FROM dynamic_memory_runs run
                   JOIN dynamic_memory_summary_checkpoints checkpoint ON checkpoint.run_id = run.id
                  WHERE run.space_id = ?1 AND run.conversation_id = ?2 AND run.branch_id = ?3
                    AND EXISTS (
                        SELECT 1 FROM dynamic_memory_run_attempts attempt
                         WHERE attempt.run_id = run.id AND attempt.status = 'succeeded')
                    AND NOT EXISTS (
                        SELECT 1 FROM dynamic_memory_cycle_reverts revert WHERE revert.run_id = run.id)
                    AND NOT EXISTS (
                        SELECT 1 FROM dynamic_memory_suffix_rewinds rewind
                          JOIN dynamic_memory_runs invalid ON invalid.id = rewind.invalid_run_id
                         WHERE invalid.branch_id = run.branch_id
                           AND invalid.created_at <= run.created_at
                           AND rewind.conversation_id = run.conversation_id
                           AND rewind.space_id = run.space_id
                           AND rewind.applied_at >= checkpoint.settled_at)
                  ORDER BY run.summary_window_end DESC, run.summary_window_start DESC,
                           checkpoint.settled_at DESC, run.id DESC
                  LIMIT 1",
                params![self.space, self.conversation, self.branch],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
            )
            .optional()
            .map_err(storage)?;
        let Some((run, text, tokens, start, end, settled_at)) = candidate else {
            return Ok(());
        };
        let own: Option<(String, i64)> = self
            .transaction
            .query_row(
                "SELECT origin, window_end FROM memory_summaries WHERE space_id = ?1",
                [&self.space],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(storage)?;
        let adopt = match own {
            Some((origin, own_end)) => origin != "user" && own_end < end,
            // A chat whose summary the user cleared by hand stays without one.
            None => !self
                .transaction
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM memory_manual_edits
                                    WHERE conversation_id = ?1 AND branch_id = ?2
                                      AND json_extract(history_json, '$.edit.mutation.type') = 'summary')",
                    params![self.conversation, self.branch],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(storage)?,
        };
        if !adopt {
            return Ok(());
        }
        self.transaction
            .execute(
                "DELETE FROM memory_summary_source_messages WHERE space_id = ?1",
                [&self.space],
            )
            .map_err(storage)?;
        self.transaction
            .execute(
                "INSERT INTO memory_summaries (
                   space_id, conversation_id, branch_id, origin, text, token_count,
                   window_start, window_end, updated_at)
                 VALUES (?1, ?2, ?3, 'model', ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(space_id) DO UPDATE SET
                   conversation_id = excluded.conversation_id, branch_id = excluded.branch_id,
                   origin = excluded.origin, text = excluded.text, token_count = excluded.token_count,
                   window_start = excluded.window_start, window_end = excluded.window_end,
                   updated_at = excluded.updated_at",
                params![self.space, self.conversation, self.branch, text, tokens, start, end, settled_at],
            )
            .map_err(storage)?;
        self.transaction
            .execute(
                "INSERT INTO memory_summary_source_messages (space_id, conversation_id, message_id, ordinal)
                 SELECT ?1, source.conversation_id, source.message_id, source.ordinal
                   FROM dynamic_memory_run_source_messages source
                   JOIN conversation_messages message
                     ON message.conversation_id = source.conversation_id AND message.id = source.message_id
                  WHERE source.run_id = ?2 AND source.conversation_id = ?3",
                params![self.space, run, self.conversation],
            )
            .map_err(storage)?;
        Ok(())
    }

    fn rows<T, P: rusqlite::Params>(
        &self,
        sql: &str,
        parameters: P,
        read: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, DatabaseError> {
        let mut statement = self.transaction.prepare(sql).map_err(storage)?;
        statement
            .query_map(parameters, read)
            .map_err(storage)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(storage)
    }

    /// Edits the value of a stored `{format_version, value}` document.
    fn versioned(
        &self,
        json: &str,
        edit: impl FnOnce(&mut Value) -> Result<(), DatabaseError>,
    ) -> Result<String, DatabaseError> {
        let mut document: Value = serde_json::from_str(json).map_err(storage)?;
        if document.get("format_version").and_then(Value::as_u64) != Some(1) {
            return Err(unexpected("a document of another format version"));
        }
        edit(field(&mut document, "value")?)?;
        Ok(document.to_string())
    }

    fn copied(&self, pool_item: &str) -> String {
        copied_memory_id(self.conversation, self.branch, pool_item)
    }

    fn memory_id(&self, id: &mut Value) -> Result<(), DatabaseError> {
        let copied = self.copied(
            id.as_str()
                .ok_or_else(|| unexpected("a memory id that is no text"))?,
        );
        *id = Value::String(copied);
        Ok(())
    }

    fn snapshot(&self, snapshot: &mut Value) -> Result<(), DatabaseError> {
        *field(snapshot, "id")? = Value::String(self.space.clone());
        for item in list(field(snapshot, "items")?)? {
            self.item(item)?;
        }
        Ok(())
    }

    /// A memory as migration 0067 copied it: renamed, and without the pointer to another chat's message.
    fn item(&self, item: &mut Value) -> Result<(), DatabaseError> {
        self.memory_id(field(item, "id")?)?;
        if let Some(by) = item.get_mut("superseded_by").filter(|by| !by.is_null()) {
            self.memory_id(by)?;
        }
        if let Some(supersedes) = item.get_mut("supersedes") {
            for id in list(supersedes)? {
                self.memory_id(id)?;
            }
        }
        let source = match item.get("source_message_id") {
            None | Some(Value::Null) => return Ok(()),
            Some(Value::String(source)) => source.clone(),
            Some(_) => return Err(unexpected("a source message id that is no text")),
        };
        if self.own_message(&source)? {
            return Ok(());
        }
        let user_time = item.get("observed_time_precision").and_then(Value::as_str) == Some("user");
        for key in ["source_message_id", "source_role"] {
            if let Some(value) = item.get_mut(key) {
                *value = Value::Null;
            }
        }
        if !user_time {
            for key in ["observed_at", "observed_time_precision"] {
                if let Some(value) = item.get_mut(key) {
                    *value = Value::Null;
                }
            }
        }
        Ok(())
    }

    fn own_message(&self, message: &str) -> Result<bool, DatabaseError> {
        if let Some(own) = self.own_messages.borrow().get(message) {
            return Ok(*own);
        }
        let own: bool = self
            .transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM conversation_messages WHERE conversation_id = ?1 AND id = ?2)",
                params![self.conversation, message],
                |row| row.get(0),
            )
            .map_err(storage)?;
        self.own_messages
            .borrow_mut()
            .insert(message.to_owned(), own);
        Ok(own)
    }

    /// The pool had one summary for all its chats; one another chat or branch wrote does not move along.
    fn summary(&self, summary: &mut Value) -> Result<(), DatabaseError> {
        if summary.is_null() {
            return Ok(());
        }
        if summary.get("branch_id").and_then(Value::as_str) == Some(self.branch) {
            *field(summary, "space_id")? = Value::String(self.space.clone());
        } else {
            *summary = Value::Null;
        }
        Ok(())
    }
}

fn field<'a>(value: &'a mut Value, key: &str) -> Result<&'a mut Value, DatabaseError> {
    value.get_mut(key).ok_or_else(|| unexpected(key))
}

fn list(value: &mut Value) -> Result<&mut Vec<Value>, DatabaseError> {
    value
        .as_array_mut()
        .ok_or_else(|| unexpected("a list was expected"))
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use lettuce_conversations::{
        ConversationRepository, DescendantPolicy, ForkBranch, OperationToken, TombstoneMessage,
    };
    use lettuce_memory::*;
    use lettuce_types::*;
    use rusqlite::params;

    use crate::Database;
    use crate::companion_chat_state_migration::{adopt_shared_in, copied_memory_id};
    use crate::conversation::conversation_mutations::tests::{
        conversation_with_two_exchanges, direct_fixture_for, store_fixture_model_snapshots,
    };
    use crate::memory::dynamic_memory_run_adapter::tests::{
        checkpointed_window, conversation_fixture_with_message_count, finish,
    };

    #[derive(Debug)]
    enum Failure {
        Revert(MemoryCycleRevertError),
        Operation,
    }
    impl From<crate::ApiOperationError> for Failure {
        fn from(_: crate::ApiOperationError) -> Self {
            Self::Operation
        }
    }
    impl From<MemoryCycleRevertError> for Failure {
        fn from(error: MemoryCycleRevertError) -> Self {
            Self::Revert(error)
        }
    }
    impl From<MemoryRepositoryError> for Failure {
        fn from(_: MemoryRepositoryError) -> Self {
            Self::Operation
        }
    }

    struct Chat {
        conversation: ConversationId,
        branch: ConversationBranchId,
        own: MemorySpaceId,
        messages: Vec<DynamicMemorySourceMessage>,
    }

    struct Cycle {
        run: DynamicMemoryRunId,
        item: MemoryId,
    }

    fn execute(database: &Database, sql: &str, parameters: impl rusqlite::Params) {
        database
            .connection()
            .expect("connection")
            .execute(sql, parameters)
            .expect(sql);
    }

    fn text(database: &Database, sql: &str, parameters: impl rusqlite::Params) -> String {
        database
            .connection()
            .expect("connection")
            .query_row(sql, parameters, |row| row.get(0))
            .expect(sql)
    }

    fn count(database: &Database, sql: &str, parameters: impl rusqlite::Params) -> i64 {
        database
            .connection()
            .expect("connection")
            .query_row(sql, parameters, |row| row.get(0))
            .expect(sql)
    }

    /// Every row of the given query as text, to compare a state before and after.
    fn dump(database: &Database, sql: &str) -> Vec<String> {
        let connection = database.connection().expect("connection");
        let mut statement = connection.prepare(sql).expect(sql);
        let columns = statement.column_count();
        statement
            .query_map([], |row| {
                (0..columns)
                    .map(|index| {
                        row.get::<_, rusqlite::types::Value>(index)
                            .map(|value| format!("{value:?}"))
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .map(|values| values.join("|"))
            })
            .expect("rows")
            .collect::<Result<_, _>>()
            .expect("dump")
    }

    fn triggers(database: &Database) -> Vec<String> {
        dump(
            database,
            "SELECT name, tbl_name, sql FROM sqlite_master WHERE type = 'trigger' AND tbl_name LIKE '%memory%' ORDER BY name",
        )
    }

    fn assert_foreign_keys_hold(database: &Database) {
        assert_eq!(
            dump(database, "PRAGMA foreign_key_check"),
            Vec::<String>::new()
        );
    }

    fn companion(database: &Database) -> (CharacterId, MemorySpaceId) {
        let character = CharacterId::new();
        let pool = MemorySpaceId::new();
        execute(
            database,
            "INSERT INTO characters (id,status,name,normalized_name,profile_json,provenance_json,defaults_json,interaction_mode,memory_policy,voice_autoplay,presentation_json,revision,created_at,updated_at)
             VALUES (?1,'active','Pool',?1,'{}','{}','{}','companion','dynamic',0,'{}',1,1,1)",
            [character.to_string()],
        );
        execute(
            database,
            "INSERT INTO companion_relationship_states (character_id, persona_key, persona_id, closeness, trust, affection, tension, stability, interaction_count, last_interaction_at, revision, created_at, updated_at)
             VALUES (?1, '__default__', NULL, 0.3, 0.7, 0.2, 0.1, 0.5, 4, 5, 1, 1, 5)",
            [character.to_string()],
        );
        execute(
            database,
            "INSERT INTO memory_spaces (id,revision) VALUES (?1,1)",
            [pool.to_string()],
        );
        execute(
            database,
            "INSERT INTO companion_memory_pools (character_id,space_id) VALUES (?1,?2)",
            params![character.to_string(), pool.to_string()],
        );
        (character, pool)
    }

    /// A companion whose character a backup can carry.
    fn stored_character(database: &Database) -> CharacterId {
        use lettuce_characters::{
            Character, CharacterDefaults, CharacterMedia, CharacterPresentationV1,
            CharacterProfile, CharacterProvenance, CharacterRepository, CreateCharacterPlan,
            InteractionMode, MemoryPolicy,
        };
        let id = CharacterId::new();
        let character = Character::new(
            id,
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
                companion_soul: Some(lettuce_companions::CompanionSoulConfig::default()),
                ..Default::default()
            },
            CharacterPresentationV1::default(),
            None,
            CharacterMedia::default(),
            TimestampMillis::new(1),
        )
        .expect("character");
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
        id
    }

    /// The same companion with the pool it had before migration 0073.
    fn stored_companion(database: &Database) -> (CharacterId, MemorySpaceId) {
        let id = stored_character(database);
        let pool = MemorySpaceId::new();
        execute(
            database,
            "INSERT INTO memory_spaces (id,revision) VALUES (?1,1)",
            [pool.to_string()],
        );
        execute(
            database,
            "INSERT INTO companion_memory_pools (character_id,space_id) VALUES (?1,?2)",
            params![id.to_string(), pool.to_string()],
        );
        (id, pool)
    }

    /// A 1:1 chat of the companion that is bound to its pool next to its own space.
    fn chat(
        database: &Database,
        character: CharacterId,
        pool: MemorySpaceId,
        messages: usize,
    ) -> Chat {
        let (conversation, own, messages) =
            conversation_fixture_with_message_count(database, messages);
        let branch: ConversationBranchId = text(
            database,
            "SELECT active_branch_id FROM conversations WHERE id = ?1",
            [conversation.to_string()],
        )
        .parse()
        .expect("branch");
        bind(database, conversation, branch, character, pool);
        Chat {
            conversation,
            branch,
            own,
            messages,
        }
    }

    fn bind(
        database: &Database,
        conversation: ConversationId,
        branch: ConversationBranchId,
        character: CharacterId,
        pool: MemorySpaceId,
    ) {
        execute(
            database,
            "INSERT INTO conversation_memory_spaces (conversation_id,branch_id,space_id,pooled) VALUES (?1,?2,?3,1)",
            params![
                conversation.to_string(),
                branch.to_string(),
                pool.to_string()
            ],
        );
        execute(
            database,
            "INSERT INTO companion_session_states (conversation_id, character_id, persona_key, persona_id, initial_hash, created_at, updated_at)
             VALUES (?1, ?2, '__default__', NULL, zeroblob(32), 1, 1)",
            params![conversation.to_string(), character.to_string()],
        );
    }

    /// A chat launched and written through the conversation layer, for the paths that read the whole conversation.
    fn launched_chat(
        database: &std::rc::Rc<Database>,
        character: CharacterId,
        pool: impl Into<Option<MemorySpaceId>>,
        stored: bool,
    ) -> Chat {
        let pool = pool.into();
        let mut fixture = direct_fixture_for(database.clone(), character);
        let key = fixture.conversation_id.to_string();
        conversation_with_two_exchanges(&mut fixture, &key);
        #[expect(clippy::type_complexity, reason = "one row of the query below")]
        let rows: Vec<(String, String, Option<String>, Option<String>, i64)> = {
            let connection = database.connection().expect("connection");
            let mut statement = connection
                .prepare(
                    "SELECT id, role, active_revision_id, active_candidate_id, effective_time
                       FROM conversation_messages WHERE conversation_id = ?1 ORDER BY timeline_ordinal",
                )
                .expect("messages");
            statement
                .query_map([fixture.conversation_id.to_string()], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })
                .expect("rows")
                .collect::<Result<_, _>>()
                .expect("messages")
        };
        let messages = rows
            .into_iter()
            .map(
                |(id, role, revision, candidate, time)| DynamicMemorySourceMessage {
                    message_id: id.parse().expect("message"),
                    role: if role == "user" {
                        lettuce_conversations::MessageRole::User
                    } else {
                        lettuce_conversations::MessageRole::Assistant
                    },
                    render_source: match (revision, candidate) {
                        (_, Some(candidate)) => {
                            lettuce_conversations::MessageRenderSource::Candidate(
                                candidate.parse().expect("candidate"),
                            )
                        }
                        (Some(revision), None) => {
                            lettuce_conversations::MessageRenderSource::Revision(
                                revision.parse().expect("revision"),
                            )
                        }
                        (None, None) => panic!("a message without content"),
                    },
                    effective_time: TimestampMillis::new(time),
                },
            )
            .collect::<Vec<_>>();
        assert_eq!(messages.len(), 4);
        if stored {
            use lettuce_companions::{
                CompanionStateOwner, CompanionStateRepository, RelationshipDefaults,
                initial_runtime_state,
            };
            if let Some(pool) = pool {
                execute(
                    database,
                    "INSERT INTO conversation_memory_spaces (conversation_id,branch_id,space_id,pooled) VALUES (?1,?2,?3,1)",
                    params![
                        fixture.conversation_id.to_string(),
                        fixture.branch_id.to_string(),
                        pool.to_string()
                    ],
                );
            }
            CompanionStateRepository::create(
                database.as_ref(),
                CompanionStateOwner {
                    conversation_id: fixture.conversation_id,
                    character_id: character,
                    persona_id: None,
                },
                initial_runtime_state(&RelationshipDefaults::default()),
                TimestampMillis::new(10),
            )
            .expect("companion session");
        } else {
            bind(
                database,
                fixture.conversation_id,
                fixture.branch_id,
                character,
                pool.expect("pool"),
            );
        }
        let own = MemorySpaceId::new();
        execute(
            database,
            "INSERT INTO memory_spaces (id,revision) VALUES (?1,1)",
            [own.to_string()],
        );
        execute(
            database,
            "INSERT INTO conversation_memory_spaces (conversation_id,branch_id,space_id) VALUES (?1,?2,?3)",
            params![
                fixture.conversation_id.to_string(),
                fixture.branch_id.to_string(),
                own.to_string()
            ],
        );
        Chat {
            conversation: fixture.conversation_id,
            branch: fixture.branch_id,
            own,
            messages,
        }
    }

    /// Settles one round of an open attempt with the given change.
    #[allow(clippy::too_many_arguments)]
    fn settle_round(
        database: &Database,
        space: MemorySpaceId,
        run: DynamicMemoryRunId,
        attempt: DynamicMemoryAttemptId,
        ordinal: u8,
        at: i64,
        tool: &str,
        change: impl FnOnce(&mut Vec<MemoryItem>) -> MemoryToolOutcome,
    ) {
        let call = ToolExecutionId::new();
        database
            .admit_dynamic_memory_inference_round(
                run,
                attempt,
                ordinal,
                u16::from(ordinal),
                NewDynamicMemoryInferenceRound {
                    ordinal,
                    request_context: lettuce_conversations::ProviderNeutralContext {
                        messages: vec![],
                        attributions: Default::default(),
                        budget: Default::default(),
                    },
                    parts: vec![],
                    provider_replay: None,
                    usage: None,
                    finish_reason: DynamicMemoryRoundFinishReason::Stop,
                    kind: DynamicMemoryRoundKind::Manager,
                    provider_request_id: None,
                    calls: vec![NewDynamicMemoryToolCall {
                        id: call,
                        definition_version: 1,
                        call: lettuce_conversations::ProposedToolCall {
                            provider_call_id: Some(format!("call-{ordinal}")),
                            name: tool.into(),
                            arguments: serde_json::json!({"text": "a memory"}),
                            raw_arguments: None,
                            provider_replay: None,
                        },
                    }],
                    admitted_at: TimestampMillis::new(at),
                },
            )
            .expect("round");
        let memory = database.get(space).expect("memory").expect("space");
        let mut items = memory.items.clone();
        let outcome = change(&mut items);
        database
            .commit_dynamic_memory_background_round(
                DynamicMemoryBackgroundRoundCommit {
                    run_id: run,
                    attempt_id: attempt,
                    round_ordinal: ordinal,
                    space_id: space,
                    expected_memory_revision: memory.revision,
                    change: Some(MemoryChangeSet {
                        space_id: space,
                        expected_revision: memory.revision,
                        items,
                    }),
                    results: vec![MemoryToolResult {
                        execution_id: call,
                        outcome,
                    }],
                },
                TimestampMillis::new(at + 1),
            )
            .expect("settle");
    }

    fn create(
        items: &mut Vec<MemoryItem>,
        id: MemoryId,
        fact: &str,
        source: Option<MessageId>,
        at: i64,
    ) -> MemoryToolOutcome {
        let mut item = MemoryItem::written(
            id,
            MemoryShortId::derived(id),
            fact.into(),
            TimestampMillis::new(at),
        );
        item.source_message_id = source;
        items.push(item.clone());
        MemoryToolOutcome::Created {
            id,
            short_id: item.short_id,
            memories: vec![ListedMemory {
                short_id: item.short_id,
                text: fact.into(),
            }],
        }
    }

    /// One finished memory cycle over a message window that settles the given change.
    #[allow(clippy::too_many_arguments)]
    fn cycle_with(
        database: &Database,
        chat: &Chat,
        space: MemorySpaceId,
        window: Range<usize>,
        summary: &str,
        at: i64,
        tool: &str,
        change: impl FnOnce(&mut Vec<MemoryItem>) -> MemoryToolOutcome,
    ) -> DynamicMemoryRunId {
        let attempt = checkpointed_window(
            database,
            chat.conversation,
            space,
            &chat.messages[window.clone()],
            summary,
            at,
            u64::try_from(window.start).expect("start"),
        );
        settle_round(
            database,
            space,
            attempt.run_id,
            attempt.id,
            0,
            at + 2,
            tool,
            change,
        );
        finish(database, &attempt, true, at + 4);
        attempt.run_id
    }

    /// A cycle that learns one fact from its window.
    fn cycle(
        database: &Database,
        chat: &Chat,
        space: MemorySpaceId,
        window: Range<usize>,
        summary: &str,
        fact: &str,
        at: i64,
    ) -> Cycle {
        let item = MemoryId::new();
        let source = chat.messages[window.start].message_id;
        let run = cycle_with(
            database,
            chat,
            space,
            window,
            summary,
            at,
            "create_memory",
            |items| create(items, item, fact, Some(source), at + 3),
        );
        Cycle { run, item }
    }

    /// A cycle that deletes one memory for good.
    fn deleting_cycle(
        database: &Database,
        chat: &Chat,
        space: MemorySpaceId,
        window: Range<usize>,
        summary: &str,
        target: MemoryId,
        at: i64,
    ) -> DynamicMemoryRunId {
        cycle_with(
            database,
            chat,
            space,
            window,
            summary,
            at,
            "delete_memory",
            |items| {
                let index = items
                    .iter()
                    .position(|item| item.id == target)
                    .expect("target");
                let gone = items.remove(index);
                MemoryToolOutcome::Deleted {
                    id: gone.id,
                    short_id: gone.short_id,
                    text: gone.text,
                    memories: vec![],
                }
            },
        )
    }

    /// A second branch of the chat, forked after its second message, with or without an own space.
    fn sibling(database: &Database, chat: &Chat, own_space: bool) -> Chat {
        let branch = ConversationBranchId::new();
        let own = MemorySpaceId::new();
        execute(
            database,
            "INSERT INTO conversation_branches (conversation_id,id,parent_branch_id,fork_message_id,status,revision,created_at,updated_at)
             VALUES (?1,?2,?3,?4,'active',1,50,50)",
            params![chat.conversation.to_string(), branch.to_string(), chat.branch.to_string(), chat.messages[1].message_id.to_string()],
        );
        if own_space {
            execute(
                database,
                "INSERT INTO memory_spaces (id,revision) VALUES (?1,1)",
                [own.to_string()],
            );
            execute(
                database,
                "INSERT INTO conversation_memory_spaces (conversation_id,branch_id,space_id) VALUES (?1,?2,?3)",
                params![
                    chat.conversation.to_string(),
                    branch.to_string(),
                    own.to_string()
                ],
            );
        }
        Chat {
            conversation: chat.conversation,
            branch,
            own,
            messages: chat.messages.clone(),
        }
    }

    /// Runs made while the given branch is the selected one belong to it.
    fn select(database: &Database, chat: &Chat) {
        execute(
            database,
            "UPDATE conversations SET active_branch_id = ?2 WHERE id = ?1",
            params![chat.conversation.to_string(), chat.branch.to_string()],
        );
    }

    fn own_space(database: &Database, chat: &Chat) -> MemorySpaceId {
        text(
            database,
            "SELECT space_id FROM conversation_memory_spaces WHERE conversation_id = ?1 AND branch_id = ?2 AND pooled = 0",
            params![chat.conversation.to_string(), chat.branch.to_string()],
        )
        .parse()
        .expect("own space")
    }

    fn copied(chat: &Chat, item: MemoryId) -> MemoryId {
        copied_in(chat.conversation, chat.branch, item)
    }

    fn copied_in(
        conversation: ConversationId,
        branch: ConversationBranchId,
        item: MemoryId,
    ) -> MemoryId {
        copied_memory_id(
            &conversation.to_string(),
            &branch.to_string(),
            &item.to_string(),
        )
        .parse()
        .expect("copied id")
    }

    fn texts(database: &Database, space: MemorySpaceId) -> Vec<String> {
        let mut texts: Vec<String> = database
            .get(space)
            .expect("memory")
            .expect("space")
            .items
            .into_iter()
            .map(|item| item.text)
            .collect();
        texts.sort();
        texts
    }

    fn summary(database: &Database, space: MemorySpaceId) -> Option<String> {
        MemorySummaryRepository::get_summary(database, space)
            .expect("summary")
            .map(|summary| summary.text)
    }

    fn cursor(database: &Database, chat: &Chat) -> u64 {
        MemorySummaryRepository::summary_cursor(database, chat.own, chat.conversation, chat.branch)
            .expect("cursor")
    }

    fn run_space(database: &Database, run: DynamicMemoryRunId) -> MemorySpaceId {
        text(
            database,
            "SELECT space_id FROM dynamic_memory_runs WHERE id = ?1",
            [run.to_string()],
        )
        .parse()
        .expect("space")
    }

    fn revision(database: &Database, conversation: ConversationId) -> Revision {
        Revision::new(
            u64::try_from(count(
                database,
                "SELECT revision FROM conversations WHERE id = ?1",
                [conversation.to_string()],
            ))
            .expect("revision"),
        )
    }

    fn history(database: &Database, chat: &Chat) -> Vec<DynamicMemoryRunId> {
        database
            .read_memory_scope(chat.conversation, revision(database, chat.conversation))
            .expect("memory scope")
            .cycles
            .into_iter()
            .map(|cycle| cycle.latest_attempt.run_id)
            .collect()
    }

    fn revert(
        database: &Database,
        chat: &Chat,
        run: DynamicMemoryRunId,
        at: i64,
    ) -> Result<MemoryCycleRevertRecord, Failure> {
        let expected = database
            .get(run_space(database, run))
            .expect("memory")
            .expect("space")
            .revision;
        database.commit_api_operation(
            "memory_cycle_revert",
            &run.to_string(),
            "digest",
            TimestampMillis::new(at),
            |scope| {
                scope
                    .revert_memory_cycle(&MemoryCycleRevert {
                        conversation_id: chat.conversation,
                        run_id: run,
                        expected_revision: expected,
                        at: TimestampMillis::new(at),
                    })
                    .map_err(Failure::from)
            },
        )
    }

    fn token(key: &str) -> OperationToken {
        OperationToken {
            key: lettuce_jobs::IdempotencyKey::new(key).expect("key"),
            request_digest: ContentHash::parse("cd".repeat(32)).expect("digest"),
        }
    }

    fn owed(
        database: &Database,
        chat: &Chat,
        first_removed: usize,
        key: &str,
    ) -> PendingSuffixRewind {
        PendingSuffixRewind {
            after_message_id: chat.messages[first_removed - 1].message_id,
            tombstone: TombstoneMessage {
                conversation_id: chat.conversation,
                message_id: chat.messages[first_removed].message_id,
                expected_revision: revision(database, chat.conversation),
                operation: token(key),
                descendants: DescendantPolicy::Tombstone,
            },
            summary_message_interval: 2,
        }
    }

    /// What the app does after the messages of a delete-after are gone: rewind the first run of the chat's own space that read one of them.
    fn rewind_removed(
        database: &Database,
        chat: &Chat,
        first_removed: usize,
        operation: OperationId,
        at: i64,
    ) -> Option<DynamicMemorySuffixRewindReceipt> {
        let memory = database
            .get_for_branch(chat.conversation, chat.branch)
            .expect("memory")
            .expect("own space");
        let removed: Vec<MessageId> = chat.messages[first_removed..]
            .iter()
            .map(|message| message.message_id)
            .collect();
        let invalid = database
            .list_dynamic_memory_runs(chat.conversation)
            .expect("runs")
            .into_iter()
            .filter(|run| run.space_id == memory.id && run.branch_id == chat.branch)
            .find(|run| {
                run.source_messages
                    .iter()
                    .any(|source| removed.contains(&source.message_id))
            })?;
        Some(
            database
                .rewind_dynamic_memory_suffix(DynamicMemorySuffixRewind {
                    operation_id: operation,
                    conversation_id: chat.conversation,
                    invalid_run_id: Some(invalid.id),
                    expected_memory_revision: memory.revision,
                    invalidated_effect_ids: Vec::new(),
                    at: TimestampMillis::new(at),
                })
                .expect("rewind"),
        )
    }

    /// Migration 0067 for one chat on a database that is already past it.
    fn adopt(database: &Database, chat: &Chat) {
        let mut connection = database.connection().expect("connection");
        let transaction = connection.transaction().expect("transaction");
        adopt_shared_in(&transaction, chat.conversation).expect("adopt");
        transaction.commit().expect("commit");
    }

    fn rerun(database: &Database) {
        let mut connection = database.connection().expect("connection");
        let transaction = connection.transaction().expect("transaction");
        super::run(&transaction).expect("rehang");
        transaction.commit().expect("commit");
    }

    const MEMORY_STATE: &[&str] = &[
        "SELECT * FROM memory_spaces ORDER BY id",
        "SELECT * FROM memory_items ORDER BY space_id, id",
        "SELECT * FROM memory_summaries ORDER BY space_id",
        "SELECT * FROM memory_summary_source_messages ORDER BY space_id, ordinal",
        "SELECT * FROM memory_synced_cursors ORDER BY conversation_id, branch_id",
        "SELECT * FROM conversation_memory_spaces ORDER BY conversation_id, branch_id, pooled",
        "SELECT * FROM dynamic_memory_runs ORDER BY id",
        "SELECT * FROM dynamic_memory_summary_checkpoints ORDER BY run_id",
        "SELECT * FROM dynamic_memory_background_round_settlements ORDER BY run_id, attempt_id, round_ordinal",
        "SELECT * FROM dynamic_memory_background_tool_results ORDER BY run_id, attempt_id, call_id",
        "SELECT * FROM dynamic_memory_changed_items ORDER BY run_id, memory_id",
        "SELECT * FROM dynamic_memory_duplicate_consolidations ORDER BY run_id",
        "SELECT * FROM dynamic_memory_cycle_reverts ORDER BY run_id",
        "SELECT * FROM dynamic_memory_suffix_rewinds ORDER BY operation_id",
        "SELECT * FROM memory_manual_edits ORDER BY sequence",
        "SELECT * FROM memory_summary_units ORDER BY id",
        "SELECT * FROM companion_memory_pools ORDER BY character_id",
    ];

    fn memory_state(database: &Database) -> Vec<Vec<String>> {
        MEMORY_STATE.iter().map(|sql| dump(database, sql)).collect()
    }

    /// An install that never ran migration 0067: both steps run in one pass, with foreign keys off.
    #[test]
    fn upgrade_from_before_chat_owned_state_moves_the_pool_runs_onto_the_chat() {
        let database = Database::open_in_memory_before_migration(67).expect("database");
        let (character, pool) = companion(&database);
        let chat = chat(&database, character, pool, 4);
        let first = cycle(
            &database,
            &chat,
            pool,
            0..2,
            "First summary",
            "First fact",
            100,
        );
        let second = cycle(
            &database,
            &chat,
            pool,
            2..4,
            "Second summary",
            "Second fact",
            200,
        );
        let guards = triggers(&database);
        let pooled = database.get(pool).expect("pool").expect("space");

        database.apply_migrations_before(73).expect("upgrade");

        assert_eq!(triggers(&database), guards);
        assert_foreign_keys_hold(&database);
        assert_eq!(database.get(pool).expect("pool").expect("space"), pooled);
        assert_eq!(
            count(
                &database,
                "SELECT count(*) FROM conversation_memory_spaces WHERE pooled = 1",
                []
            ),
            1
        );
        for run in [first.run, second.run] {
            assert_eq!(run_space(&database, run), chat.own);
        }
        assert_eq!(history(&database, &chat), vec![first.run, second.run]);
        let runs = database
            .list_dynamic_memory_runs(chat.conversation)
            .expect("runs load");
        assert!(runs.iter().all(|run| run.starting_memory.id == chat.own));
        let before_second = &runs
            .iter()
            .find(|run| run.id == second.run)
            .expect("second")
            .starting_memory;
        assert_eq!(
            before_second
                .items
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            vec![copied(&chat, first.item)]
        );
        let own = database.get(chat.own).expect("own").expect("space");
        assert!(own.revision >= pooled.revision);
        assert_eq!(
            own.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            vec![copied(&chat, first.item), copied(&chat, second.item)]
        );
        assert_eq!(
            summary(&database, chat.own).as_deref(),
            Some("Second summary")
        );
        assert_eq!(cursor(&database, &chat), 4);

        let state = memory_state(&database);
        rerun(&database);
        assert_eq!(memory_state(&database), state);
        assert_eq!(triggers(&database), guards);

        assert!(matches!(
            revert(&database, &chat, first.run, 290),
            Err(Failure::Revert(MemoryCycleRevertError::Dependent { later_run_id })) if later_run_id == second.run
        ));
        let record = revert(&database, &chat, second.run, 300).expect("revert the moved cycle");
        assert_eq!(record.space_id, chat.own);
        assert_eq!(record.restored_summary_run_id, Some(first.run));
        assert_eq!(texts(&database, chat.own), vec!["First fact"]);
        assert_eq!(
            summary(&database, chat.own).as_deref(),
            Some("First summary")
        );
        assert_eq!(cursor(&database, &chat), 2);
        assert_eq!(texts(&database, pool), vec!["First fact", "Second fact"]);
        assert_foreign_keys_hold(&database);
    }

    /// An install that ran migration 0067 and went on: what the chat did in its own space since stays as it is.
    #[test]
    fn upgrade_after_chat_owned_state_keeps_what_the_chat_did_since() {
        let database = Database::open_in_memory_before_migration(71).expect("database");
        let (character, pool) = companion(&database);
        let chat = chat(&database, character, pool, 6);
        let first = cycle(
            &database,
            &chat,
            pool,
            0..2,
            "First summary",
            "First fact",
            100,
        );
        let second = cycle(
            &database,
            &chat,
            pool,
            2..4,
            "Second summary",
            "Second fact",
            200,
        );
        adopt(&database, &chat);
        let manual = MemoryId::new();
        let edit = MemoryManualEdit {
            id: OperationId::new(),
            conversation_id: chat.conversation,
            branch_id: chat.branch,
            conversation_revision: revision(&database, chat.conversation),
            expected_revision: database
                .get(chat.own)
                .expect("own")
                .expect("space")
                .revision,
            space_id: chat.own,
            context_revisions: vec![],
            mutation: MemoryManualMutation::Add {
                item: MemoryItem::written(
                    manual,
                    MemoryShortId::derived(manual),
                    "A manual memory".into(),
                    TimestampMillis::new(250),
                ),
            },
            at: TimestampMillis::new(250),
        };
        database
            .commit_api_operation("memory_add", "manual", "digest", edit.at, |scope| {
                scope
                    .apply_memory_manual_edit(&edit, None)
                    .map_err(Failure::from)
            })
            .expect("manual edit");
        let third = cycle(
            &database,
            &chat,
            chat.own,
            4..6,
            "Third summary",
            "Third fact",
            300,
        );
        // A growth run that named the fresh memories of a pool cycle.
        execute(
            &database,
            "INSERT INTO companion_growth_runs (job_id, conversation_id, character_id, memory_run_id, memory_attempt_id, operation_id, expected_soul_revision, created_at, run_json)
             SELECT job_id, ?1, ?2, run_id, id, 'growth', 1, 260, ?4 FROM dynamic_memory_run_attempts WHERE run_id = ?3",
            params![
                chat.conversation.to_string(),
                character.to_string(),
                second.run.to_string(),
                serde_json::json!({"format_version": 1, "value": {"fresh_memories": [{"id": second.item, "text": "Second fact"}]}}).to_string(),
            ],
        );
        let own_rows = |database: &Database| {
            (
                dump(
                    database,
                    &format!(
                        "SELECT * FROM dynamic_memory_runs WHERE id = '{}'",
                        third.run
                    ),
                ),
                dump(
                    database,
                    &format!(
                        "SELECT * FROM dynamic_memory_background_tool_results WHERE run_id = '{}'",
                        third.run
                    ),
                ),
                dump(database, "SELECT * FROM memory_manual_edits"),
                dump(database, "SELECT * FROM memory_items ORDER BY space_id, id"),
            )
        };
        let since = own_rows(&database);
        let guards = triggers(&database);

        database.apply_migrations_before(73).expect("upgrade");

        assert_eq!(own_rows(&database), since);
        assert_eq!(triggers(&database), guards);
        assert_foreign_keys_hold(&database);
        assert_eq!(
            history(&database, &chat),
            vec![first.run, second.run, third.run]
        );
        assert_eq!(
            text(
                &database,
                "SELECT json_extract(run_json, '$.value.fresh_memories[0].id') FROM companion_growth_runs",
                []
            ),
            copied(&chat, second.item).to_string()
        );
        assert_eq!(
            summary(&database, chat.own).as_deref(),
            Some("Third summary")
        );
        assert_eq!(cursor(&database, &chat), 6);
        let own = database.get(chat.own).expect("own").expect("space");
        assert!(own.revision >= database.get(pool).expect("pool").expect("space").revision);

        let record = revert(&database, &chat, third.run, 400).expect("revert the chat's own cycle");
        assert_eq!(record.restored_summary_run_id, Some(second.run));
        assert_eq!(
            summary(&database, chat.own).as_deref(),
            Some("Second summary")
        );
        assert_eq!(
            texts(&database, chat.own),
            vec!["A manual memory", "First fact", "Second fact"]
        );
        revert(&database, &chat, second.run, 500).expect("revert the moved cycle");
        assert_eq!(
            texts(&database, chat.own),
            vec!["A manual memory", "First fact"]
        );
        assert_eq!(
            summary(&database, chat.own).as_deref(),
            Some("First summary")
        );
    }

    /// Deleting messages rewinds the moved run that read them, also when the delete was still owed at the upgrade.
    #[test]
    fn deleting_messages_takes_back_what_a_moved_run_learned() {
        let database =
            std::rc::Rc::new(Database::open_in_memory_before_migration(71).expect("database"));
        let (character, pool) = companion(&database);
        let owing = launched_chat(&database, character, pool, false);
        let later = launched_chat(&database, character, pool, false);
        cycle(
            &database,
            &owing,
            pool,
            0..2,
            "First summary",
            "First fact",
            1000,
        );
        let undone = cycle(
            &database,
            &owing,
            pool,
            2..4,
            "Second summary",
            "Second fact",
            2000,
        );
        cycle(
            &database,
            &later,
            pool,
            0..2,
            "Early summary",
            "Early fact",
            3000,
        );
        let late = cycle(
            &database,
            &later,
            pool,
            2..4,
            "Late summary",
            "Late fact",
            4000,
        );
        for chat in [&owing, &later] {
            adopt(&database, chat);
        }
        let pending = owed(&database, &owing, 2, "owed-delete");
        let tombstone = database
            .tombstone_suffix(&pending, TimestampMillis::new(5000))
            .expect("tombstone");

        database.apply_migrations_before(73).expect("upgrade");

        assert_eq!(
            database
                .pending_suffix_rewinds(Some(owing.conversation))
                .expect("owed"),
            vec![pending.clone()]
        );
        let receipt = rewind_removed(
            &database,
            &owing,
            2,
            OperationId::from_uuid(tombstone.operation.id.as_uuid()),
            5000,
        )
        .expect("the moved run is found in the chat's own space");
        assert_eq!(receipt.invalid_run_id, Some(undone.run));
        database
            .clear_pending_suffix_rewind(&pending)
            .expect("clear");
        assert!(
            database
                .pending_suffix_rewinds(None)
                .expect("owed")
                .is_empty()
        );
        assert_eq!(
            texts(&database, owing.own),
            vec!["Early fact", "First fact", "Late fact"]
        );
        assert_eq!(
            summary(&database, owing.own).as_deref(),
            Some("First summary")
        );
        assert_eq!(cursor(&database, &owing), 2);

        let fresh = owed(&database, &later, 2, "fresh-delete");
        let tombstone = database
            .tombstone_suffix(&fresh, TimestampMillis::new(6000))
            .expect("tombstone");
        let receipt = rewind_removed(
            &database,
            &later,
            2,
            OperationId::from_uuid(tombstone.operation.id.as_uuid()),
            6000,
        )
        .expect("the moved run is found");
        assert_eq!(receipt.invalid_run_id, Some(late.run));
        database.clear_pending_suffix_rewind(&fresh).expect("clear");
        assert_eq!(
            texts(&database, later.own),
            vec!["Early fact", "First fact", "Second fact"]
        );
        assert_eq!(
            summary(&database, later.own).as_deref(),
            Some("Early summary")
        );
        assert_eq!(cursor(&database, &later), 2);
        assert_eq!(
            texts(&database, pool),
            vec!["Early fact", "First fact", "Late fact", "Second fact"]
        );
        assert_foreign_keys_hold(&database);
    }

    /// A branch forked before a moved run starts from the memory that run started from.
    #[test]
    fn a_fork_before_a_moved_run_starts_from_the_memory_before_it() {
        let database =
            std::rc::Rc::new(Database::open_in_memory_before_migration(71).expect("database"));
        let (character, pool) = companion(&database);
        let chat = launched_chat(&database, character, pool, false);
        cycle(
            &database,
            &chat,
            pool,
            0..2,
            "First summary",
            "First fact",
            1000,
        );
        cycle(
            &database,
            &chat,
            pool,
            2..4,
            "Second summary",
            "Second fact",
            2000,
        );
        adopt(&database, &chat);
        database.apply_migrations_before(73).expect("upgrade");

        let forked = database
            .fork_branch(
                &ForkBranch {
                    conversation_id: chat.conversation,
                    source_branch_id: chat.branch,
                    at_message_id: Some(chat.messages[1].message_id),
                    expected_revision: revision(&database, chat.conversation),
                    operation: token("fork"),
                },
                TimestampMillis::new(3000),
            )
            .expect("fork");
        let seeded = database
            .get_for_branch(chat.conversation, forked.value.branch.id)
            .expect("memory")
            .expect("the fork has its own space");
        assert_eq!(
            seeded
                .items
                .iter()
                .map(|item| item.text.as_str())
                .collect::<Vec<_>>(),
            vec!["First fact"]
        );
        assert_eq!(
            MemorySummaryRepository::summary_cursor(
                database.as_ref(),
                seeded.id,
                chat.conversation,
                forked.value.branch.id
            )
            .expect("cursor"),
            2
        );
        assert_eq!(
            texts(&database, chat.own),
            vec!["First fact", "Second fact"]
        );
        assert_foreign_keys_hold(&database);
    }

    /// Open point 1: an own summary from before the pool ends earlier than the pool progress and must not cause a second extraction.
    #[test]
    fn an_earlier_own_summary_gives_way_to_the_moved_progress_and_a_user_summary_stays() {
        let database = Database::open_in_memory_before_migration(67).expect("database");
        let (character, pool) = companion(&database);
        let model = chat(&database, character, pool, 4);
        let user = chat(&database, character, pool, 4);
        let own = cycle(
            &database,
            &model,
            model.own,
            0..2,
            "Own summary",
            "Own fact",
            100,
        );
        let pooled = cycle(
            &database,
            &model,
            pool,
            2..4,
            "Pool summary",
            "Pool fact",
            200,
        );
        cycle(
            &database,
            &user,
            pool,
            0..2,
            "User chat first",
            "User chat fact",
            300,
        );
        cycle(
            &database,
            &user,
            pool,
            2..4,
            "User chat second",
            "User chat later fact",
            400,
        );
        execute(
            &database,
            "INSERT INTO memory_summaries (space_id, conversation_id, branch_id, origin, text, token_count, window_start, window_end, updated_at)
             VALUES (?1, ?2, ?3, 'user', 'My own words', NULL, 0, 0, 450)",
            params![user.own.to_string(), user.conversation.to_string(), user.branch.to_string()],
        );

        database.apply_migrations_before(73).expect("upgrade");

        assert_eq!(
            summary(&database, model.own).as_deref(),
            Some("Pool summary")
        );
        assert_eq!(cursor(&database, &model), 4);
        assert_eq!(
            cursor(&database, &model),
            u64::try_from(model.messages.len()).expect("count")
        );
        assert_eq!(
            summary(&database, user.own).as_deref(),
            Some("My own words")
        );
        assert_eq!(cursor(&database, &user), 4);
        assert_eq!(history(&database, &model), vec![own.run, pooled.run]);
        let record = revert(&database, &model, pooled.run, 500).expect("revert");
        assert_eq!(record.restored_summary_run_id, Some(own.run));
        assert_eq!(
            summary(&database, model.own).as_deref(),
            Some("Own summary")
        );
        assert_eq!(cursor(&database, &model), 2);
        assert_foreign_keys_hold(&database);
    }

    /// Two chats and two branches on one pool: every run lands on its own chat and branch, and what they restore never shares an id.
    #[test]
    fn chats_and_branches_of_one_pool_keep_apart() {
        let database = Database::open_in_memory_before_migration(67).expect("database");
        let (character, pool) = companion(&database);
        let first = chat(&database, character, pool, 4);
        let second = chat(&database, character, pool, 4);
        let branch = sibling(&database, &first, true);
        let mine = cycle(
            &database,
            &first,
            pool,
            0..2,
            "First chat",
            "First chat fact",
            100,
        );
        let theirs = cycle(
            &database,
            &second,
            pool,
            0..2,
            "Second chat",
            "Second chat fact",
            200,
        );
        let first_deletes = deleting_cycle(
            &database,
            &first,
            pool,
            2..4,
            "First chat deletes",
            theirs.item,
            300,
        );
        let second_deletes = deleting_cycle(
            &database,
            &second,
            pool,
            2..4,
            "Second chat deletes",
            mine.item,
            400,
        );
        select(&database, &branch);
        let forked = cycle(&database, &branch, pool, 0..2, "Branch", "Branch fact", 500);
        select(&database, &first);

        database.apply_migrations_before(73).expect("upgrade");

        for (run, space) in [
            (mine.run, first.own),
            (first_deletes, first.own),
            (theirs.run, second.own),
            (second_deletes, second.own),
            (forked.run, branch.own),
        ] {
            assert_eq!(run_space(&database, run), space);
        }
        assert_eq!(history(&database, &first), vec![mine.run, first_deletes]);
        assert_eq!(
            history(&database, &second),
            vec![theirs.run, second_deletes]
        );
        for chat in [&first, &second] {
            assert!(database.list_dynamic_memory_runs(chat.conversation).is_ok());
        }
        revert(&database, &first, first_deletes, 600).expect("undo the delete in the first chat");
        revert(&database, &second, second_deletes, 700)
            .expect("undo the delete in the second chat");
        let restored = database.get(first.own).expect("memory").expect("space");
        let back = restored
            .items
            .iter()
            .find(|item| item.text == "Second chat fact")
            .expect("restored");
        assert_eq!(back.id, copied(&first, theirs.item));
        assert_eq!(back.source_message_id, None);
        let restored = database.get(second.own).expect("memory").expect("space");
        let back = restored
            .items
            .iter()
            .find(|item| item.text == "First chat fact")
            .expect("restored");
        assert_eq!(back.id, copied(&second, mine.item));
        assert_eq!(texts(&database, branch.own), vec!["Branch fact"]);
        assert_eq!(
            count(
                &database,
                "SELECT count(*) - count(DISTINCT id) FROM memory_items",
                []
            ),
            0
        );
        assert_eq!(texts(&database, pool), vec!["Branch fact"]);
        assert_foreign_keys_hold(&database);
    }

    /// Open point 4 and the quiet corners: a chat without an own space, a chat in the trash and a deleted branch.
    #[test]
    fn a_chat_without_an_own_space_a_trashed_chat_and_a_deleted_branch_are_moved_too() {
        let database = Database::open_in_memory_before_migration(67).expect("database");
        let (character, pool) = companion(&database);
        let bare = chat(&database, character, pool, 4);
        execute(
            &database,
            "DELETE FROM conversation_memory_spaces WHERE conversation_id = ?1 AND pooled = 0",
            [bare.conversation.to_string()],
        );
        let trashed = chat(&database, character, pool, 4);
        let parent = chat(&database, character, pool, 4);
        let deleted = sibling(&database, &parent, false);
        let bare_run = cycle(&database, &bare, pool, 0..2, "Bare", "Bare fact", 100);
        let trashed_run = cycle(
            &database,
            &trashed,
            pool,
            0..2,
            "Trashed",
            "Trashed fact",
            200,
        );
        select(&database, &deleted);
        let deleted_run = cycle(
            &database,
            &deleted,
            pool,
            0..2,
            "Deleted branch",
            "Deleted branch fact",
            300,
        );
        select(&database, &parent);
        execute(
            &database,
            "UPDATE conversations SET lifecycle = 'tombstoned' WHERE id = ?1",
            [trashed.conversation.to_string()],
        );
        execute(
            &database,
            "UPDATE conversation_branches SET status = 'tombstoned' WHERE id = ?1",
            [deleted.branch.to_string()],
        );

        database.apply_migrations_before(73).expect("upgrade");

        let created = own_space(&database, &bare);
        assert_eq!(run_space(&database, bare_run.run), created);
        assert_eq!(
            texts(&database, created),
            vec!["Bare fact", "Deleted branch fact", "Trashed fact"]
        );
        assert_eq!(summary(&database, created).as_deref(), Some("Bare"));
        let bare = Chat {
            own: created,
            ..bare
        };
        assert_eq!(cursor(&database, &bare), 2);
        assert_eq!(history(&database, &bare), vec![bare_run.run]);
        assert_eq!(run_space(&database, trashed_run.run), trashed.own);
        assert_eq!(texts(&database, trashed.own).len(), 3);
        let branch_space = own_space(&database, &deleted);
        assert_eq!(run_space(&database, deleted_run.run), branch_space);
        assert!(texts(&database, branch_space).is_empty());
        assert_eq!(
            count(
                &database,
                &format!(
                    "SELECT count(*) FROM dynamic_memory_runs WHERE space_id IN {}",
                    super::POOLS
                ),
                []
            ),
            0
        );
        assert_foreign_keys_hold(&database);
    }

    /// A chat whose stored rows cannot be read is left exactly as it was; the others move and the start goes on.
    #[test]
    fn a_chat_with_broken_rows_is_skipped_and_a_group_run_stays_untouched() {
        let database = Database::open_in_memory_before_migration(71).expect("database");
        let (character, pool) = companion(&database);
        let sound = chat(&database, character, pool, 4);
        let broken = chat(&database, character, pool, 4);
        let group = chat(&database, character, pool, 4);
        let moved = cycle(&database, &sound, pool, 0..2, "Sound", "Sound fact", 100);
        cycle(
            &database,
            &broken,
            pool,
            0..2,
            "Broken first",
            "Broken fact",
            200,
        );
        let stuck = cycle(
            &database,
            &broken,
            pool,
            2..4,
            "Broken second",
            "Broken later fact",
            300,
        );
        // A group run stores a perspective memory in a group space and names the pool copy it wrote back.
        execute(
            &database,
            "UPDATE conversations SET kind = 'group' WHERE id = ?1",
            [group.conversation.to_string()],
        );
        let perspective = MemoryId::new();
        let pool_copy = moved.item;
        let group_run = cycle_with(
            &database,
            &group,
            group.own,
            0..2,
            "Group",
            400,
            "create_memory",
            |_| MemoryToolOutcome::PerspectiveCreated {
                character_id: character,
                id: perspective,
                short_id: MemoryShortId::derived(perspective),
                text: "A perspective".into(),
                pool_id: Some(pool_copy),
            },
        );
        for chat in [&sound, &broken] {
            adopt(&database, chat);
        }
        execute(
            &database,
            "INSERT INTO dynamic_memory_duplicate_consolidations (run_id, phase_json) VALUES (?1, 'not json')",
            [stuck.run.to_string()],
        );
        let of_chat = |database: &Database, chat: &Chat, run: Option<DynamicMemoryRunId>| {
            let conversation = chat.conversation;
            let mut state = vec![
                dump(
                    database,
                    &format!(
                        "SELECT * FROM dynamic_memory_runs WHERE conversation_id = '{conversation}' ORDER BY id"
                    ),
                ),
                dump(
                    database,
                    &format!(
                        "SELECT * FROM dynamic_memory_background_tool_results WHERE run_id IN (SELECT id FROM dynamic_memory_runs WHERE conversation_id = '{conversation}') ORDER BY run_id, call_id"
                    ),
                ),
                dump(
                    database,
                    &format!(
                        "SELECT * FROM dynamic_memory_summary_checkpoints WHERE run_id IN (SELECT id FROM dynamic_memory_runs WHERE conversation_id = '{conversation}') ORDER BY run_id"
                    ),
                ),
                dump(
                    database,
                    &format!(
                        "SELECT * FROM dynamic_memory_background_round_settlements WHERE run_id IN (SELECT id FROM dynamic_memory_runs WHERE conversation_id = '{conversation}') ORDER BY run_id"
                    ),
                ),
                dump(
                    database,
                    &format!("SELECT * FROM memory_spaces WHERE id = '{}'", chat.own),
                ),
                dump(
                    database,
                    &format!(
                        "SELECT * FROM memory_items WHERE space_id = '{}' ORDER BY id",
                        chat.own
                    ),
                ),
                dump(
                    database,
                    &format!(
                        "SELECT * FROM memory_summaries WHERE space_id = '{}'",
                        chat.own
                    ),
                ),
                dump(
                    database,
                    &format!(
                        "SELECT * FROM memory_synced_cursors WHERE conversation_id = '{conversation}'"
                    ),
                ),
            ];
            if let Some(run) = run {
                state.push(dump(database, &format!("SELECT * FROM dynamic_memory_duplicate_consolidations WHERE run_id = '{run}'")));
            }
            state
        };
        let broken_before = of_chat(&database, &broken, Some(stuck.run));
        let group_before = of_chat(&database, &group, None);
        let pool_before = database.get(pool).expect("pool").expect("space");
        let guards = triggers(&database);

        database
            .apply_migrations_before(73)
            .expect("the start is never blocked");

        assert_eq!(of_chat(&database, &broken, Some(stuck.run)), broken_before);
        assert_eq!(run_space(&database, stuck.run), pool);
        assert_eq!(of_chat(&database, &group, None), group_before);
        assert_eq!(run_space(&database, group_run), group.own);
        assert_eq!(run_space(&database, moved.run), sound.own);
        assert_eq!(history(&database, &sound), vec![moved.run]);
        assert_eq!(
            database.get(pool).expect("pool").expect("space"),
            pool_before
        );
        assert_eq!(triggers(&database), guards);
        assert_foreign_keys_hold(&database);
        let state = memory_state(&database);
        rerun(&database);
        assert_eq!(memory_state(&database), state);
        assert_eq!(triggers(&database), guards);
    }

    /// Messages deleted after migration 0067 were deleted without rewinding the pool runs; such a branch keeps its old state.
    #[test]
    fn a_branch_whose_messages_were_deleted_while_its_runs_were_out_of_sight_stays_in_the_pool() {
        let database = Database::open_in_memory_before_migration(71).expect("database");
        let (character, pool) = companion(&database);
        let chat = chat(&database, character, pool, 4);
        cycle(
            &database,
            &chat,
            pool,
            0..2,
            "First summary",
            "First fact",
            100,
        );
        let unseen = cycle(
            &database,
            &chat,
            pool,
            2..4,
            "Second summary",
            "Second fact",
            200,
        );
        adopt(&database, &chat);
        execute(
            &database,
            "UPDATE conversation_messages SET visibility = 'tombstoned', updated_at = 9000000000000000 WHERE id = ?1",
            [chat.messages[3].message_id.to_string()],
        );
        let state = memory_state(&database);

        database.apply_migrations_before(73).expect("upgrade");

        assert_eq!(memory_state(&database), state);
        assert_eq!(run_space(&database, unseen.run), pool);
    }

    /// A run that was still working at the upgrade goes on in the chat's own space.
    #[test]
    fn a_run_in_flight_at_the_upgrade_continues_in_the_chats_own_space() {
        let database = Database::open_in_memory_before_migration(67).expect("database");
        let (character, pool) = companion(&database);
        let chat = chat(&database, character, pool, 4);
        let attempt = checkpointed_window(
            &database,
            chat.conversation,
            pool,
            &chat.messages[0..2],
            "Open summary",
            100,
            0,
        );
        let early = MemoryId::new();
        settle_round(
            &database,
            pool,
            attempt.run_id,
            attempt.id,
            0,
            102,
            "create_memory",
            |items| create(items, early, "Early fact", None, 103),
        );

        database.apply_migrations_before(73).expect("upgrade");

        assert_eq!(run_space(&database, attempt.run_id), chat.own);
        let settled = database
            .load_dynamic_memory_round_settlement(attempt.run_id, attempt.id, 0)
            .expect("settlement")
            .expect("the settled round is replayed from storage");
        assert_eq!(settled.space_id, chat.own);
        assert!(matches!(
            &settled.results[0].outcome,
            MemoryToolOutcome::Created { id, .. } if *id == copied(&chat, early)
        ));
        let child = DynamicMemoryAttemptId::new();
        let recovered = database
            .recover_dynamic_memory_attempt(NewDynamicMemoryAttemptRecovery {
                run_id: attempt.run_id,
                parent_attempt_id: attempt.id,
                child_attempt_id: child,
                job_id: JobId::new(),
                job_attempt: None,
                now: TimestampMillis::new(200),
            })
            .expect("recover the interrupted attempt");
        let late = MemoryId::new();
        settle_round(
            &database,
            chat.own,
            attempt.run_id,
            child,
            1,
            202,
            "create_memory",
            |items| create(items, late, "Late fact", None, 203),
        );
        finish(&database, &recovered.child, true, 210);
        assert_eq!(texts(&database, chat.own), vec!["Early fact", "Late fact"]);
        assert_eq!(texts(&database, pool), vec!["Early fact"]);
        assert_eq!(
            summary(&database, chat.own).as_deref(),
            Some("Open summary")
        );
        assert_eq!(cursor(&database, &chat), 2);
        assert_eq!(history(&database, &chat), vec![attempt.run_id]);
        revert(&database, &chat, attempt.run_id, 300).expect("revert the continued cycle");
        assert!(texts(&database, chat.own).is_empty());
        assert_foreign_keys_hold(&database);
    }

    /// A backup from before chat-owned state keeps the relationship beside the session, shared per character and persona; the restored chat carries it in its message log, and nothing is exported as shared again.
    #[test]
    fn an_older_backup_restores_its_shared_relationship_into_the_log_of_the_chat() {
        use crate::backup::restore_writer::tests::{assert_backup_round_trip, restore_adjusted};
        use lettuce_companions::{
            CompanionStateOwner, CompanionStateRepository, RelationshipState,
        };

        let database = std::rc::Rc::new(Database::open_in_memory().expect("database"));
        let character = stored_character(&database);
        let chat = launched_chat(&database, character, None, true);
        store_fixture_model_snapshots(&database);
        let shared = RelationshipState {
            closeness: 0.3,
            trust: 0.7,
            affection: 0.2,
            tension: 0.1,
            stability: 0.5,
            interaction_count: 4,
            last_interaction_at: TimestampMillis::new(5),
        };
        let (graph, restored) = restore_adjusted(&database, |graph| {
            // What the export writes today: no shared relationship, none beside a session.
            assert!(graph.companion_state.relationships.is_empty());
            assert!(
                graph
                    .companion_state
                    .sessions
                    .iter()
                    .all(|session| session.private_relationships.is_none())
            );
            graph.companion_state.version = 3;
            graph.companion_effects.version = 3;
            graph.companion_effects.message_effects.clear();
            graph.companion_state.relationships.push(
                lettuce_transfer::BackupCompanionRelationship {
                    character_id: character,
                    persona_id: None,
                    state: shared.clone(),
                    revision: Revision::INITIAL,
                    created_at: TimestampMillis::new(1),
                    updated_at: TimestampMillis::new(5),
                },
            );
        });
        assert_eq!(graph.companion_state.relationships.len(), 1);

        let owner = CompanionStateOwner {
            conversation_id: chat.conversation,
            character_id: character,
            persona_id: None,
        };
        let state = CompanionStateRepository::get(&restored, owner)
            .expect("read")
            .expect("state")
            .state;
        assert_eq!(state.relationship_state, shared);
        assert_eq!(
            dump(
                &restored,
                "SELECT json_extract(calculated_state_json, '$.relationship_state.trust'),
                        json_extract(calculated_state_json, '$.relationship_state.interaction_count')
                   FROM companion_message_effects",
            ),
            vec!["Real(0.7)|Integer(4)".to_owned()]
        );
        assert_eq!(
            count(
                &restored,
                "SELECT count(*) FROM sqlite_master WHERE name IN ('companion_relationship_states', 'group_companion_persona_applications')",
                [],
            ),
            0
        );
        assert_foreign_keys_hold(&restored);
        let exported = assert_backup_round_trip(&restored);
        assert!(exported.companion_state.relationships.is_empty());
        assert!(
            exported
                .companion_state
                .sessions
                .iter()
                .all(|session| session.private_relationships.is_none())
        );
        assert!(exported.group_companion.persona_applications.is_empty());
        let restored_again = CompanionStateRepository::get(&restored, owner)
            .expect("read")
            .expect("state")
            .state;
        assert_eq!(restored_again.relationship_state, shared);
    }

    /// The moved state exports as a valid backup, and an older backup with pool runs, edits and rewinds is moved while it is restored.
    #[test]
    fn a_backup_round_trips_after_the_move_and_an_older_backup_is_moved_on_restore() {
        use crate::backup::restore_writer::tests::{
            assert_backup_round_trip, assert_nothing_shared, carry_pools, restore_adjusted,
        };

        let database =
            std::rc::Rc::new(Database::open_in_memory_before_migration(71).expect("database"));
        let (character, pool) = stored_companion(&database);
        let chat = launched_chat(&database, character, pool, true);
        // A manual edit from the time the chat wrote to the pool.
        let manual = MemoryId::new();
        let edit = MemoryManualEdit {
            id: OperationId::new(),
            conversation_id: chat.conversation,
            branch_id: chat.branch,
            conversation_revision: revision(&database, chat.conversation),
            expected_revision: Revision::INITIAL,
            space_id: chat.own,
            context_revisions: vec![],
            mutation: MemoryManualMutation::Add {
                item: MemoryItem::written(
                    manual,
                    MemoryShortId::derived(manual),
                    "A manual memory".into(),
                    TimestampMillis::new(900),
                ),
            },
            at: TimestampMillis::new(900),
        };
        database
            .commit_api_operation("memory_add", "manual", "digest", edit.at, |scope| {
                scope
                    .apply_memory_manual_edit(&edit, None)
                    .map_err(Failure::from)
            })
            .expect("manual edit");
        execute(
            &database,
            "UPDATE memory_manual_edits SET space_id = ?2, history_json = replace(history_json, ?1, ?2)",
            params![chat.own.to_string(), pool.to_string()],
        );
        execute(
            &database,
            "UPDATE memory_items SET space_id = ?2 WHERE space_id = ?1",
            params![chat.own.to_string(), pool.to_string()],
        );
        let first = cycle(
            &database,
            &chat,
            pool,
            0..2,
            "First summary",
            "First fact",
            1000,
        );
        let second = cycle(
            &database,
            &chat,
            pool,
            2..4,
            "Second summary",
            "Second fact",
            2000,
        );
        let rewound = OperationId::new();
        database
            .rewind_dynamic_memory_suffix(DynamicMemorySuffixRewind {
                operation_id: rewound,
                conversation_id: chat.conversation,
                invalid_run_id: Some(second.run),
                expected_memory_revision: database
                    .get(pool)
                    .expect("pool")
                    .expect("space")
                    .revision,
                invalidated_effect_ids: Vec::new(),
                at: TimestampMillis::new(2500),
            })
            .expect("a rewind in the pool");
        let third = cycle(
            &database,
            &chat,
            pool,
            2..4,
            "Third summary",
            "Third fact",
            3000,
        );
        store_fixture_model_snapshots(&database);
        let moved = |database: &Database| {
            assert_eq!(
                history(database, &chat),
                vec![first.run, second.run, third.run]
            );
            let own = database.get(chat.own).expect("own").expect("space");
            assert_eq!(
                own.items.iter().map(|item| item.id).collect::<Vec<_>>(),
                vec![
                    copied(&chat, manual),
                    copied(&chat, first.item),
                    copied(&chat, third.item)
                ]
            );
            assert_eq!(cursor(database, &chat), 4);
            assert_eq!(
                summary(database, chat.own).as_deref(),
                Some("Third summary")
            );
            assert_eq!(
                text(
                    database,
                    "SELECT space_id || '/' || json_extract(history_json, '$.after_item.id') FROM memory_manual_edits",
                    []
                ),
                format!("{}/{}", chat.own, copied(&chat, manual))
            );
            let receipt = database
                .get_dynamic_memory_suffix_rewind(rewound)
                .expect("receipt")
                .expect("the rewind receipt moved along");
            assert_eq!(receipt.memory.id, chat.own);
            assert_nothing_shared(database);
        };

        let (_, restored) = restore_adjusted(&database, |graph| {
            carry_pools(&database, graph);
            graph.companion_state.version = 3;
        });
        moved(&restored);
        assert_backup_round_trip(&restored);
        revert(&restored, &chat, third.run, 4000).expect("revert in the restored database");
        assert_eq!(
            texts(&restored, chat.own),
            vec!["A manual memory", "First fact"]
        );
        assert_eq!(
            summary(&restored, chat.own).as_deref(),
            Some("First summary")
        );
        assert_backup_round_trip(&restored);

        adopt(&database, &chat);
        database.apply_remaining_migrations().expect("upgrade");
        moved(&database);
        assert_backup_round_trip(&database);
    }

    /// The relationship row a session pointed at before chat-owned state.
    fn shared_relationship(database: &Database, character: CharacterId) {
        execute(
            database,
            "INSERT INTO companion_relationship_states (character_id, persona_key, persona_id, closeness, trust, affection, tension, stability, interaction_count, last_interaction_at, revision, created_at, updated_at)
             VALUES (?1, '__default__', NULL, 0.3, 0.7, 0.2, 0.1, 0.5, 4, 5, 1, 1, 5)",
            [character.to_string()],
        );
    }

    /// States the former memory switch of a companion as off, the way an older app version stored it.
    fn stop_sharing(database: &Database, character: CharacterId) {
        let mut connection = database.connection().expect("connection");
        let transaction = connection.transaction().expect("transaction");
        crate::companion_chat_state_migration::state_sharing_in(
            &transaction,
            character,
            Some(false),
            None,
        )
        .expect("stored switch");
        transaction.commit().expect("commit");
        drop(connection);
        assert_eq!(
            count(
                database,
                "SELECT json_extract(defaults_json, '$.value.companion_soul.shareMemoryAcrossChats') FROM characters WHERE id = ?1",
                [character.to_string()],
            ),
            0
        );
    }

    /// A companion that stopped sharing sent its chats back to their own spaces; the runs they had made in the pool were out of their sight and stay there, so nothing is extracted twice or named without being there.
    #[test]
    fn a_chat_whose_companion_stopped_sharing_keeps_its_pool_runs_in_the_pool() {
        let database = Database::open_in_memory_before_migration(67).expect("database");
        let (character, pool) = stored_companion(&database);
        shared_relationship(&database, character);
        let chat = chat(&database, character, pool, 6);
        let shared_time = cycle(
            &database,
            &chat,
            pool,
            0..4,
            "Pool summary",
            "Pool fact",
            100,
        );
        stop_sharing(&database, character);
        let own_time = cycle(
            &database,
            &chat,
            chat.own,
            0..2,
            "Own summary",
            "Own fact",
            200,
        );
        let state = memory_state(&database);
        let guards = triggers(&database);

        database.apply_migrations_before(73).expect("upgrade");

        assert_eq!(memory_state(&database), state);
        assert_eq!(triggers(&database), guards);
        assert_eq!(run_space(&database, shared_time.run), pool);
        assert_eq!(run_space(&database, own_time.run), chat.own);
        assert_eq!(texts(&database, chat.own), vec!["Own fact"]);
        assert_eq!(summary(&database, chat.own).as_deref(), Some("Own summary"));
        // The chat goes on where its own space stood, as it did before the upgrade.
        assert_eq!(cursor(&database, &chat), 2);
        assert_eq!(history(&database, &chat), vec![own_time.run]);
        assert_foreign_keys_hold(&database);
    }

    /// A pooled chat that never got a companion session was passed over by migration 0067; it takes the pool along here, unless its companion had stopped sharing.
    #[test]
    fn a_pooled_chat_without_a_companion_session_takes_the_pool_along() {
        let database = Database::open_in_memory_before_migration(67).expect("database");
        let (character, pool) = stored_companion(&database);
        let (private, private_pool) = stored_companion(&database);
        for character in [character, private] {
            shared_relationship(&database, character);
        }
        stop_sharing(&database, private);
        let other = chat(&database, character, pool, 4);
        let with_space = chat(&database, character, pool, 4);
        let bare = chat(&database, character, pool, 4);
        let unshared = chat(&database, private, private_pool, 4);
        for chat in [&with_space, &bare, &unshared] {
            execute(
                &database,
                "DELETE FROM companion_session_states WHERE conversation_id = ?1",
                [chat.conversation.to_string()],
            );
        }
        execute(
            &database,
            "DELETE FROM conversation_memory_spaces WHERE conversation_id = ?1 AND pooled = 0",
            [bare.conversation.to_string()],
        );
        cycle(&database, &other, pool, 0..2, "Other", "Other fact", 100);
        let mine = cycle(&database, &with_space, pool, 0..2, "Mine", "My fact", 200);
        let bare_run = cycle(&database, &bare, pool, 0..2, "Bare", "Bare fact", 300);
        let unshared_run = cycle(
            &database,
            &unshared,
            private_pool,
            0..2,
            "Private",
            "Private fact",
            400,
        );
        let guards = triggers(&database);

        database.apply_migrations_before(73).expect("upgrade");

        let pooled = vec!["Bare fact", "My fact", "Other fact"];
        assert_eq!(texts(&database, with_space.own), pooled);
        assert_eq!(run_space(&database, mine.run), with_space.own);
        assert_eq!(summary(&database, with_space.own).as_deref(), Some("Mine"));
        assert_eq!(cursor(&database, &with_space), 2);
        assert_eq!(history(&database, &with_space), vec![mine.run]);
        let own = database.get(with_space.own).expect("own").expect("space");
        assert!(
            own.items
                .iter()
                .any(|item| item.id == copied(&with_space, mine.item))
        );
        let created = own_space(&database, &bare);
        assert_eq!(texts(&database, created), pooled);
        assert_eq!(run_space(&database, bare_run.run), created);
        assert_eq!(texts(&database, other.own), pooled);
        // The companion that had stopped sharing: nothing is copied and the run stays.
        assert!(texts(&database, unshared.own).is_empty());
        assert_eq!(run_space(&database, unshared_run.run), private_pool);
        assert_eq!(triggers(&database), guards);
        assert_foreign_keys_hold(&database);
        let state = memory_state(&database);
        rerun(&database);
        assert_eq!(memory_state(&database), state);
        revert(&database, &with_space, mine.run, 500).expect("revert the moved cycle");
        assert_eq!(
            texts(&database, with_space.own),
            vec!["Bare fact", "Other fact"]
        );
    }

    /// An older backup of a companion that had stopped sharing restores like the upgrade leaves it: nothing of the pool reaches the chat, not even a branch that gets its own space only now.
    #[test]
    fn restoring_an_older_backup_of_an_unshared_companion_ends_like_the_upgrade() {
        use crate::backup::restore_writer::tests::{
            assert_nothing_shared, carry_pools, restore_adjusted,
        };
        use lettuce_transfer::LegacyCharacterSharing;

        let database =
            std::rc::Rc::new(Database::open_in_memory_before_migration(71).expect("database"));
        let (character, pool) = stored_companion(&database);
        let chat = launched_chat(&database, character, pool, true);
        let pooled = cycle(
            &database,
            &chat,
            pool,
            0..2,
            "Pool summary",
            "Pool fact",
            1000,
        );
        let forked = database
            .fork_branch(
                &ForkBranch {
                    conversation_id: chat.conversation,
                    source_branch_id: chat.branch,
                    at_message_id: Some(chat.messages[1].message_id),
                    expected_revision: revision(&database, chat.conversation),
                    operation: token("fork"),
                },
                TimestampMillis::new(1500),
            )
            .expect("fork");
        let branch = forked.value.branch.id;
        // A branch from the time only the pool was read has no space of its own.
        for sql in [
            "DELETE FROM memory_items WHERE space_id IN (SELECT space_id FROM conversation_memory_spaces WHERE branch_id = ?1 AND pooled = 0)",
            "DELETE FROM conversation_memory_spaces WHERE branch_id = ?1 AND pooled = 0",
        ] {
            execute(&database, sql, [branch.to_string()]);
        }
        execute(
            &database,
            "DELETE FROM memory_spaces WHERE id NOT IN (SELECT space_id FROM conversation_memory_spaces)",
            [],
        );
        store_fixture_model_snapshots(&database);
        let outcome = |database: &Database| {
            let branch_space: MemorySpaceId = text(
                database,
                "SELECT space_id FROM conversation_memory_spaces WHERE conversation_id = ?1 AND branch_id = ?2 AND pooled = 0",
                params![chat.conversation.to_string(), branch.to_string()],
            )
            .parse()
            .expect("the branch has its own space");
            assert_nothing_shared(database);
            (
                texts(database, chat.own),
                texts(database, branch_space),
                count(
                    database,
                    "SELECT count(*) FROM dynamic_memory_runs WHERE id = ?1",
                    [pooled.run.to_string()],
                ),
                database.get(pool).expect("memory").is_none(),
                summary(database, chat.own),
                cursor(database, &chat),
            )
        };

        let (_, restored) = restore_adjusted(&database, |graph| {
            carry_pools(&database, graph);
            graph.companion_state.version = 3;
            graph.legacy_sharing.characters.insert(
                character,
                LegacyCharacterSharing {
                    memory: Some(false),
                    soul_growth: None,
                },
            );
        });
        let after_restore = outcome(&restored);
        assert_eq!(after_restore, (Vec::new(), Vec::new(), 0, true, None, 0));

        stop_sharing(&database, character);
        adopt(&database, &chat);
        database.apply_remaining_migrations().expect("upgrade");
        assert_eq!(outcome(&database), after_restore);
    }

    /// One start from before chat-owned state runs 0067, 0070, 0071, 0072 and 0073 in a row: a 1:1 chat and a group chat of the same companion each end with their own Soul, memories and relationship.
    #[test]
    fn one_upgrade_across_all_chat_owned_steps_hands_a_direct_and_a_group_chat_their_state() {
        use lettuce_companions::{
            CompanionSoulConfig, CompanionStateOwner, CompanionStateRepository,
            initial_group_member_state, initial_group_relationship,
        };

        let database = Database::open_in_memory_before_migration(67).expect("database");
        let (character, pool) = stored_companion(&database);
        shared_relationship(&database, character);
        execute(
            &database,
            "INSERT INTO companion_soul_states (character_id, scope, revision, created_at, updated_at) VALUES (?1, '', 1, 1, 5)
             ON CONFLICT(character_id, scope) DO UPDATE SET updated_at = 5",
            [character.to_string()],
        );
        execute(
            &database,
            "INSERT INTO companion_soul_facts (character_id, scope, id, ordinal, category, value, kind, policy, slot, confidence, evidence_count, weight, valid_from, locked, created_at)
             VALUES (?1, '', 'grown', 99, 'traits', 'Learned to juggle', 'add', 'current', 'juggling', 0.5, 1, 0.5, 1, 0, 1)",
            [character.to_string()],
        );
        let direct = chat(&database, character, pool, 4);
        let first = cycle(
            &database,
            &direct,
            pool,
            0..2,
            "First summary",
            "First fact",
            100,
        );
        let second = cycle(
            &database,
            &direct,
            pool,
            2..4,
            "Second summary",
            "Second fact",
            200,
        );

        // A group chat in companion mode with the same companion, stored as that schema held it.
        let (group, conversation, branch, message) = (
            GroupId::new(),
            ConversationId::new(),
            ConversationBranchId::new(),
            MessageId::new(),
        );
        let (user, member, message_revision) = (
            ConversationParticipantId::new(),
            ConversationParticipantId::new(),
            MessageRevisionId::new(),
        );
        let mut connection = database.connection().expect("connection");
        let stored = connection.transaction().expect("transaction");
        stored.execute(
            "INSERT INTO groups (id,status,name,normalized_name,chat_mode,persona_selection_kind,speaker_selection,memory_policy,disable_character_lorebooks,presentation_json,revision,created_at,updated_at,companion_mode)
             VALUES (?1,'active','Cast','cast','roleplay','inherit','heuristic','manual',1,'{\"format_version\":1,\"value\":{}}',1,1,1,1)",
            [group.to_string()],
        )
        .expect("older group chat");
        stored.execute(
            "INSERT INTO conversations (id, kind, lifecycle, title, active_branch_id, kind_json, revision, created_at, updated_at)
             VALUES (?1, 'group', 'active', 'Group', ?2, ?3, 1, 1, 1)",
            params![
                conversation.to_string(),
                branch.to_string(),
                serde_json::json!({
                    "format_version": 1,
                    "value": {"kind": "group", "details": {"group": {"source_id": group, "persona": {"kind": "disabled"}}}},
                })
                .to_string()
            ],
        )
        .expect("older group chat");
        stored.execute(
            "INSERT INTO conversation_branches (conversation_id, id, status, revision, created_at, updated_at)
             VALUES (?1, ?2, 'active', 1, 1, 1)",
            params![conversation.to_string(), branch.to_string()],
        )
        .expect("older group chat");
        for (participant, role, ordinal, kind, source) in [
            (user, "user", 0, "user", None),
            (
                member,
                "character",
                1,
                "character",
                Some(character.to_string()),
            ),
        ] {
            stored.execute(
                "INSERT INTO conversation_participants (conversation_id, id, role, ordinal, source_kind, source_id, enabled, muted, display_name, model_selection_json, revision, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 0, 'Member', '{\"format_version\":1}', 1, 1, 1)",
                params![conversation.to_string(), participant.to_string(), role, ordinal, kind, source],
            )
            .expect("older group chat");
        }
        stored.execute(
            "INSERT INTO conversation_messages (conversation_id, id, branch_id, parent_message_id, author_participant_id, role, timeline_ordinal, logical_time, effective_time, visibility, pinned, scene_edited, active_revision_id, revision, created_at, updated_at)
             VALUES (?1, ?2, ?3, NULL, ?4, 'user', 1, 10, 10, 'visible', 0, 0, ?5, 1, 10, 10)",
            params![conversation.to_string(), message.to_string(), branch.to_string(), user.to_string(), message_revision.to_string()],
        )
        .expect("older group chat");
        stored.execute(
            "UPDATE conversation_branches SET head_message_id = ?3 WHERE conversation_id = ?1 AND id = ?2",
            params![conversation.to_string(), branch.to_string(), message.to_string()],
        )
        .expect("older group chat");
        stored.execute(
            "INSERT INTO conversation_message_revisions (conversation_id, id, message_id, branch_id, sequence, parts_json, authored_at)
             VALUES (?1, ?2, ?3, ?4, 1, '{\"format_version\":1}', 10)",
            params![conversation.to_string(), message_revision.to_string(), message.to_string(), branch.to_string()],
        )
        .expect("older group chat");
        stored.execute(
            "INSERT INTO group_companion_checkpoints (conversation_id, message_id, character_id, emotional_state_json, member_relationships_json, created_at)
             VALUES (?1, ?2, ?3, ?4, '[]', 10)",
            params![
                conversation.to_string(),
                message.to_string(),
                character.to_string(),
                serde_json::to_string(&initial_group_member_state(&CompanionSoulConfig::default()).emotional_state)
                    .expect("emotional state")
            ],
        )
        .expect("older group chat");
        stored.execute(
            "INSERT INTO group_companion_effects (conversation_id, message_id, character_id, ordinal, effect_json)
             VALUES (?1, ?2, ?3, 0, ?4)",
            params![
                conversation.to_string(),
                message.to_string(),
                character.to_string(),
                serde_json::json!({
                    "reason": "social_event",
                    "social_event": "apology",
                    "relationship_change": {
                        "target": {"kind": "persona", "persona_id": null},
                        "delta": {"closeness": 0.0, "trust": 0.25, "affection": 0.0, "tension": 0.0, "stability": 0.0},
                    },
                })
                .to_string()
            ],
        )
        .expect("older group chat");
        stored.commit().expect("commit");
        drop(connection);
        assert_foreign_keys_hold(&database);

        database.apply_remaining_migrations().expect("upgrade");

        assert_foreign_keys_hold(&database);
        crate::backup::restore_writer::tests::assert_nothing_shared(&database);
        // The 1:1 chat: Soul, memories, runs on its own space, and the relationship it shared.
        let grown = |scope: String| {
            count(
                &database,
                "SELECT count(*) FROM companion_soul_facts WHERE character_id = ?1 AND scope = ?2 AND id = 'grown'",
                params![character.to_string(), scope],
            )
        };
        assert_eq!(grown(direct.conversation.to_string()), 1);
        assert_eq!(
            texts(&database, direct.own),
            vec!["First fact", "Second fact"]
        );
        for run in [first.run, second.run] {
            assert_eq!(run_space(&database, run), direct.own);
        }
        assert_eq!(history(&database, &direct), vec![first.run, second.run]);
        assert_eq!(
            summary(&database, direct.own).as_deref(),
            Some("Second summary")
        );
        assert_eq!(cursor(&database, &direct), 4);
        let relationship = CompanionStateRepository::get(
            &database,
            CompanionStateOwner {
                conversation_id: direct.conversation,
                character_id: character,
                persona_id: None,
            },
        )
        .expect("read")
        .expect("state")
        .state
        .relationship_state;
        assert_eq!(
            (relationship.trust, relationship.interaction_count),
            (0.7, 4)
        );
        // The group chat: the same Soul, the pool in the member's perspective space, and the relationship its own effects produce.
        assert_eq!(grown(conversation.to_string()), 1);
        assert_eq!(
            dump(
                &database,
                &format!(
                    "SELECT item.text FROM group_companion_memory_spaces binding
                       JOIN memory_items item ON item.space_id = binding.space_id
                      WHERE binding.conversation_id = '{conversation}' AND binding.branch_id = '{branch}'
                        AND binding.character_id = '{character}' ORDER BY item.text"
                ),
            ),
            vec!["Text(\"First fact\")", "Text(\"Second fact\")"]
        );
        let state = lettuce_companions::GroupCompanionRepository::group_member_states_at(
            &database,
            conversation,
            message,
        )
        .expect("states")
        .remove(&character)
        .expect("member");
        let [relationship] = state.persona_relationships.as_slice() else {
            panic!("one relationship to the user expected");
        };
        assert_eq!(relationship.persona_id, None);
        let trust = relationship.state.trust;
        let baseline = initial_group_relationship(&CompanionSoulConfig::default());
        assert!((trust - (baseline.trust + 0.25)).abs() < 1e-9);
        assert!(
            MemoryRepository::get(&database, pool)
                .expect("memory")
                .is_none()
        );
        assert_eq!(
            count(
                &database,
                "SELECT count(*) FROM sqlite_master WHERE name IN ('companion_relationship_states', 'group_companion_persona_applications', 'group_companion_checkpoints', 'group_companion_effects')",
                [],
            ),
            0
        );

        let state = |database: &Database| {
            let mut state: Vec<_> = MEMORY_STATE
                .iter()
                .filter(|sql| !sql.contains("companion_memory_pools"))
                .map(|sql| dump(database, sql))
                .collect();
            for sql in [
                "SELECT * FROM schema_migrations ORDER BY id",
                "SELECT * FROM companion_soul_states ORDER BY character_id, scope",
                "SELECT * FROM companion_soul_facts ORDER BY character_id, scope, id",
                "SELECT * FROM companion_message_effects ORDER BY conversation_id, message_id",
                "SELECT * FROM companion_session_states ORDER BY conversation_id",
                "SELECT * FROM group_companion_memory_spaces ORDER BY conversation_id, branch_id, character_id",
                "SELECT name, sql FROM sqlite_master ORDER BY type, name",
            ] {
                state.push(dump(database, sql));
            }
            state
        };
        let settled = state(&database);
        database
            .apply_remaining_migrations()
            .expect("a second start changes nothing");
        assert_eq!(state(&database), settled);
        assert_foreign_keys_hold(&database);
    }

    /// The warnings the retirement of the pools wrote, as one text per event.
    #[derive(Clone, Default)]
    struct Warnings(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl tracing::Subscriber for Warnings {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() == tracing::Level::WARN
                && metadata.target().ends_with("companion_pool_retirement")
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct Fields(String);
            impl tracing::field::Visit for Fields {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    self.0.push_str(&format!("{}={value:?};", field.name()));
                }
            }
            let mut fields = Fields(String::new());
            event.record(&mut fields);
            self.0.lock().expect("warnings").push(fields.0);
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    fn upgrade_logged(database: &Database) -> Vec<String> {
        let warnings = Warnings::default();
        tracing::subscriber::with_default(warnings.clone(), || {
            database
                .apply_remaining_migrations()
                .expect("the start is never blocked");
        });
        warnings.0.lock().expect("warnings").clone()
    }

    fn run_count(database: &Database, run: DynamicMemoryRunId) -> i64 {
        count(
            database,
            "SELECT count(*) FROM dynamic_memory_runs WHERE id = ?1",
            [run.to_string()],
        )
    }

    /// Migration 0073 on a chat whose runs could not be moved: the runs go with the pool and are logged, the memories the chat took along stay, and the other chat loses nothing.
    #[test]
    fn runs_that_could_not_be_moved_go_with_the_pool_and_are_logged() {
        let database = Database::open_in_memory_before_migration(71).expect("database");
        let (character, pool) = companion(&database);
        let sound = chat(&database, character, pool, 4);
        let broken = chat(&database, character, pool, 4);
        let moved = cycle(&database, &sound, pool, 0..2, "Sound", "Sound fact", 100);
        let first = cycle(
            &database,
            &broken,
            pool,
            0..2,
            "Broken first",
            "Broken fact",
            200,
        );
        let stuck = cycle(
            &database,
            &broken,
            pool,
            2..4,
            "Broken second",
            "Broken later fact",
            300,
        );
        for chat in [&sound, &broken] {
            adopt(&database, chat);
        }
        execute(
            &database,
            "INSERT INTO dynamic_memory_duplicate_consolidations (run_id, phase_json) VALUES (?1, 'not json')",
            [stuck.run.to_string()],
        );
        let state = |chat: &Chat| (texts(&database, chat.own), summary(&database, chat.own));
        let kept = [&sound, &broken].map(state);
        assert!(kept[1].0.contains(&"Broken later fact".to_owned()));

        let logged = upgrade_logged(&database);

        assert_eq!(logged.len(), 1, "{logged:?}");
        for part in [
            format!("conversation={}", broken.conversation),
            "reason=NotMoved".to_owned(),
            "count=2".to_owned(),
            first.run.to_string(),
            stuck.run.to_string(),
        ] {
            assert!(logged[0].contains(&part), "{part} in {logged:?}");
        }
        assert!(!logged[0].contains("Broken fact"), "only ids are logged");
        assert_eq!(
            [first.run, stuck.run].map(|run| run_count(&database, run)),
            [0, 0]
        );
        assert_eq!(run_space(&database, moved.run), sound.own);
        assert_eq!(history(&database, &sound), vec![moved.run]);
        // The moved run brings its summary along; the chat whose runs stayed behind keeps exactly what it had.
        assert_eq!(state(&sound), (kept[0].0.clone(), Some("Sound".to_owned())));
        assert_eq!(state(&broken), kept[1]);
        crate::backup::restore_writer::tests::assert_nothing_shared(&database);
        let schema = crate::backup::restore_writer::tests::schema(&database);
        assert!(upgrade_logged(&database).is_empty());
        assert_eq!(
            crate::backup::restore_writer::tests::schema(&database),
            schema
        );
    }

    /// Migration 0073 on a chat whose companion had stopped sharing: what it has itself stays, its old runs in the pool go and are logged.
    #[test]
    fn a_chat_whose_companion_stopped_sharing_loses_only_its_pool_runs() {
        let database = Database::open_in_memory_before_migration(67).expect("database");
        let (character, pool) = stored_companion(&database);
        shared_relationship(&database, character);
        let chat = chat(&database, character, pool, 6);
        let shared_time = cycle(
            &database,
            &chat,
            pool,
            0..4,
            "Pool summary",
            "Pool fact",
            100,
        );
        stop_sharing(&database, character);
        let own_time = cycle(
            &database,
            &chat,
            chat.own,
            0..2,
            "Own summary",
            "Own fact",
            200,
        );

        let logged = upgrade_logged(&database);

        assert_eq!(logged.len(), 1, "{logged:?}");
        assert!(
            logged[0].contains("reason=NotShared")
                && logged[0].contains(&shared_time.run.to_string()),
            "{logged:?}"
        );
        assert_eq!(run_count(&database, shared_time.run), 0);
        assert_eq!(history(&database, &chat), vec![own_time.run]);
        assert_eq!(texts(&database, chat.own), vec!["Own fact"]);
        assert_eq!(summary(&database, chat.own).as_deref(), Some("Own summary"));
        assert_eq!(cursor(&database, &chat), 2);
        crate::backup::restore_writer::tests::assert_nothing_shared(&database);
    }

    /// What a chat still had only through the pool: a summary the user wrote there and the memories its Soul facts name.
    #[test]
    fn a_user_summary_and_the_sources_of_a_soul_fact_move_along_before_the_pool_goes() {
        let database = Database::open_in_memory_before_migration(71).expect("database");
        let (character, pool) = companion(&database);
        let chat = chat(&database, character, pool, 4);
        let learned = cycle(
            &database,
            &chat,
            pool,
            0..2,
            "First summary",
            "First fact",
            100,
        );
        adopt(&database, &chat);
        assert_eq!(
            summary(&database, chat.own).as_deref(),
            Some("First summary")
        );
        execute(
            &database,
            "DELETE FROM memory_summary_source_messages WHERE space_id = ?1",
            [pool.to_string()],
        );
        execute(
            &database,
            "UPDATE memory_summaries SET origin = 'user', text = 'Written by the user', window_start = 0, window_end = 0, updated_at = 9000000
              WHERE space_id = ?1",
            [pool.to_string()],
        );
        let scope = chat.conversation.to_string();
        execute(
            &database,
            "INSERT OR IGNORE INTO companion_soul_states (character_id, scope, revision, created_at, updated_at) VALUES (?1, ?2, 1, 1, 1)",
            params![character.to_string(), scope],
        );
        execute(
            &database,
            "INSERT INTO companion_soul_facts (character_id, scope, id, ordinal, category, value, kind, policy, slot, confidence, evidence_count, weight, valid_from, locked, created_at)
             VALUES (?1, ?2, 'grown', 99, 'traits', 'Learned to juggle', 'add', 'current', 'juggling', 0.5, 1, 0.5, 1, 0, 1)",
            params![character.to_string(), scope],
        );
        execute(
            &database,
            "INSERT INTO companion_soul_fact_sources (character_id, scope, fact_id, ordinal, memory_id) VALUES (?1, ?2, 'grown', 0, ?3)",
            params![character.to_string(), scope, learned.item.to_string()],
        );

        database.apply_remaining_migrations().expect("upgrade");

        assert_eq!(
            summary(&database, chat.own).as_deref(),
            Some("Written by the user")
        );
        assert_eq!(
            cursor(&database, &chat),
            2,
            "the user's text covers no messages, the progress stays"
        );
        assert_eq!(
            text(
                &database,
                "SELECT memory_id FROM companion_soul_fact_sources WHERE scope = ?1 AND fact_id = 'grown'",
                [scope]
            ),
            copied(&chat, learned.item).to_string()
        );
        crate::backup::restore_writer::tests::assert_nothing_shared(&database);
    }

    /// The triggers that used to ask the pool table work without it, and no binding can be pooled any more.
    #[test]
    fn the_database_refuses_a_pooled_binding_and_still_tracks_deleted_memories() {
        let database = Database::open_in_memory_before_migration(67).expect("database");
        let (character, pool) = companion(&database);
        let first = chat(&database, character, pool, 4);
        let other = chat(&database, character, pool, 4);
        let learned = cycle(
            &database,
            &first,
            pool,
            0..2,
            "First summary",
            "First fact",
            100,
        );
        database.apply_remaining_migrations().expect("upgrade");

        let refused = |sql: &str, parameters: &[&dyn rusqlite::ToSql]| {
            database
                .connection()
                .expect("connection")
                .execute(sql, parameters)
                .expect_err(sql)
                .to_string()
        };
        let space = MemorySpaceId::new().to_string();
        execute(
            &database,
            "INSERT INTO memory_spaces (id, revision) VALUES (?1, 1)",
            [&space],
        );
        let (conversation, branch) = (first.conversation.to_string(), first.branch.to_string());
        let error = refused(
            "INSERT INTO conversation_memory_spaces (conversation_id, branch_id, space_id, pooled) VALUES (?1, ?2, ?3, 1)",
            &[&conversation, &branch, &space],
        );
        assert!(
            error.contains("never shared across conversations"),
            "{error}"
        );
        let error = refused(
            "UPDATE conversation_memory_spaces SET pooled = 1 WHERE conversation_id = ?1",
            &[&conversation],
        );
        assert!(
            error.contains("never shared across conversations"),
            "{error}"
        );

        // A run belongs to the space of its own branch.
        execute(
            &database,
            "CREATE TEMP TABLE foreign_run AS SELECT * FROM dynamic_memory_runs WHERE id = ?1",
            [learned.run.to_string()],
        );
        execute(
            &database,
            "UPDATE foreign_run SET id = ?1, space_id = ?2",
            params![DynamicMemoryRunId::new().to_string(), other.own.to_string()],
        );
        let error = refused(
            "INSERT INTO dynamic_memory_runs SELECT * FROM foreign_run",
            &[],
        );
        assert!(error.contains("memory-space ownership mismatch"), "{error}");

        // Undoing the cycle removes the memory, and sync learns which one is gone.
        revert(&database, &first, learned.run, 500).expect("revert");
        assert_eq!(
            count(
                &database,
                "SELECT count(*) FROM sync_deleted_entities WHERE entity_kind = 'memory_item' AND entity_id = ?1",
                [format!(
                    "conversation:{conversation}:branch:{branch}/{}",
                    copied(&first, learned.item)
                )],
            ),
            1
        );
        assert_eq!(texts(&database, other.own), vec!["First fact"]);
    }

    /// A pool and a character's shared Soul from an older backup of a 1:1 chat end in the chat, and the schema is the one it was before; a restore that fails leaves it untouched as well.
    #[test]
    fn restoring_an_older_direct_backup_hands_out_the_pool_and_the_soul_and_keeps_the_schema() {
        use crate::backup::restore_writer::tests::{
            assert_nothing_shared, backed_up_character_soul, carry_pools, restore_adjusted, schema,
            try_restore_adjusted,
        };

        let database =
            std::rc::Rc::new(Database::open_in_memory_before_migration(71).expect("database"));
        let (character, pool) = stored_companion(&database);
        let chat = launched_chat(&database, character, pool, true);
        let learned = cycle(
            &database,
            &chat,
            pool,
            0..2,
            "First summary",
            "First fact",
            1000,
        );
        store_fixture_model_snapshots(&database);
        let older = |graph: &mut lettuce_transfer::ProviderBackupGraph| {
            carry_pools(&database, graph);
            graph.companion_state.version = 3;
            graph
                .companion_state
                .souls
                .retain(|soul| soul.conversation_id.is_some());
            graph
                .companion_state
                .souls
                .push(backed_up_character_soul(character));
        };
        let untouched = schema(&Database::open_in_memory().expect("database"));

        let (_, restored) = restore_adjusted(&database, older);
        assert_nothing_shared(&restored);
        assert_eq!(schema(&restored), untouched);
        assert_eq!(texts(&restored, chat.own), vec!["First fact"]);
        assert_eq!(run_space(&restored, learned.run), chat.own);
        assert_eq!(
            summary(&restored, chat.own).as_deref(),
            Some("First summary")
        );
        assert_eq!(
            count(
                &restored,
                "SELECT count(*) FROM companion_soul_facts WHERE character_id = ?1 AND scope = ?2 AND id = 'grown'",
                params![character.to_string(), chat.conversation.to_string()],
            ),
            1
        );

        // The write fails after the pools were staged.
        let target = Database::open_in_memory().expect("restore target");
        execute(
            &target,
            "CREATE TRIGGER fail_restore BEFORE INSERT ON dynamic_memory_runs BEGIN SELECT RAISE(ABORT, 'simulated failure'); END",
            [],
        );
        let before = schema(&target);
        assert!(try_restore_adjusted(&database, &target, older).1.is_err());
        assert_eq!(schema(&target), before);
        assert_eq!(count(&target, "SELECT count(*) FROM conversations", []), 0);
        assert_nothing_shared(&target);
    }

    /// Stored JSON no step can rewrite, so the runs of this chat cannot be moved.
    fn break_run(database: &Database, run: DynamicMemoryRunId) {
        execute(
            database,
            "INSERT INTO dynamic_memory_duplicate_consolidations (run_id, phase_json) VALUES (?1, 'not json')",
            [run.to_string()],
        );
    }

    fn forget_session(database: &Database, chat: &Chat) {
        execute(
            database,
            "DELETE FROM companion_session_states WHERE conversation_id = ?1",
            [chat.conversation.to_string()],
        );
    }

    fn authorizations(database: &Database) -> i64 {
        count(database, "SELECT count(*) FROM purge_authorizations", [])
    }

    /// The spaces and memories a chat gets only in this step stand although its runs cannot be moved.
    #[test]
    fn a_chat_whose_runs_cannot_be_moved_still_gets_its_spaces_and_memories() {
        let database = Database::open_in_memory_before_migration(71).expect("database");
        let (character, pool) = companion(&database);
        let sessionless = chat(&database, character, pool, 4);
        let branched = chat(&database, character, pool, 4);
        forget_session(&database, &sessionless);
        let first = cycle(
            &database,
            &sessionless,
            pool,
            0..2,
            "First",
            "First fact",
            100,
        );
        let second = cycle(
            &database,
            &branched,
            pool,
            0..2,
            "Second",
            "Second fact",
            200,
        );
        adopt(&database, &branched);
        let side = sibling(&database, &branched, false);
        break_run(&database, first.run);
        break_run(&database, second.run);

        let logged = upgrade_logged(&database);

        assert_eq!(logged.len(), 2, "{logged:?}");
        assert!(
            logged.iter().all(|entry| entry.contains("reason=NotMoved")),
            "{logged:?}"
        );
        assert_eq!(
            [first.run, second.run].map(|run| run_count(&database, run)),
            [0, 0]
        );
        let memories = vec!["First fact", "Second fact"];
        assert_eq!(texts(&database, sessionless.own), memories);
        assert_eq!(texts(&database, branched.own), memories);
        assert_eq!(texts(&database, own_space(&database, &side)), memories);
        crate::backup::restore_writer::tests::assert_nothing_shared(&database);
    }

    /// When the move of all runs is taken back as a whole, the spaces and memories stand as well.
    #[test]
    fn undoing_the_whole_move_keeps_the_spaces_and_memories() {
        let database = Database::open_in_memory_before_migration(71).expect("database");
        let (character, pool) = companion(&database);
        let sessionless = chat(&database, character, pool, 4);
        forget_session(&database, &sessionless);
        let learned = cycle(
            &database,
            &sessionless,
            pool,
            0..2,
            "First",
            "First fact",
            100,
        );
        let side = sibling(&database, &sessionless, false);
        // Every moved run leaves a binding to a branch that does not exist, which only the final check sees.
        let (spare, missing) = (MemorySpaceId::new(), ConversationBranchId::new());
        execute(
            &database,
            &format!(
                "CREATE TRIGGER leave_a_violation AFTER UPDATE OF space_id ON dynamic_memory_runs BEGIN
                   INSERT INTO memory_spaces (id, revision) VALUES ('{spare}', 1);
                   INSERT INTO conversation_memory_spaces (conversation_id, branch_id, space_id, pooled)
                   VALUES (NEW.conversation_id, '{missing}', '{spare}', 0);
                 END"
            ),
            [],
        );

        database.apply_migrations_before(73).expect("upgrade");
        assert_eq!(
            run_space(&database, learned.run),
            pool,
            "the move was taken back"
        );
        assert_eq!(texts(&database, sessionless.own), vec!["First fact"]);

        let logged = upgrade_logged(&database);

        assert_eq!(logged.len(), 1, "{logged:?}");
        assert_eq!(run_count(&database, learned.run), 0);
        assert_eq!(texts(&database, sessionless.own), vec!["First fact"]);
        assert_eq!(
            texts(&database, own_space(&database, &side)),
            vec!["First fact"]
        );
        crate::backup::restore_writer::tests::assert_nothing_shared(&database);
    }

    /// A chat that cannot take the memories along goes on with an empty space; the pool is kept, logged and read by nothing, and goes with the chat.
    #[test]
    fn the_pool_of_a_chat_that_cannot_take_its_memories_along_is_kept_unread() {
        let database =
            std::rc::Rc::new(Database::open_in_memory_before_migration(71).expect("database"));
        let (character, pool) = stored_companion(&database);
        let (other_character, other_pool) = stored_companion(&database);
        let stuck = launched_chat(&database, character, pool, false);
        let sound = launched_chat(&database, other_character, other_pool, true);
        forget_session(&database, &stuck);
        let side = sibling(&database, &stuck, false);
        let unread = cycle(&database, &stuck, pool, 0..2, "Stuck", "Stuck fact", 1000);
        cycle(
            &database,
            &sound,
            other_pool,
            0..2,
            "Sound",
            "Sound fact",
            2000,
        );
        adopt(&database, &sound);
        store_fixture_model_snapshots(&database);
        execute(
            &database,
            "CREATE TRIGGER fail_copy BEFORE INSERT ON memory_items WHEN NEW.text = 'Stuck fact' BEGIN SELECT RAISE(ABORT, 'simulated failure'); END",
            [],
        );

        let logged = upgrade_logged(&database);
        execute(&database, "DROP TRIGGER fail_copy", []);

        assert_eq!(logged.len(), 1, "{logged:?}");
        assert!(
            logged[0].contains(&pool.to_string()) && !logged[0].contains("Stuck fact"),
            "{logged:?}"
        );
        assert!(texts(&database, stuck.own).is_empty());
        assert!(texts(&database, own_space(&database, &side)).is_empty());
        assert_eq!(texts(&database, sound.own), vec!["Sound fact"]);
        let kept = |space: MemorySpaceId| {
            count(
                &database,
                "SELECT count(*) FROM memory_items WHERE space_id = ?1",
                [space.to_string()],
            )
        };
        assert_eq!((kept(pool), kept(other_pool)), (1, 0));
        assert_eq!(run_count(&database, unread.run), 1);
        assert!(history(&database, &stuck).is_empty());
        assert_eq!(authorizations(&database), 0);
        assert_foreign_keys_hold(&database);
        let schema = crate::backup::restore_writer::tests::schema(&database);
        assert_eq!(
            schema,
            crate::backup::restore_writer::tests::schema(
                &Database::open_in_memory().expect("database")
            )
        );

        let graph =
            lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(database.as_ref())
                .expect("export");
        assert!(
            graph
                .dynamic_memory
                .runs
                .iter()
                .all(|entry| entry.run.id != unread.run)
        );
        assert!(
            graph
                .memory
                .spaces
                .iter()
                .all(|space| space.snapshot.id != pool)
        );
        assert!(
            graph
                .memory_projections
                .projections
                .iter()
                .all(|projection| projection.space_id != pool)
        );

        database
            .purge_conversation(stuck.conversation, TimestampMillis::new(5000))
            .expect("the kept pool does not hold up deleting the chat");
        assert_eq!(kept(pool), 0);
        assert_eq!(run_count(&database, unread.run), 0);
        assert_foreign_keys_hold(&database);
    }

    /// A memory that names something other than a memory as replaced comes along without that reference.
    #[test]
    fn a_damaged_reference_of_a_memory_is_dropped_and_the_memory_stays() {
        let database = Database::open_in_memory_before_migration(67).expect("database");
        let (character, pool) = companion(&database);
        let chat = chat(&database, character, pool, 4);
        cycle(&database, &chat, pool, 0..2, "First", "First fact", 100);
        execute(
            &database,
            "UPDATE memory_items SET supersedes_json = '[1, null, \"no-memory\"]' WHERE space_id = ?1",
            [pool.to_string()],
        );

        database
            .apply_remaining_migrations()
            .expect("the start is never blocked");

        assert_eq!(texts(&database, chat.own), vec!["First fact"]);
        assert_eq!(
            text(
                &database,
                "SELECT supersedes_json FROM memory_items WHERE space_id = ?1",
                [chat.own.to_string()]
            ),
            "[]"
        );
        crate::backup::restore_writer::tests::assert_nothing_shared(&database);
        assert_foreign_keys_hold(&database);
    }

    /// Whatever fails for one chat in the first step costs only that chat its share: the start goes on and its pool is kept.
    #[test]
    fn a_chat_that_fails_the_first_step_does_not_stop_the_start() {
        let database = Database::open_in_memory_before_migration(67).expect("database");
        let (character, pool) = companion(&database);
        let (other_character, other_pool) = companion(&database);
        let stuck = chat(&database, character, pool, 4);
        let sound = chat(&database, other_character, other_pool, 4);
        cycle(&database, &stuck, pool, 0..2, "Stuck", "Stuck fact", 100);
        cycle(
            &database,
            &sound,
            other_pool,
            0..2,
            "Sound",
            "Sound fact",
            200,
        );
        execute(
            &database,
            "CREATE TRIGGER fail_copy BEFORE INSERT ON memory_synced_cursors WHEN NEW.conversation_id = (SELECT conversation_id FROM dynamic_memory_runs ORDER BY created_at, id LIMIT 1)
             BEGIN SELECT RAISE(ABORT, 'simulated failure'); END",
            [],
        );

        database
            .apply_remaining_migrations()
            .expect("the start is never blocked");

        assert!(texts(&database, stuck.own).is_empty());
        assert_eq!(texts(&database, sound.own), vec!["Sound fact"]);
        let kept = |space: MemorySpaceId| {
            count(
                &database,
                "SELECT count(*) FROM memory_items WHERE space_id = ?1",
                [space.to_string()],
            )
        };
        assert_eq!((kept(pool), kept(other_pool)), (1, 0));
        assert_foreign_keys_hold(&database);
    }

    /// A stored id no step can read costs only that one hand-over; the start goes on and the pool still goes.
    #[test]
    fn an_unreadable_id_stops_neither_the_start_nor_the_retirement() {
        let database = Database::open_in_memory_before_migration(73).expect("database");
        let (character, pool) = {
            let character = CharacterId::new();
            let pool = MemorySpaceId::new();
            execute(
                &database,
                "INSERT INTO characters (id,status,name,normalized_name,profile_json,provenance_json,defaults_json,interaction_mode,memory_policy,voice_autoplay,presentation_json,revision,created_at,updated_at)
                 VALUES (?1,'active','Pool',?1,'{}','{}','{}','companion','dynamic',0,'{}',1,1,1)",
                [character.to_string()],
            );
            execute(
                &database,
                "INSERT INTO memory_spaces (id,revision) VALUES (?1,1)",
                [pool.to_string()],
            );
            execute(
                &database,
                "INSERT INTO companion_memory_pools (character_id,space_id) VALUES (?1,?2)",
                params![character.to_string(), pool.to_string()],
            );
            (character, pool)
        };
        let chat = chat(&database, character, pool, 4);
        execute(
            &database,
            "DELETE FROM conversation_memory_spaces WHERE space_id = ?1",
            [chat.own.to_string()],
        );
        execute(
            &database,
            "DELETE FROM memory_spaces WHERE id = ?1",
            [chat.own.to_string()],
        );
        execute(
            &database,
            "INSERT INTO memory_spaces (id,revision) VALUES ('not-an-id',1)",
            [],
        );
        execute(
            &database,
            "INSERT INTO conversation_memory_spaces (conversation_id,branch_id,space_id) VALUES (?1,?2,'not-an-id')",
            params![chat.conversation.to_string(), chat.branch.to_string()],
        );
        for (space, origin, end, at) in [
            ("not-an-id".to_owned(), "model", 2, 10),
            (pool.to_string(), "user", 0, 20),
        ] {
            execute(
                &database,
                "INSERT INTO memory_summaries (space_id, conversation_id, branch_id, origin, text, window_start, window_end, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?4, 0, ?5, ?6)",
                params![space, chat.conversation.to_string(), chat.branch.to_string(), origin, end, at],
            );
        }

        let logged = upgrade_logged(&database);

        assert_eq!(logged.len(), 1, "{logged:?}");
        assert!(
            logged[0].contains(&chat.conversation.to_string()),
            "{logged:?}"
        );
        assert_eq!(
            text(&database, "SELECT text FROM memory_summaries", []),
            "model"
        );
        assert_eq!(authorizations(&database), 0);
        crate::backup::restore_writer::tests::assert_nothing_shared(&database);
    }

    /// Rows that cannot be deleted stay where they are, but the start goes on with the new schema.
    #[test]
    fn a_pool_that_cannot_be_deleted_does_not_stop_the_start() {
        let database = Database::open_in_memory_before_migration(67).expect("database");
        let (character, pool) = companion(&database);
        let chat = chat(&database, character, pool, 4);
        let moved = cycle(&database, &chat, pool, 0..2, "First", "First fact", 100);
        execute(
            &database,
            "CREATE TRIGGER fail_deletion BEFORE DELETE ON memory_items BEGIN SELECT RAISE(ABORT, 'simulated failure'); END",
            [],
        );

        let logged = upgrade_logged(&database);

        assert_eq!(logged.len(), 1, "{logged:?}");
        assert!(logged[0].contains(&pool.to_string()), "{logged:?}");
        assert_eq!(authorizations(&database), 0);
        assert_eq!(
            count(
                &database,
                "SELECT count(*) FROM conversation_memory_spaces WHERE pooled = 1",
                []
            ),
            1
        );
        assert_eq!(
            count(
                &database,
                "SELECT count(*) FROM memory_items WHERE space_id = ?1",
                [pool.to_string()]
            ),
            1
        );
        assert_eq!(
            count(
                &database,
                "SELECT count(*) FROM companion_soul_states WHERE scope = ''",
                []
            ),
            0
        );
        assert_eq!(texts(&database, chat.own), vec!["First fact"]);
        assert_eq!(history(&database, &chat), vec![moved.run]);
        assert_foreign_keys_hold(&database);
        execute(&database, "DROP TRIGGER fail_deletion", []);
        let schema = crate::backup::restore_writer::tests::schema;
        assert_eq!(
            schema(&database),
            schema(&Database::open_in_memory().expect("database"))
        );
        assert!(upgrade_logged(&database).is_empty());

        database
            .purge_conversation(chat.conversation, TimestampMillis::new(5000))
            .expect("the rows left behind do not hold up deleting the chat");
        assert_eq!(
            count(&database, "SELECT count(*) FROM memory_spaces", []),
            0
        );
        assert_foreign_keys_hold(&database);
    }

    /// The same failure in a restore is an error that takes everything back.
    #[test]
    fn a_pool_that_cannot_be_deleted_fails_the_restore() {
        use crate::backup::restore_writer::tests::{carry_pools, schema, try_restore_adjusted};

        let database =
            std::rc::Rc::new(Database::open_in_memory_before_migration(71).expect("database"));
        let (character, pool) = stored_companion(&database);
        let chat = launched_chat(&database, character, pool, true);
        cycle(&database, &chat, pool, 0..2, "First", "First fact", 1000);
        store_fixture_model_snapshots(&database);
        let target = Database::open_in_memory().expect("restore target");
        execute(
            &target,
            "CREATE TRIGGER fail_deletion BEFORE DELETE ON memory_items BEGIN SELECT RAISE(ABORT, 'simulated failure'); END",
            [],
        );
        let before = schema(&target);

        let (_, outcome) = try_restore_adjusted(&database, &target, |graph| {
            carry_pools(&database, graph);
            graph.companion_state.version = 3;
        });

        assert!(outcome.is_err());
        assert_eq!(schema(&target), before);
        assert_eq!(authorizations(&target), 0);
        for table in [
            "conversations",
            "memory_spaces",
            "conversation_memory_spaces",
        ] {
            assert_eq!(
                count(&target, &format!("SELECT count(*) FROM {table}"), []),
                0,
                "{table}"
            );
        }
    }
}
