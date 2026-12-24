//! Hard deletion of conversations and characters with every row that only
//! they own. Append-only history is removed through `purge_authorizations`;
//! the assets the deleted rows mentioned are queued for media collection.

mod media_gc;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};

use lettuce_types::{CharacterId, ConversationId, GroupId, PersonaId, Revision, TimestampMillis};
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior, params, types::Value,
};

use crate::Database;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PurgeError {
    #[error("the conversation or character to delete was not found")]
    NotFound,
    #[error("a generation or memory run is still active")]
    Busy,
    #[error("the deletion would leave a dangling reference")]
    Integrity,
    #[error("the deletion request conflicts with current state")]
    Conflict,
    #[error("purge storage failed: {reason}")]
    Storage { reason: &'static str },
}

#[derive(Debug)]
pub struct CharacterDeleteWork {
    pub direct_conversations: Vec<ConversationId>,
    pub group_conversations: Vec<ConversationId>,
}

/// What one purge deleted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PurgeReceipt {
    pub conversations: Vec<ConversationId>,
    pub characters: Vec<CharacterId>,
    /// Assets the deleted rows referenced, now awaiting media collection.
    pub media_candidates: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PurgeKind {
    Conversation,
    Character,
    Group,
    Persona,
}

impl PurgeKind {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Conversation => "conversation",
            Self::Character => "character",
            Self::Group => "group",
            Self::Persona => "persona",
        }
    }

    pub(crate) fn from_sync_kind(kind: &str) -> Option<Self> {
        match kind {
            lettuce_sync::CONVERSATION_SYNC_KIND => Some(Self::Conversation),
            lettuce_sync::CHARACTER_SYNC_KIND => Some(Self::Character),
            lettuce_sync::GROUP_SYNC_KIND => Some(Self::Group),
            "persona" => Some(Self::Persona),
            _ => None,
        }
    }
}

fn storage(error: impl std::fmt::Debug) -> PurgeError {
    tracing::warn!(?error, "purge storage step failed");
    PurgeError::Storage {
        reason: "a purge storage step failed",
    }
}

const TERMINAL_TURN: &str = "('succeeded', 'failed', 'cancelled', 'interrupted')";
const RUNS: &str = "SELECT id FROM dynamic_memory_runs WHERE conversation_id = ?1 OR space_id IN (SELECT value FROM json_each(?2))";

/// Rows deleted by one purge transaction and what they mentioned.
struct Purge<'c, 'conn> {
    connection: &'c Transaction<'conn>,
    tables: BTreeSet<String>,
    uuids: BTreeSet<String>,
    snapshot_artifacts: BTreeSet<String>,
    replay_artifacts: BTreeSet<String>,
    receipt: PurgeReceipt,
    now: TimestampMillis,
}

impl<'c, 'conn> Purge<'c, 'conn> {
    fn new(connection: &'c Transaction<'conn>, now: TimestampMillis) -> Self {
        Self {
            connection,
            tables: BTreeSet::new(),
            uuids: BTreeSet::new(),
            snapshot_artifacts: BTreeSet::new(),
            replay_artifacts: BTreeSet::new(),
            receipt: PurgeReceipt::default(),
            now,
        }
    }

    fn authorize(&self, owner: &str) -> Result<(), PurgeError> {
        self.connection
            .execute(
                "INSERT OR IGNORE INTO purge_authorizations (owner_id) VALUES (?1)",
                [owner],
            )
            .map(|_| ())
            .map_err(storage)
    }

    fn strings(&self, sql: &str, values: &[Value]) -> Result<Vec<String>, PurgeError> {
        self.connection
            .prepare(sql)
            .and_then(|mut statement| {
                statement
                    .query_map(rusqlite::params_from_iter(values), |row| row.get(0))?
                    .collect()
            })
            .map_err(storage)
    }

    fn exists(&self, sql: &str, values: &[Value]) -> Result<bool, PurgeError> {
        self.connection
            .query_row(sql, rusqlite::params_from_iter(values), |row| row.get(0))
            .map_err(storage)
    }

    /// Deletes the rows of `table` that `filter` selects, first recording the
    /// UUIDs their text mentions (asset candidates) and the artifacts their
    /// foreign keys name.
    fn delete(&mut self, table: &str, filter: &str, values: &[Value]) -> Result<usize, PurgeError> {
        self.scan(table, filter, values)?;
        let deleted = self
            .connection
            .execute(
                &format!("DELETE FROM \"{table}\" WHERE {filter}"),
                rusqlite::params_from_iter(values),
            )
            .map_err(storage)?;
        if deleted > 0 {
            self.tables.insert(table.to_owned());
        }
        Ok(deleted)
    }

    /// Like [`Self::delete`], but a no-op for a table that migration 0061 has dropped.
    fn delete_if_exists(
        &mut self,
        table: &str,
        filter: &str,
        values: &[Value],
    ) -> Result<usize, PurgeError> {
        let exists: bool = self
            .connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [table],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if !exists {
            return Ok(0);
        }
        self.delete(table, filter, values)
    }

    fn scan(&mut self, table: &str, filter: &str, values: &[Value]) -> Result<(), PurgeError> {
        let columns = text_columns(self.connection, table)?;
        let artifact_columns: Vec<(String, String)> = self
            .connection
            .prepare(
                "SELECT f.\"from\", f.\"table\" FROM pragma_foreign_key_list(?1) AS f
                 WHERE f.\"table\" IN ('conversation_snapshot_artifacts', 'conversation_replay_artifacts')
                   AND f.\"to\" = 'artifact_id'",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([table], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect()
            })
            .map_err(storage)?;
        if columns.is_empty() {
            return Ok(());
        }
        let skip_bytes = table == "conversation_replay_artifacts";
        let list = columns
            .iter()
            .map(|column| format!("\"{column}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let mut statement = self
            .connection
            .prepare(&format!("SELECT {list} FROM \"{table}\" WHERE {filter}"))
            .map_err(storage)?;
        let mut rows = statement
            .query(rusqlite::params_from_iter(values))
            .map_err(storage)?;
        while let Some(row) = rows.next().map_err(storage)? {
            for (index, column) in columns.iter().enumerate() {
                let value = row.get_ref(index).map_err(storage)?;
                let bytes = match value {
                    rusqlite::types::ValueRef::Text(bytes) => bytes,
                    rusqlite::types::ValueRef::Blob(bytes) if !skip_bytes => bytes,
                    _ => continue,
                };
                if let Some((_, parent)) = artifact_columns.iter().find(|(name, _)| name == column)
                {
                    let id = String::from_utf8_lossy(bytes).into_owned();
                    if parent == "conversation_snapshot_artifacts" {
                        self.snapshot_artifacts.insert(id);
                    } else {
                        self.replay_artifacts.insert(id);
                    }
                }
                collect_uuids(bytes, &mut self.uuids);
            }
        }
        Ok(())
    }

    fn conversation_busy(&self, id: &str) -> Result<bool, PurgeError> {
        self.exists(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM conversation_turns WHERE conversation_id = ?1 AND status NOT IN {TERMINAL_TURN})
                 OR EXISTS(SELECT 1 FROM dynamic_memory_run_attempts attempt
                           JOIN dynamic_memory_runs run ON run.id = attempt.run_id
                           WHERE run.conversation_id = ?1 AND attempt.status IN ('created', 'processing'))
                 OR EXISTS(SELECT 1 FROM jobs job JOIN job_details detail ON detail.job_id = job.id WHERE job.kind = 'creation_run' AND job.subject_kind = 'conversation' AND job.subject_id = ?1 AND job.state NOT IN ('succeeded', 'failed', 'cancelled', 'interrupted'))
                 OR EXISTS(SELECT 1 FROM image_generations generation JOIN jobs job ON job.id = generation.job_id WHERE json_extract(generation.request_json, '$.value.attribution.conversation_id') = ?1 AND job.state NOT IN ('succeeded', 'failed', 'cancelled', 'interrupted'))"
            ),
            &[Value::Text(id.to_owned())],
        )
    }

    fn conversation_entry(&mut self, id: &str) -> Result<(), PurgeError> {
        let text = Value::Text(id.to_owned());
        if !self.exists(
            "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?1)",
            std::slice::from_ref(&text),
        )? {
            return Err(PurgeError::NotFound);
        }
        if self.conversation_busy(id)? {
            return Err(PurgeError::Busy);
        }
        self.conversation(id)
    }

    /// Deletes one conversation (direct or group), its own memory space and
    /// everything recorded for it.
    fn conversation(&mut self, id: &str) -> Result<(), PurgeError> {
        let text = Value::Text(id.to_owned());
        let mut own_spaces = self.strings(
            "SELECT link.space_id FROM conversation_memory_spaces link
             WHERE link.conversation_id = ?1
               AND NOT EXISTS (SELECT 1 FROM conversation_memory_spaces other
                               WHERE other.space_id = link.space_id AND other.conversation_id <> ?1)",
            std::slice::from_ref(&text),
        )?;
        own_spaces.extend(self.strings(
            "SELECT space_id FROM group_companion_memory_spaces WHERE conversation_id = ?1",
            std::slice::from_ref(&text),
        )?);
        self.authorize(id)?;
        for space in &own_spaces {
            self.authorize(space)?;
        }
        let one = std::slice::from_ref(&text);
        self.delete("companion_message_effects", "conversation_id = ?1", one)?;
        // The pre-consolidation effect tables are retired after the startup
        // backfill; clear them only while a deferred drop still leaves them.
        let effects =
            "effect_id IN (SELECT id FROM companion_turn_effects WHERE conversation_id = ?1)";
        self.delete_if_exists("companion_turn_effect_memory_changes", effects, one)?;
        self.delete_if_exists("companion_turn_effect_source_messages", effects, one)?;
        for table in [
            "companion_turn_effect_invalidations",
            "companion_turn_effects",
            "companion_turn_effect_emotion_deltas",
            "companion_turn_effect_signal_changes",
            "companion_turn_effect_drafts",
            "companion_emotion_vectors",
            "companion_state_signals",
        ] {
            self.delete_if_exists(table, "conversation_id = ?1", one)?;
        }
        self.delete("companion_session_states", "conversation_id = ?1", one)?;
        self.connection
            .execute(
                "UPDATE companion_continuity_episodes
                 SET previous_conversation_id = (
                     SELECT previous_conversation_id FROM companion_continuity_episodes
                     WHERE conversation_id = ?1)
                 WHERE previous_conversation_id = ?1",
                [id],
            )
            .map_err(storage)?;
        self.delete("companion_continuity_episodes", "conversation_id = ?1", one)?;
        // A chat's own Soul goes with the chat; its receipts are released through their character.
        for owner in self.strings(
            "SELECT character_id FROM companion_soul_states WHERE scope = ?1",
            one,
        )? {
            self.authorize(&owner)?;
        }
        for table in [
            "companion_soul_apply_receipts",
            "companion_soul_fact_supersedes",
            "companion_soul_fact_sources",
            "companion_soul_facts",
            "companion_soul_states",
        ] {
            self.delete(table, "scope = ?1", one)?;
        }
        let feature_jobs = "job_id IN (SELECT id FROM jobs WHERE kind = 'creation_run' AND subject_kind = 'conversation' AND subject_id = ?1) OR job_id IN (SELECT job_id FROM image_generations WHERE source = 'scene' AND json_extract(request_json, '$.value.attribution.conversation_id') = ?1)";
        self.delete("job_operations", feature_jobs, one)?;
        self.delete("job_details", feature_jobs, one)?;
        self.delete("scene_image_follow_ups", "conversation_id = ?1", one)?;
        self.delete(
            "local_model_jobs",
            "job_id IN (SELECT id FROM jobs WHERE kind = 'creation_run' AND subject_kind = 'conversation' AND subject_id = ?1)",
            one,
        )?;
        let scene_generations = "source = 'scene' AND json_extract(request_json, '$.value.attribution.conversation_id') = ?1";
        self.delete(
            "image_generation_outputs",
            &format!("job_id IN (SELECT job_id FROM image_generations WHERE {scene_generations})"),
            one,
        )?;
        self.delete("image_generations", scene_generations, one)?;
        self.delete("companion_consolidation_runs", "conversation_id = ?1", one)?;
        self.delete("creation_lorebook_entry_runs", "conversation_id = ?1", one)?;
        self.memory(Some(id), &own_spaces)?;
        for table in [
            "generation_initial_replay_refs",
            "generation_initial_dispatches",
            "generation_speaker_dispatches",
            "generation_checkpoints",
            "tool_executions",
            "turn_lorebooks",
            "revision_media_refs",
            "candidate_media_refs",
            "conversation_usage_refs",
            "conversation_message_candidates",
            "conversation_message_revisions",
            "conversation_initial_message_origins",
            "conversation_message_scene_sources",
            "conversation_turns",
            "generation_attempts",
            "sync_conversation_forks",
            "conversation_messages",
            "conversation_branches",
            "conversation_snapshot_refs",
            "conversation_outbox",
            "conversation_operations",
            "conversation_settings",
            "conversation_participants",
            "conversation_launch_intents",
            "message_signals",
            "memory_changes",
        ] {
            self.delete(table, "conversation_id = ?1", one)?;
        }
        self.delete("conversations", "id = ?1", one)?;
        self.delete(
            "purge_queue",
            "entity_kind = 'conversation' AND entity_id = ?1",
            one,
        )?;
        self.receipt.conversations.push(id.parse().map_err(|error| {
            tracing::warn!(%error, "conversation failed");
            PurgeError::Storage {
                reason: "conversation: a storage step failed",
            }
        })?);
        Ok(())
    }

    /// Deletes the memory rows a conversation produced (its runs, accesses,
    /// rewinds, summary and links) and every row of `spaces`, which are
    /// deleted outright.
    fn memory(&mut self, conversation: Option<&str>, spaces: &[String]) -> Result<(), PurgeError> {
        let values = [
            conversation.map_or(Value::Null, |id| Value::Text(id.to_owned())),
            Value::Text(serde_json::to_string(spaces).map_err(storage)?),
        ];
        let in_spaces = "space_id IN (SELECT value FROM json_each(?2))";
        let by_owner = format!("(conversation_id = ?1 OR {in_spaces})");
        let by_run = format!("run_id IN ({RUNS})");
        self.delete(
            "companion_growth_runs",
            &format!(
                "(conversation_id = ?1 OR memory_run_id IN ({RUNS})
                  OR memory_attempt_id IN (SELECT id FROM dynamic_memory_run_attempts WHERE run_id IN ({RUNS})))"
            ),
            &values,
        )?;
        self.delete(
            "memory_summary_unit_embeddings",
            &format!(
                "unit_id IN (SELECT id FROM memory_summary_units WHERE {by_owner} OR created_by_run_id IN ({RUNS}))"
            ),
            &values,
        )?;
        self.delete(
            "memory_summary_unit_inputs",
            &format!(
                "(parent_id IN (SELECT id FROM memory_summary_units WHERE {by_owner} OR created_by_run_id IN ({RUNS}))
                  OR child_id IN (SELECT id FROM memory_summary_units WHERE {by_owner} OR created_by_run_id IN ({RUNS})))"
            ),
            &values,
        )?;
        self.delete(
            "memory_summary_units",
            &format!("({by_owner} OR created_by_run_id IN ({RUNS}))"),
            &values,
        )?;
        for table in [
            "dynamic_memory_changed_items",
            "dynamic_memory_duplicate_consolidations",
            "dynamic_memory_background_tool_results",
            "dynamic_memory_background_round_settlements",
            "dynamic_memory_admitted_tool_calls",
            "dynamic_memory_inference_rounds",
            "dynamic_memory_summary_checkpoints",
            "dynamic_memory_run_source_messages",
        ] {
            self.delete(table, &by_run, &values)?;
        }
        loop {
            let deleted = self.delete(
                "dynamic_memory_run_attempts",
                &format!("({by_run}) AND NOT EXISTS (SELECT 1 FROM dynamic_memory_run_attempts AS child WHERE child.retry_parent_id = dynamic_memory_run_attempts.id)"),
                &values,
            )?;
            if deleted == 0 {
                break;
            }
        }
        self.delete_if_exists(
            "companion_turn_effect_invalidations",
            &format!(
                "(conversation_id = ?1 OR operation_id IN (
                    SELECT operation_id FROM dynamic_memory_suffix_rewinds
                    WHERE conversation_id = ?1 OR {in_spaces}))"
            ),
            &values,
        )?;
        self.delete(
            "dynamic_memory_suffix_rewinds",
            &format!(
                "({by_owner} OR invalid_run_id IN ({RUNS}) OR restored_summary_run_id IN ({RUNS}))"
            ),
            &values,
        )?;
        self.delete(
            "dynamic_memory_cycle_reverts",
            &format!("({by_owner} OR run_id IN ({RUNS}) OR restored_summary_run_id IN ({RUNS}))"),
            &values,
        )?;
        self.delete("memory_manual_edits", &by_owner, &values)?;
        self.delete(
            "memory_error_dismissals",
            &format!("({in_spaces})"),
            &values,
        )?;
        // What a deleted run told the members stays in their log; only the run is forgotten.
        self.connection
            .execute(
                &format!(
                    "UPDATE companion_message_effects SET run_id = NULL WHERE run_id IN ({RUNS})"
                ),
                rusqlite::params_from_iter(values.iter()),
            )
            .map_err(storage)?;
        for table in [
            "dynamic_memory_runs",
            "memory_retrieval_accesses",
            "memory_inherited_summary_source_messages",
            "memory_inherited_summaries",
            "memory_summary_source_messages",
            "memory_summaries",
        ] {
            self.delete(table, &by_owner, &values)?;
        }
        for table in ["memory_embedding_projections", "memory_items"] {
            self.delete(table, &format!("({in_spaces})"), &values)?;
        }
        for table in [
            "dynamic_memory_pending_approvals",
            "dynamic_memory_pending_suffix_rewinds",
            "memory_synced_cursors",
        ] {
            self.delete(table, "conversation_id = ?1", &values[..1])?;
        }
        self.delete("conversation_memory_spaces", &by_owner, &values)?;
        self.delete("group_companion_memory_spaces", &by_owner, &values)?;
        self.delete(
            "memory_spaces",
            "id IN (SELECT value FROM json_each(?2))",
            &values,
        )?;
        Ok(())
    }

    /// Deletes a persona with every chat that belongs to it. A chat that moved
    /// on to another persona stays without its relationship to this one.
    fn persona_entry(&mut self, id: &str) -> Result<(), PurgeError> {
        let values = [Value::Text(id.to_owned())];
        if !self.exists("SELECT EXISTS(SELECT 1 FROM personas WHERE id=?1)", &values)? {
            return Err(PurgeError::NotFound);
        }
        let conversations = persona_conversations(self.connection, id).map_err(storage)?;
        for conversation in &conversations {
            if self.conversation_busy(conversation)? {
                return Err(PurgeError::Busy);
            }
        }
        for conversation in conversations {
            self.conversation(&conversation)?;
        }
        self.forget_persona_in_other_chats(id)?;
        self.connection.execute("UPDATE persona_defaults SET default_persona_id=NULL,revision=revision+1 WHERE default_persona_id=?1", [id]).map_err(storage)?;
        self.connection.execute("UPDATE groups SET persona_selection_kind='inherit',persona_id=NULL,revision=revision+1 WHERE persona_id=?1", [id]).map_err(storage)?;
        self.connection
            .execute(
                "UPDATE creation_lorebook_entry_runs SET persona_id=NULL WHERE persona_id=?1",
                [id],
            )
            .map_err(storage)?;
        for table in ["persona_lorebook_bindings", "persona_media"] {
            self.delete(table, "persona_id=?1", &values)?;
        }
        self.delete("personas", "id=?1", &values)?;
        self.delete(
            "purge_queue",
            "entity_kind='persona' AND entity_id=?1",
            &values,
        )?;
        Ok(())
    }

    fn forget_persona_in_other_chats(&mut self, id: &str) -> Result<(), PurgeError> {
        let values = [Value::Text(id.to_owned())];
        self.delete(
            "companion_message_effects",
            "persona_id = ?1 AND conversation_id IN (SELECT id FROM conversations WHERE kind = 'direct')",
            &values,
        )?;
        crate::conversation::group_companion_log::forget_persona_in(
            self.connection,
            id.parse().map_err(storage)?,
        )
        .map_err(storage)?;
        crate::conversation::settings_references::clear_launch_persona_in(
            self.connection,
            id.parse().map_err(storage)?,
        )
        .map_err(storage)?;
        for chat in self.strings(
            "SELECT conversation_id FROM companion_session_states WHERE persona_id = ?1
             UNION SELECT conversation_id FROM companion_continuity_episodes WHERE persona_id = ?1
             ORDER BY 1",
            &values,
        )? {
            let current: Option<String> = self
                .connection
                .query_row(
                    &format!("SELECT {CHAT_PERSONA} {CHAT_PERSONA_FROM} WHERE chat.id = ?1"),
                    [&chat],
                    |row| row.get(0),
                )
                .map_err(storage)?;
            let key = current.as_deref().unwrap_or("__default__");
            self.connection
                .execute(
                    "UPDATE companion_session_states SET persona_key = ?2, persona_id = ?3
                     WHERE conversation_id = ?1 AND persona_id = ?4",
                    params![chat, key, current, id],
                )
                .map_err(storage)?;
            self.connection
                .execute(
                    "UPDATE companion_continuity_episodes
                     SET persona_key = ?2, persona_id = ?3, previous_conversation_id = NULL,
                         episode_index = (
                             SELECT COALESCE(MAX(other.episode_index), 0) + 1
                               FROM companion_continuity_episodes other
                              WHERE other.character_id = companion_continuity_episodes.character_id
                                AND other.persona_key = ?2)
                     WHERE conversation_id = ?1 AND persona_id = ?4",
                    params![chat, key, current, id],
                )
                .map_err(storage)?;
        }
        Ok(())
    }

    fn group_entry(&mut self, id: &str) -> Result<(), PurgeError> {
        let values = [Value::Text(id.to_owned())];
        if !self.exists("SELECT EXISTS(SELECT 1 FROM groups WHERE id=?1)", &values)? {
            return Err(PurgeError::NotFound);
        }
        let conversations = group_conversations(self.connection, id)?;
        for conversation in &conversations {
            if self.conversation_busy(conversation)? {
                return Err(PurgeError::Busy);
            }
        }
        for conversation in conversations {
            self.conversation(&conversation)?;
        }
        for table in [
            "group_lorebook_bindings",
            "group_scheduled_notes",
            "group_scene_assets",
            "group_scene_variants",
            "group_starting_scenes",
            "group_presentation_asset_refs",
            "group_members",
        ] {
            self.delete(table, "group_id=?1", &values)?;
        }
        self.delete("groups", "id=?1", &values)?;
        self.delete(
            "purge_queue",
            "entity_kind='group' AND entity_id=?1",
            &values,
        )?;
        Ok(())
    }

    fn character_entry(&mut self, id: &str) -> Result<(), PurgeError> {
        let text = Value::Text(id.to_owned());
        let one = std::slice::from_ref(&text);
        if !self.exists("SELECT EXISTS(SELECT 1 FROM characters WHERE id = ?1)", one)? {
            return Err(PurgeError::NotFound);
        }
        if !character_group_turns(self.connection, id)?.is_empty() {
            return Err(PurgeError::Busy);
        }
        for conversation in direct_conversations(self.connection, id)? {
            if self.conversation_busy(&conversation)? {
                return Err(PurgeError::Busy);
            }
        }
        self.character(id)
    }

    /// Deletes a character with its direct conversations, its companion
    /// state and group perspectives, and its catalog rows (scenes, starters,
    /// media links, lorebook bindings), and takes it out of every group.
    /// Group conversations it took part in stay readable with it as a past
    /// participant.
    fn character(&mut self, id: &str) -> Result<(), PurgeError> {
        for conversation in direct_conversations(self.connection, id)? {
            self.conversation(&conversation)?;
        }
        self.leave_groups(id)?;
        let text = Value::Text(id.to_owned());
        let one = std::slice::from_ref(&text);
        let spaces = self.strings(
            "SELECT space_id FROM group_companion_memory_spaces WHERE character_id = ?1",
            one,
        )?;
        self.authorize(id)?;
        for space in &spaces {
            self.authorize(space)?;
        }
        self.memory(None, &spaces)?;
        self.delete("companion_message_effects", "character_id = ?1", one)?;
        let sessions = "conversation_id IN (SELECT conversation_id FROM companion_session_states WHERE character_id = ?1)";
        self.delete_if_exists("companion_emotion_vectors", sessions, one)?;
        self.delete_if_exists("companion_state_signals", sessions, one)?;
        for table in [
            "companion_session_states",
            "companion_continuity_episodes",
            "companion_soul_apply_receipts",
            "companion_soul_fact_supersedes",
            "companion_soul_fact_sources",
            "companion_soul_facts",
            "companion_soul_states",
            "companion_growth_runs",
            "companion_consolidation_runs",
            "companion_scheduled_notes",
            "creation_lorebook_entry_runs",
            "starter_messages",
            "conversation_starters",
            "scene_assets",
            "scene_variants",
            "scenes",
            "character_presentation_asset_refs",
            "character_media",
            "character_lorebook_bindings",
        ] {
            self.delete(table, "character_id = ?1", one)?;
        }
        self.delete("characters", "id = ?1", one)?;
        self.delete(
            "purge_queue",
            "entity_kind = 'character' AND entity_id = ?1",
            one,
        )?;
        self.receipt.characters.push(id.parse().map_err(|error| {
            tracing::warn!(%error, "character failed");
            PurgeError::Storage {
                reason: "character: a storage step failed",
            }
        })?);
        Ok(())
    }

    /// Removes the character from each group that lists it: the remaining
    /// members keep their order and mute state, and the group's revision
    /// moves while its update time stays, so two devices removing the same
    /// character reach the same group content. A group left with fewer than
    /// two members keeps all its settings and gets a notice; its chats still
    /// run with the members it has.
    fn leave_groups(&mut self, character: &str) -> Result<(), PurgeError> {
        let groups = self.strings(
            "SELECT group_id FROM group_members WHERE character_id = ?1 ORDER BY group_id",
            &[Value::Text(character.to_owned())],
        )?;
        for group in groups {
            let values = [
                Value::Text(group.clone()),
                Value::Text(character.to_owned()),
            ];
            self.delete(
                "group_members",
                "group_id = ?1 AND character_id = ?2",
                &values,
            )?;
            let remaining = self.strings(
                "SELECT character_id FROM group_members WHERE group_id = ?1 ORDER BY ordinal",
                &values[..1],
            )?;
            let largest: i64 = self
                .connection
                .query_row(
                    "SELECT COALESCE(MAX(ordinal),-1) FROM group_members WHERE group_id=?1",
                    [&group],
                    |row| row.get(0),
                )
                .map_err(storage)?;
            let offset = largest.checked_add(1).ok_or(PurgeError::Storage {
                reason: "leave groups: a required value is missing",
            })?;
            self.connection
                .execute(
                    "UPDATE group_members SET ordinal = ordinal + ?2 WHERE group_id = ?1",
                    params![group, offset],
                )
                .map_err(storage)?;
            for (ordinal, member) in remaining.iter().enumerate() {
                self.connection
                    .execute(
                        "UPDATE group_members SET ordinal = ?3 WHERE group_id = ?1 AND character_id = ?2",
                        params![group, member, i64::try_from(ordinal).map_err(storage)?],
                    )
                    .map_err(storage)?;
            }
            self.connection
                .execute(
                    "UPDATE groups SET revision = revision + 1 WHERE id = ?1",
                    [&group],
                )
                .map_err(storage)?;
            if remaining.len() < 2 {
                record_notice(
                    self.connection,
                    PurgeNoticeEntity::Group,
                    &group,
                    PurgeNoticeReason::GroupBelowTwoMembers,
                    self.now,
                )?;
            }
        }
        Ok(())
    }

    /// Deletes the launch snapshots and provider replays the deleted rows
    /// named that nothing references any more, queues the assets the deleted
    /// rows mentioned, verifies every foreign key into the touched tables and
    /// withdraws the authorizations.
    fn finish(&mut self, now: TimestampMillis) -> Result<(), PurgeError> {
        for (table, ids) in [
            (
                "conversation_snapshot_artifacts",
                std::mem::take(&mut self.snapshot_artifacts),
            ),
            (
                "conversation_replay_artifacts",
                std::mem::take(&mut self.replay_artifacts),
            ),
        ] {
            let references = referencing_columns(self.connection, table, "artifact_id")?;
            let mut filter = String::from("artifact_id = ?1");
            for (child, column) in &references {
                filter.push_str(&format!(
                    " AND NOT EXISTS (SELECT 1 FROM \"{child}\" WHERE \"{column}\" = ?1)"
                ));
            }
            for id in ids {
                self.delete(table, &filter, &[Value::Text(id)])?;
            }
        }
        let uuids = serde_json::to_string(&self.uuids).map_err(storage)?;
        self.connection
            .execute(
                "INSERT OR IGNORE INTO media_gc_candidates (asset_id, queued_at)
                 SELECT id, ?2 FROM media_assets
                 WHERE id IN (SELECT value FROM json_each(?1)) AND retention <> 'library'",
                params![uuids, now.get()],
            )
            .map_err(storage)?;
        self.receipt.media_candidates = self.connection.query_row(
            "SELECT count(*) FROM media_gc_candidates candidate JOIN media_assets asset ON asset.id = candidate.asset_id
             WHERE candidate.asset_id IN (SELECT value FROM json_each(?1)) AND asset.retention <> 'library'",
            [uuids], |row| row.get::<_, i64>(0),
        ).map_err(storage)?.try_into().map_err(storage)?;
        for conversation in &self.receipt.conversations {
            self.connection
                .execute(
                    "DELETE FROM sync_conversation_marks WHERE conversation_id = ?1",
                    [conversation.to_string()],
                )
                .map_err(storage)?;
        }
        self.connection
            .execute("DELETE FROM purge_authorizations", [])
            .map_err(storage)?;
        self.check_foreign_keys()
    }

    fn check_foreign_keys(&self) -> Result<(), PurgeError> {
        let mut tables = self.tables.clone();
        for parent in &self.tables {
            for (child, _) in referencing_columns(self.connection, parent, "")? {
                tables.insert(child);
            }
        }
        for table in tables {
            let dangling: Option<String> = self
                .connection
                .query_row(
                    &format!("PRAGMA foreign_key_check(\"{table}\")"),
                    [],
                    |row| row.get(2),
                )
                .optional()
                .map_err(storage)?;
            if let Some(parent) = dangling {
                tracing::error!(
                    table,
                    parent,
                    reason = "a row still references a purged parent",
                    "a purge would leave a dangling reference"
                );
                return Err(PurgeError::Integrity);
            }
        }
        Ok(())
    }
}

pub(crate) fn purge_branch_memory_in(
    transaction: &Transaction<'_>,
    conversation_id: lettuce_types::ConversationId,
    branch_id: lettuce_types::ConversationBranchId,
    now: TimestampMillis,
) -> Result<(), PurgeError> {
    let mut purge = Purge::new(transaction, now);
    let values = [
        Value::Text(conversation_id.to_string()),
        Value::Text(branch_id.to_string()),
    ];
    if purge.exists(
        "SELECT EXISTS(SELECT 1 FROM dynamic_memory_runs AS run JOIN dynamic_memory_run_attempts AS attempt ON attempt.run_id = run.id WHERE run.conversation_id = ?1 AND run.branch_id = ?2 AND attempt.status IN ('created', 'processing'))",
        &values,
    )? {
        return Err(PurgeError::Busy);
    }
    let mut spaces = purge.strings(
        "SELECT space_id FROM conversation_memory_spaces WHERE conversation_id = ?1 AND branch_id = ?2 AND pooled = 0",
        &values,
    )?;
    spaces.extend(purge.strings(
        "SELECT space_id FROM group_companion_memory_spaces WHERE conversation_id = ?1 AND branch_id = ?2",
        &values,
    )?);
    for space in &spaces {
        purge.authorize(space)?;
    }
    for table in ["dynamic_memory_pending_approvals", "memory_synced_cursors"] {
        purge.delete(table, "conversation_id = ?1 AND branch_id = ?2", &values)?;
    }
    purge.delete(
        "dynamic_memory_pending_suffix_rewinds",
        "conversation_id = ?1 AND EXISTS (SELECT 1 FROM conversation_messages message WHERE message.conversation_id = ?1 AND message.branch_id = ?2 AND message.id = json_extract(pending_json, '$.value.tombstone.message_id'))",
        &values,
    )?;
    purge.delete(
        "memory_summary_unit_embeddings",
        "unit_id IN (SELECT id FROM memory_summary_units WHERE conversation_id = ?1 AND branch_id = ?2)",
        &values,
    )?;
    purge.delete(
        "memory_summary_unit_inputs",
        "parent_id IN (SELECT id FROM memory_summary_units WHERE conversation_id = ?1 AND branch_id = ?2)
         OR child_id IN (SELECT id FROM memory_summary_units WHERE conversation_id = ?1 AND branch_id = ?2)",
        &values,
    )?;
    purge.delete(
        "memory_summary_units",
        "conversation_id = ?1 AND branch_id = ?2",
        &values,
    )?;
    purge.memory(None, &spaces)?;
    purge.finish(now)
}

/// The TEXT, BLOB and untyped columns of `table`.
fn text_columns(connection: &Connection, table: &str) -> Result<Vec<String>, PurgeError> {
    connection
        .prepare(
            "SELECT name FROM pragma_table_info(?1)
             WHERE upper(type) IN ('TEXT', 'BLOB', 'ANY', '') ORDER BY cid",
        )
        .and_then(|mut statement| statement.query_map([table], |row| row.get(0))?.collect())
        .map_err(storage)
}

/// Every `(table, column)` whose foreign key points at `parent` (at its
/// `to` column when one is given).
fn referencing_columns(
    connection: &Connection,
    parent: &str,
    to: &str,
) -> Result<Vec<(String, String)>, PurgeError> {
    connection
        .prepare(
            "SELECT m.name, f.\"from\" FROM sqlite_schema AS m
             JOIN pragma_foreign_key_list(m.name) AS f
             WHERE m.type = 'table' AND f.\"table\" = ?1
               AND (?2 = '' OR f.\"to\" = ?2 OR f.\"to\" IS NULL)
             ORDER BY m.name, f.\"from\"",
        )
        .and_then(|mut statement| {
            statement
                .query_map([parent, to], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect()
        })
        .map_err(storage)
}

/// Every hyphenated UUID in `bytes`, lowercased.
fn collect_uuids(bytes: &[u8], out: &mut BTreeSet<String>) {
    const LENGTH: usize = 36;
    let mut start = 0;
    while start + LENGTH <= bytes.len() {
        let candidate = &bytes[start..start + LENGTH];
        let is_uuid = candidate.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        });
        if is_uuid {
            out.insert(String::from_utf8_lossy(candidate).to_ascii_lowercase());
            start += LENGTH;
        } else {
            start += 1;
        }
    }
}

fn direct_conversations(
    connection: &Connection,
    character: &str,
) -> Result<Vec<String>, PurgeError> {
    connection
        .prepare(
            "SELECT DISTINCT conversation.id FROM conversations conversation
             JOIN conversation_participants participant ON participant.conversation_id = conversation.id
             WHERE conversation.kind = 'direct' AND participant.source_kind = 'character'
               AND participant.source_id = ?1
             ORDER BY conversation.id",
        )
        .and_then(|mut statement| {
            statement
                .query_map([character], |row| row.get(0))?
                .collect()
        })
        .map_err(storage)
}

fn character_group_turns(
    connection: &Connection,
    character: &str,
) -> Result<Vec<String>, PurgeError> {
    connection.prepare(&format!(
        "SELECT DISTINCT turn.conversation_id FROM conversation_turns turn
         JOIN conversations conversation ON conversation.id=turn.conversation_id
         LEFT JOIN conversation_participants speaker ON speaker.conversation_id=turn.conversation_id AND speaker.id=turn.selected_speaker_participant_id
         WHERE conversation.kind='group' AND turn.status NOT IN {TERMINAL_TURN}
           AND (speaker.source_id=?1 OR (turn.selected_speaker_participant_id IS NULL AND EXISTS (
             SELECT 1 FROM conversation_participants participant WHERE participant.source_kind='character'
               AND participant.source_id=?1 AND participant.enabled=1 AND participant.conversation_id=conversation.id)))
         ORDER BY turn.conversation_id"
    )).and_then(|mut statement| statement.query_map([character], |row| row.get(0))?.collect()).map_err(storage)
}

/// The persona a chat's log runs under: its own setting, else the one it was launched with.
const CHAT_PERSONA: &str = "CASE COALESCE(settings.persona_provenance, 'launch_inherited')
      WHEN 'current_override' THEN json_extract(settings.persona_json, '$.value.source_id')
      WHEN 'disabled' THEN NULL
      ELSE json_extract(chat.kind_json, CASE chat.kind
             WHEN 'group' THEN '$.value.details.group.persona.value.source_id'
             ELSE '$.value.details.persona.value.source_id' END)
    END";
const CHAT_PERSONA_FROM: &str = "FROM conversations chat
    LEFT JOIN conversation_settings settings ON settings.conversation_id = chat.id";
/// Every chat, one-to-one or group, that still belongs to the persona.
pub(crate) fn persona_conversations(
    connection: &Connection,
    persona: &str,
) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare(&format!(
            "SELECT chat.id {CHAT_PERSONA_FROM} WHERE {CHAT_PERSONA} = ?1 ORDER BY chat.id"
        ))?
        .query_map([persona], |row| row.get(0))?
        .collect()
}

fn group_conversations(connection: &Connection, group: &str) -> Result<Vec<String>, PurgeError> {
    connection.prepare("SELECT id FROM conversations WHERE kind='group' AND json_extract(kind_json, '$.value.details.group.source_id')=?1 ORDER BY id")
        .and_then(|mut statement| statement.query_map([group], |row| row.get(0))?.collect()).map_err(storage)
}

/// Runs `work` in one immediate transaction with foreign key enforcement
/// off (restrict cycles between branches, messages and turns cannot be
/// deleted row by row otherwise); `finish` then checks every foreign key into
/// the touched tables before the commit, and enforcement is restored
/// whatever happened.
fn purge_on(
    connection: &mut Connection,
    foreign_keys_lost: &AtomicBool,
    now: TimestampMillis,
    work: impl FnOnce(&mut Purge<'_, '_>) -> Result<(), PurgeError>,
) -> Result<PurgeReceipt, PurgeError> {
    connection
        .pragma_update(None, "foreign_keys", false)
        .map_err(storage)?;
    let result = purge_transaction(connection, now, work);
    if !restore_foreign_keys(connection) {
        foreign_keys_lost.store(true, Ordering::SeqCst);
        tracing::error!(
            reason = "restoring the foreign_keys pragma failed",
            "foreign key enforcement could not be restored after a purge"
        );
        return Err(PurgeError::Storage {
            reason: "foreign key enforcement could not be restored after the purge",
        });
    }
    result
}

fn restore_foreign_keys(connection: &Connection) -> bool {
    (0..3).any(|_| {
        connection.pragma_update(None, "foreign_keys", true).is_ok()
            && connection
                .query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0))
                .is_ok_and(|enabled| enabled == 1)
    })
}

fn purge_transaction(
    connection: &mut Connection,
    now: TimestampMillis,
    work: impl FnOnce(&mut Purge<'_, '_>) -> Result<(), PurgeError>,
) -> Result<PurgeReceipt, PurgeError> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage)?;
    let receipt = {
        let mut purge = Purge::new(&transaction, now);
        work(&mut purge)?;
        purge.finish(now)?;
        purge.receipt
    };
    transaction.commit().map_err(storage)?;
    Ok(receipt)
}

pub(crate) fn queue_purge(
    connection: &Connection,
    kind: PurgeKind,
    id: &str,
    change: &lettuce_sync::CanonicalChange,
    now: TimestampMillis,
) -> rusqlite::Result<()> {
    connection
        .execute(
            "INSERT INTO purge_queue (entity_kind, entity_id, change_id, queued_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (entity_kind, entity_id) DO UPDATE SET change_id = excluded.change_id",
            params![
                kind.name(),
                id,
                change.id().as_uuid().to_string(),
                now.get()
            ],
        )
        .map(|_| ())
}

/// Whether a received delete of this synced entity still waits to run, or
/// the entity was kept and waits to be sent back (the scan also holds back
/// everything such an entity owns).
pub(crate) fn purge_queued(
    connection: &Connection,
    sync_kind: &str,
    id: &str,
) -> rusqlite::Result<bool> {
    let Some(kind) = PurgeKind::from_sync_kind(sync_kind) else {
        return Ok(false);
    };
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM purge_queue WHERE entity_kind = ?1 AND entity_id = ?2)
             OR EXISTS(SELECT 1 FROM purge_rejournals WHERE entity_kind = ?1 AND entity_id = ?2)",
        params![kind.name(), id],
        |row| row.get(0),
    )
}

/// Runs the purges received through sync. One that finds its entity gone is
/// dropped; one that is busy or fails stays queued for the next run.
/// How many times a received delete is tried before it is given up.
const MAX_QUEUED_PURGE_FAILURES: i64 = 8;

pub(crate) fn run_queued_purges_on(
    connection: &mut Connection,
    foreign_keys_lost: &AtomicBool,
    now: TimestampMillis,
) -> Result<Vec<PurgeReceipt>, PurgeError> {
    let queued: Vec<(String, String, String)> = connection
        .prepare(
            "SELECT entity_kind, entity_id, change_id FROM purge_queue
             ORDER BY queued_at, entity_kind, entity_id",
        )
        .and_then(|mut statement| {
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect()
        })
        .map_err(storage)?;
    let mut receipts = Vec::new();
    for (kind, id, change_id) in queued {
        let purge_kind = match kind.as_str() {
            "character" => PurgeKind::Character,
            "group" => PurgeKind::Group,
            "persona" => PurgeKind::Persona,
            _ => PurgeKind::Conversation,
        };
        if keep_on_recheck(connection, purge_kind, &id, &change_id, now)? {
            continue;
        }
        let result = purge_on(
            connection,
            foreign_keys_lost,
            now,
            |purge| match purge_kind {
                PurgeKind::Character => purge.character_entry(&id),
                PurgeKind::Group => purge.group_entry(&id),
                PurgeKind::Persona => purge.persona_entry(&id),
                PurgeKind::Conversation => purge.conversation_entry(&id),
            },
        );
        match result {
            Ok(receipt) => receipts.push(receipt),
            Err(PurgeError::NotFound) => {
                connection
                    .execute(
                        "DELETE FROM purge_queue WHERE entity_kind = ?1 AND entity_id = ?2",
                        params![kind, id],
                    )
                    .map_err(storage)?;
            }
            Err(_) if foreign_keys_lost.load(Ordering::SeqCst) => {
                return Err(PurgeError::Storage {
                    reason: "run queued purges on: stored data failed a consistency check",
                });
            }
            Err(PurgeError::Busy) => {}
            Err(error) => {
                tracing::warn!(%error, kind, "a received delete could not run yet");
                give_up_after_failures(connection, &kind, &id, now)?;
            }
        }
    }
    Ok(receipts)
}

/// Decides a queued delete again against what the device holds now (the
/// user may have chatted while it waited); a kept entity leaves the queue.
fn keep_on_recheck(
    connection: &mut Connection,
    kind: PurgeKind,
    id: &str,
    change_id: &str,
    now: TimestampMillis,
) -> Result<bool, PurgeError> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage)?;
    let exists: bool = transaction
        .query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {} WHERE id = ?1)",
                match kind {
                    PurgeKind::Conversation => "conversations",
                    PurgeKind::Character => "characters",
                    PurgeKind::Group => "groups",
                    PurgeKind::Persona => "personas",
                }
            ),
            [id],
            |row| row.get(0),
        )
        .map_err(storage)?;
    let kept = exists
        && crate::sync::sync_adapter::keep_queued_delete(&transaction, kind, change_id, now)?;
    if kept {
        transaction
            .execute(
                "DELETE FROM purge_queue WHERE entity_kind = ?1 AND entity_id = ?2",
                params![kind.name(), id],
            )
            .map_err(storage)?;
    }
    transaction.commit().map_err(storage)?;
    Ok(kept)
}

/// Counts one more failure of a queued delete; at the limit the delete is
/// dropped with a notice, and the next scan journals the entity again so
/// every device keeps it.
fn give_up_after_failures(
    connection: &Connection,
    kind: &str,
    id: &str,
    now: TimestampMillis,
) -> Result<(), PurgeError> {
    let failures: i64 = connection
        .query_row(
            "UPDATE purge_queue SET failures = failures + 1
             WHERE entity_kind = ?1 AND entity_id = ?2 RETURNING failures",
            params![kind, id],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if failures < MAX_QUEUED_PURGE_FAILURES {
        return Ok(());
    }
    connection
        .execute(
            "DELETE FROM purge_queue WHERE entity_kind = ?1 AND entity_id = ?2",
            params![kind, id],
        )
        .map_err(storage)?;
    let entity = match kind {
        "character" => PurgeNoticeEntity::Character,
        "group" => PurgeNoticeEntity::Group,
        "persona" => PurgeNoticeEntity::SyncEntity,
        _ => PurgeNoticeEntity::Conversation,
    };
    record_notice(
        connection,
        entity,
        id,
        PurgeNoticeReason::DroppedAfterFailures,
        now,
    )
}

/// What a notice is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PurgeNoticeEntity {
    Conversation,
    Character,
    Group,
    /// Another database file in the app's database directory, by file name.
    DatabaseFile,
    /// A media asset, by id.
    MediaAsset,
    /// A synced entity, as `<kind>/<id>`.
    SyncEntity,
    /// A usage record, by id.
    UsageRecord,
}

impl PurgeNoticeEntity {
    const ALL: [Self; 7] = [
        Self::Conversation,
        Self::Character,
        Self::Group,
        Self::DatabaseFile,
        Self::MediaAsset,
        Self::SyncEntity,
        Self::UsageRecord,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Conversation => "conversation",
            Self::Character => "character",
            Self::Group => "group",
            Self::DatabaseFile => "database_file",
            Self::MediaAsset => "media_asset",
            Self::SyncEntity => "sync_entity",
            Self::UsageRecord => "usage_record",
        }
    }
}

/// Why a delete needs the user's attention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PurgeNoticeReason {
    /// Another device deleted it, but this device had changes that device
    /// had not seen, so it was kept here and is sent back.
    KeptUnsentLocalChanges,
    /// A kept entity cannot be sent back whole yet: a snapshot or a
    /// referenced media blob is missing here, or content cannot be encoded.
    /// It is sent once complete.
    RejournalIncomplete,
    /// A kept entity was sent back without this asset or entity, which was
    /// still unavailable after repeated attempts.
    RejournalDropped,
    /// A delete received from another device kept failing here and was
    /// given up; the entity is kept and sent back.
    DroppedAfterFailures,
    /// Deleting a character left a group with fewer than two members; the
    /// group keeps its settings and needs members before it can start a chat.
    GroupBelowTwoMembers,
    /// Media collection was skipped because another database file could not
    /// be read; nothing is deleted until it can be.
    MediaCollectionSkipped,
    /// A synced entity cannot be encoded for sync here (for example it
    /// exceeds the largest change a session carries), so other devices do not
    /// receive its current state and changes received for it wait. It syncs
    /// again once it can be encoded.
    NotSynced,
    /// A sync conflict still waited for the user's choice when the sync
    /// journal started over; both sides are kept in
    /// `sync_carried_conflicts` and the entity keeps the side that was
    /// current.
    ConflictCarried,
    /// A stored usage record cannot be decoded; usage cost capture skips it
    /// and every other record is still processed.
    UsageRecordUnreadable,
    /// Usage cost capture could not be reconciled at startup; costs of
    /// earlier replies may be missing until a recalculation.
    UsageCostCaptureSkipped,
}

impl PurgeNoticeReason {
    const ALL: [Self; 10] = [
        Self::KeptUnsentLocalChanges,
        Self::RejournalIncomplete,
        Self::RejournalDropped,
        Self::DroppedAfterFailures,
        Self::GroupBelowTwoMembers,
        Self::MediaCollectionSkipped,
        Self::NotSynced,
        Self::ConflictCarried,
        Self::UsageRecordUnreadable,
        Self::UsageCostCaptureSkipped,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::KeptUnsentLocalChanges => "kept_unsent_local_changes",
            Self::RejournalIncomplete => "rejournal_incomplete",
            Self::RejournalDropped => "rejournal_dropped",
            Self::MediaCollectionSkipped => "media_collection_skipped",
            Self::DroppedAfterFailures => "dropped_after_failures",
            Self::GroupBelowTwoMembers => "group_below_two_members",
            Self::NotSynced => "not_synced",
            Self::ConflictCarried => "conflict_carried",
            Self::UsageRecordUnreadable => "usage_record_unreadable",
            Self::UsageCostCaptureSkipped => "usage_cost_capture_skipped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PurgeNotice {
    pub id: i64,
    pub entity: PurgeNoticeEntity,
    pub entity_id: String,
    pub reason: PurgeNoticeReason,
    pub recorded_at: TimestampMillis,
}

pub(crate) fn record_notice(
    connection: &Connection,
    entity: PurgeNoticeEntity,
    id: &str,
    reason: PurgeNoticeReason,
    now: TimestampMillis,
) -> Result<(), PurgeError> {
    connection
        .execute(
            "INSERT INTO purge_notices (entity_kind, entity_id, reason, recorded_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![entity.name(), id, reason.name(), now.get()],
        )
        .map(|_| ())
        .map_err(storage)
}

impl Database {
    /// How many concurrent-change conflicts of any entity kind wait for a
    /// resolution; the evidence of settled deletes and re-sent entities is
    /// visible here.
    pub fn unresolved_sync_conflict_count(&self) -> Result<u64, PurgeError> {
        let count: i64 = self
            .connection()
            .map_err(storage)?
            .query_row(
                "SELECT count(*) FROM sync_conflicts WHERE status = 'unresolved'",
                [],
                |row| row.get(0),
            )
            .map_err(storage)?;
        u64::try_from(count).map_err(storage)
    }

    /// The notices the user has not dismissed yet, oldest first.
    pub fn purge_notices(&self) -> Result<Vec<PurgeNotice>, PurgeError> {
        let connection = self.connection().map_err(storage)?;
        let rows: Vec<(i64, String, String, String, i64)> = connection
            .prepare(
                "SELECT id, entity_kind, entity_id, reason, recorded_at FROM purge_notices
                 WHERE dismissed_at IS NULL ORDER BY id",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    })?
                    .collect()
            })
            .map_err(storage)?;
        rows.into_iter()
            .map(|(id, entity, entity_id, reason, recorded_at)| {
                Ok(PurgeNotice {
                    id,
                    entity: PurgeNoticeEntity::ALL
                        .into_iter()
                        .find(|value| value.name() == entity)
                        .ok_or(PurgeError::Storage {
                            reason: "purge notices: a required value is missing",
                        })?,
                    entity_id,
                    reason: PurgeNoticeReason::ALL
                        .into_iter()
                        .find(|value| value.name() == reason)
                        .ok_or(PurgeError::Storage {
                            reason: "purge notices: a required value is missing",
                        })?,
                    recorded_at: TimestampMillis::new(recorded_at),
                })
            })
            .collect()
    }

    /// Records that media collection was skipped because the named database
    /// file could not be read, unless such a notice is still open.
    pub fn record_media_collection_skipped(
        &self,
        file_name: &str,
        now: TimestampMillis,
    ) -> Result<(), PurgeError> {
        let connection = self.connection().map_err(storage)?;
        let open: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM purge_notices WHERE entity_kind = 'database_file'
                   AND entity_id = ?1 AND reason = 'media_collection_skipped' AND dismissed_at IS NULL)",
                [file_name],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if open {
            return Ok(());
        }
        record_notice(
            &connection,
            PurgeNoticeEntity::DatabaseFile,
            file_name,
            PurgeNoticeReason::MediaCollectionSkipped,
            now,
        )
    }

    pub(crate) fn record_open_notice(
        connection: &Connection,
        entity: PurgeNoticeEntity,
        id: &str,
        reason: PurgeNoticeReason,
        now: TimestampMillis,
    ) -> Result<(), PurgeError> {
        let open: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM purge_notices WHERE entity_kind = ?1
                   AND entity_id = ?2 AND reason = ?3 AND dismissed_at IS NULL)",
                params![entity.name(), id, reason.name()],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if open {
            return Ok(());
        }
        record_notice(connection, entity, id, reason, now)
    }

    /// Records that usage cost capture recovery could not run, unless such
    /// a notice is still open.
    pub fn record_usage_cost_capture_skipped(
        &self,
        now: TimestampMillis,
    ) -> Result<(), PurgeError> {
        let connection = self.connection().map_err(storage)?;
        Self::record_open_notice(
            &connection,
            PurgeNoticeEntity::UsageRecord,
            "cost-capture",
            PurgeNoticeReason::UsageCostCaptureSkipped,
            now,
        )
    }

    /// Marks a notice as seen; `false` when there was no such open notice.
    pub fn dismiss_purge_notice(&self, id: i64, now: TimestampMillis) -> Result<bool, PurgeError> {
        self.connection()
            .map_err(storage)?
            .execute(
                "UPDATE purge_notices SET dismissed_at = ?2 WHERE id = ?1 AND dismissed_at IS NULL",
                params![id, now.get()],
            )
            .map(|updated| updated == 1)
            .map_err(storage)
    }
}

/// Records, in the purge's transaction, when the user deleted a synced
/// entity, so its sync delete carries that time (the delete triggers keep a
/// time already recorded).
fn record_deleted_at(
    connection: &Connection,
    kind: &str,
    id: &str,
    now: TimestampMillis,
) -> Result<(), PurgeError> {
    connection
        .execute(
            "INSERT INTO sync_deleted_entities (entity_kind, entity_id, deleted_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(entity_kind, entity_id) DO UPDATE SET deleted_at = excluded.deleted_at",
            params![kind, id, now.get()],
        )
        .map(|_| ())
        .map_err(storage)
}

impl Database {
    pub fn character_delete_conversations(
        &self,
        id: CharacterId,
        expected: Revision,
        key: &str,
        digest: &str,
    ) -> Result<Option<CharacterDeleteWork>, PurgeError> {
        let connection = self.connection().map_err(storage)?;
        if let Some(receipt) =
            crate::api_operation_adapter::lookup_in(&connection, "character_delete", key)
                .map_err(storage)?
        {
            return if receipt.request_digest == digest {
                Ok(None)
            } else {
                Err(PurgeError::Conflict)
            };
        }
        check_delete_revision(
            &connection,
            crate::LibraryKind::Character,
            &id.to_string(),
            expected,
        )?;
        let parse = |ids: Vec<String>| {
            ids.into_iter()
                .map(|id| id.parse().map_err(storage))
                .collect::<Result<Vec<_>, _>>()
        };
        Ok(Some(CharacterDeleteWork {
            direct_conversations: parse(direct_conversations(&connection, &id.to_string())?)?,
            group_conversations: parse(character_group_turns(&connection, &id.to_string())?)?,
        }))
    }

    pub fn purge_library_operation(
        &self,
        kind: crate::LibraryKind,
        id: &str,
        expected: Revision,
        key: &str,
        digest: &str,
        now: TimestampMillis,
    ) -> Result<(), PurgeError> {
        let (name, command) = match kind {
            crate::LibraryKind::Character => ("character", "character_delete"),
            crate::LibraryKind::Group => ("group", "group_delete"),
            crate::LibraryKind::Persona => ("persona", "persona_delete"),
        };
        if key.trim().is_empty() || digest.trim().is_empty() {
            return Err(PurgeError::Conflict);
        }
        let mut connection = self.connection().map_err(storage)?;
        purge_on(&mut connection, &self.foreign_keys_lost, now, |purge| {
            if let Some(receipt) =
                crate::api_operation_adapter::lookup_in(purge.connection, command, key)
                    .map_err(storage)?
            {
                return if receipt.request_digest == digest {
                    Ok(())
                } else {
                    Err(PurgeError::Conflict)
                };
            }
            check_delete_revision(purge.connection, kind, id, expected)?;
            record_deleted_at(purge.connection, name, id, now)?;
            match kind {
                crate::LibraryKind::Character => purge.character_entry(id),
                crate::LibraryKind::Group => purge.group_entry(id),
                crate::LibraryKind::Persona => purge.persona_entry(id),
            }?;
            crate::api_operation_adapter::insert_in(
                purge.connection,
                &lettuce_transfer::BackupApiOperationReceipt {
                    result_format_version: 2,
                    command: command.into(),
                    client_operation_id: key.into(),
                    request_digest: digest.into(),
                    result: serde_json::json!(true),
                    committed_at: now,
                },
            )
            .map_err(storage)
        })
        .map(|_| ())
    }

    pub fn group_delete_conversations(
        &self,
        id: GroupId,
        expected: Revision,
        key: &str,
        digest: &str,
    ) -> Result<Option<Vec<ConversationId>>, PurgeError> {
        self.delete_conversations(
            (crate::LibraryKind::Group, "group_delete"),
            &id.to_string(),
            expected,
            (key, digest),
            group_conversations,
        )
    }

    /// The chats a persona takes with it; `None` when this delete already ran.
    pub fn persona_delete_conversations(
        &self,
        id: PersonaId,
        expected: Revision,
        key: &str,
        digest: &str,
    ) -> Result<Option<Vec<ConversationId>>, PurgeError> {
        self.delete_conversations(
            (crate::LibraryKind::Persona, "persona_delete"),
            &id.to_string(),
            expected,
            (key, digest),
            |connection, id| persona_conversations(connection, id).map_err(storage),
        )
    }

    fn delete_conversations(
        &self,
        (kind, command): (crate::LibraryKind, &str),
        id: &str,
        expected: Revision,
        (key, digest): (&str, &str),
        conversations: impl FnOnce(&Connection, &str) -> Result<Vec<String>, PurgeError>,
    ) -> Result<Option<Vec<ConversationId>>, PurgeError> {
        let connection = self.connection().map_err(storage)?;
        if let Some(receipt) =
            crate::api_operation_adapter::lookup_in(&connection, command, key).map_err(storage)?
        {
            return if receipt.request_digest == digest {
                Ok(None)
            } else {
                Err(PurgeError::Conflict)
            };
        }
        check_delete_revision(&connection, kind, id, expected)?;
        conversations(&connection, id)?
            .into_iter()
            .map(|id| id.parse().map_err(storage))
            .collect::<Result<Vec<_>, _>>()
            .map(Some)
    }

    /// Deletes a conversation (direct or group) and every row it owns.
    /// Usage events stay. Refused while a generation or memory run is active.
    pub fn purge_conversation(
        &self,
        id: ConversationId,
        now: TimestampMillis,
    ) -> Result<PurgeReceipt, PurgeError> {
        let mut connection = self.connection().map_err(storage)?;
        purge_on(&mut connection, &self.foreign_keys_lost, now, |purge| {
            record_deleted_at(purge.connection, "conversation", &id.to_string(), now)?;
            purge.conversation_entry(&id.to_string())
        })
    }

    /// Deletes a character, its direct conversations and its companion
    /// memory and state, and takes it out of every group. Refused while one
    /// of its conversations is busy.
    pub fn purge_character(
        &self,
        id: CharacterId,
        now: TimestampMillis,
    ) -> Result<PurgeReceipt, PurgeError> {
        let mut connection = self.connection().map_err(storage)?;
        purge_on(&mut connection, &self.foreign_keys_lost, now, |purge| {
            record_deleted_at(purge.connection, "character", &id.to_string(), now)?;
            purge.character_entry(&id.to_string())
        })
    }

    /// Runs the deletes received through sync that have not run yet.
    pub fn run_queued_purges(&self, now: TimestampMillis) -> Result<Vec<PurgeReceipt>, PurgeError> {
        let mut connection = self.connection().map_err(storage)?;
        run_queued_purges_on(&mut connection, &self.foreign_keys_lost, now)
    }
}

fn check_delete_revision(
    connection: &Connection,
    kind: crate::LibraryKind,
    id: &str,
    expected: Revision,
) -> Result<(), PurgeError> {
    let table = match kind {
        crate::LibraryKind::Character => "characters",
        crate::LibraryKind::Group => "groups",
        crate::LibraryKind::Persona => "personas",
    };
    let actual: Option<i64> = connection
        .query_row(
            &format!("SELECT revision FROM {table} WHERE id=?1"),
            [id],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    match actual {
        None => Err(PurgeError::NotFound),
        Some(actual) if u64::try_from(actual).map_err(storage)? == expected.get() => Ok(()),
        Some(_) => Err(PurgeError::Conflict),
    }
}

#[cfg(test)]
pub(crate) mod tests;
