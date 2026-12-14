use std::collections::BTreeMap;

use lettuce_characters::{CreateCharacterPlan, CreateGroupPlan};
use lettuce_transfer::{
    BackupConversationArtifact, ProviderBackupGraph, ProviderBackupRestoreWriteError,
    ProviderBackupRestoreWriter,
};
use lettuce_types::Revision;
use rusqlite::{TransactionBehavior, params};

use crate::Database;
use crate::lorebook::lorebook_adapter::OwnerKind;

type Error = ProviderBackupRestoreWriteError;

fn storage<E: std::fmt::Debug>(error: E) -> Error {
    tracing::warn!(?error, "a provider backup restore write step failed");
    Error::Storage {
        reason: "a provider backup restore write step failed",
    }
}

fn invalid<E: std::fmt::Debug>(error: E) -> Error {
    tracing::warn!(?error, "a provider backup restore value is invalid");
    Error::InvalidData {
        reason: "a provider backup restore value is invalid",
    }
}

fn sql_revision(revision: Revision) -> Result<i64, Error> {
    i64::try_from(revision.get()).map_err(invalid)
}

impl ProviderBackupRestoreWriter for Database {
    fn restore_provider_backup_graph(
        &self,
        graph: &ProviderBackupGraph,
        artifacts: &[BackupConversationArtifact],
    ) -> Result<(), Error> {
        let mut settled = graph.clone();
        lettuce_transfer::settle_in_flight_generation(&mut settled);
        settled.conversation_usage.canonicalize_and_validate(&settled.conversation_runtime, &settled.job_backup).map_err(invalid)?;
        let graph = &settled;
        let mut connection = self.connection().map_err(storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;
        let populated = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM playground_history) OR EXISTS(SELECT 1 FROM image_loras) OR EXISTS(SELECT 1 FROM provider_accounts) OR EXISTS(SELECT 1 FROM prompt_documents) OR EXISTS(SELECT 1 FROM personas) OR EXISTS(SELECT 1 FROM lorebooks) OR EXISTS(SELECT 1 FROM characters) OR EXISTS(SELECT 1 FROM groups) OR EXISTS(SELECT 1 FROM media_blobs) OR EXISTS(SELECT 1 FROM media_assets) OR EXISTS(SELECT 1 FROM model_profiles) OR EXISTS(SELECT 1 FROM audio_providers) OR EXISTS(SELECT 1 FROM user_voices) OR EXISTS(SELECT 1 FROM asr_vocabulary_terms) OR EXISTS(SELECT 1 FROM asr_corrections) OR EXISTS(SELECT 1 FROM asr_voice_examples) OR EXISTS(SELECT 1 FROM legacy_import_runs) OR EXISTS(SELECT 1 FROM legacy_usage_records) OR EXISTS(SELECT 1 FROM backup_restore_admissions) OR EXISTS(SELECT 1 FROM jobs) OR EXISTS(SELECT 1 FROM api_operation_receipts) OR EXISTS(SELECT 1 FROM conversations)",
                [],
                |row| row.get::<_, bool>(0),
            )
            .map_err(storage)?;
        if populated {
            return Err(Error::TargetNotEmpty);
        }
        transaction
            .execute_batch("PRAGMA defer_foreign_keys = ON")
            .map_err(storage)?;
        let device = lettuce_settings::DeviceSettings {
            trusted_certificates: graph.device.trusted_certificates.clone(),
            embedding: graph.device.embedding,
            onnx: graph.device.onnx,
            llm_models_dir: None,
            speech: graph.device.speech.clone(),
            retained_model_roots: Default::default(),
        };
        if device != lettuce_settings::DeviceSettings::default() {
            crate::replace_device_settings_in(&transaction, &device).map_err(invalid)?;
        }
        for day in &graph.device.app_usage_days {
            transaction
                .execute(
                    "INSERT INTO app_usage_days (day, active_ms, updated_at) VALUES (?1, ?2, ?3)",
                    params![
                        day.day,
                        i64::try_from(day.active_ms).map_err(|error| {
                            tracing::warn!(%error, "restore provider backup graph failed");
                            Error::InvalidData {
                                reason: "restore provider backup graph: a value could not be read or converted",
                            }
                        })?,
                        day.updated_at.get()
                    ],
                )
                .map_err(invalid)?;
        }
        let authored = &graph.authored;
        for blob in &authored.media_blobs {
            let mut row = blob.clone();
            if row.state == lettuce_media::BlobState::Missing {
                row.state = lettuce_media::BlobState::Ready;
            }
            crate::insert_media_blob_row(&transaction, &row).map_err(invalid)?;
        }
        for asset in &authored.media_assets {
            crate::insert_media_asset_row(&transaction, asset).map_err(invalid)?;
        }
        for blob in &authored.media_blobs {
            if blob.state == lettuce_media::BlobState::Missing {
                transaction
                    .execute(
                        "UPDATE media_blobs SET state = 'missing' WHERE id = ?1",
                        [blob.id.to_string()],
                    )
                    .map_err(storage)?;
            }
        }
        for account in &graph.accounts {
            crate::insert_provider_account_row(&transaction, account).map_err(invalid)?;
        }
        for profile in &graph.profiles {
            crate::insert_model_profile_row(&transaction, profile).map_err(invalid)?;
        }
        for prompt in &graph.prompts {
            crate::catalog::prompt_adapter::insert_imported_document(&transaction, prompt)
                .map_err(invalid)?;
        }
        for provider in &graph.audio_providers {
            crate::media::tts_adapter::insert_audio_provider_row(&transaction, provider)
                .map_err(invalid)?;
        }
        for voice in &graph.user_voices {
            crate::media::tts_adapter::insert_user_voice_row(&transaction, voice)
                .map_err(invalid)?;
        }
        for persona in &authored.personas {
            crate::catalog::persona_adapter::insert_persona(&transaction, persona.clone())
                .map_err(invalid)?;
        }
        for lorebook in &authored.lorebooks {
            crate::lorebook::lorebook_adapter::insert_lorebook_details(&transaction, lorebook)
                .map_err(invalid)?;
        }
        for details in &authored.characters {
            crate::catalog::character_adapter::insert_character_plan(
                &transaction,
                &CreateCharacterPlan {
                    character: details.character.clone(),
                    scenes: details.scenes.clone(),
                    variants: details.variants.clone(),
                    starters: details.starters.clone(),
                },
            )
            .map_err(invalid)?;
        }
        for details in &authored.groups {
            crate::catalog::group_adapter::insert_group_rows(
                &transaction,
                &CreateGroupPlan {
                    group: details.group.clone(),
                    starting_scene: details.starting_scene.clone(),
                },
            )
            .map_err(invalid)?;
        }
        for owner in &authored.character_lorebooks {
            crate::lorebook::lorebook_adapter::insert_bindings_in(
                &transaction,
                OwnerKind::Character,
                &owner.owner_id.to_string(),
                &owner.bindings,
            )
            .map_err(invalid)?;
        }
        for owner in &authored.persona_lorebooks {
            crate::lorebook::lorebook_adapter::insert_bindings_in(
                &transaction,
                OwnerKind::Persona,
                &owner.owner_id.to_string(),
                &owner.bindings,
            )
            .map_err(invalid)?;
        }
        for owner in &authored.group_lorebooks {
            crate::lorebook::lorebook_adapter::insert_bindings_in(
                &transaction,
                OwnerKind::Group,
                &owner.owner_id.to_string(),
                &owner.bindings,
            )
            .map_err(invalid)?;
        }
        let default = &authored.persona_default;
        transaction
            .execute(
                "UPDATE persona_defaults SET default_persona_id=?1,revision=?2,created_at=?3,updated_at=?4 WHERE id=1",
                params![
                    default.persona_id.map(|id| id.to_string()),
                    sql_revision(default.revision)?,
                    default.created_at.get(),
                    default.updated_at.get()
                ],
            )
            .map_err(invalid)?;
        let settings = &graph.settings;
        let selections = &graph.selections;
        let payload = serde_json::to_string(&settings.value).map_err(invalid)?;
        transaction
            .execute(
                "UPDATE app_settings SET default_model_profile_id=?1,dynamic_memory_model_profile_id=?2,group_speaker_model_profile_id=?3,default_prompt_document_id=?4,format_version=?5,payload_json=?6,revision=?7,created_at=?8,updated_at=?9,model_settings_json=?10 WHERE id=1",
                params![
                    selections.default_model_profile_id.map(|id| id.to_string()),
                    selections
                        .dynamic_memory_model_profile_id
                        .map(|id| id.to_string()),
                    selections
                        .group_speaker_model_profile_id
                        .map(|id| id.to_string()),
                    selections.default_prompt_document_id.map(|id| id.to_string()),
                    lettuce_settings::GLOBAL_SETTINGS_FORMAT_VERSION,
                    payload,
                    sql_revision(settings.revision)?,
                    settings.created_at.get(),
                    settings.updated_at.get(),
                    crate::encode_global_model_settings(&settings.model_settings)
                        .map_err(invalid)?
                ],
            )
            .map_err(invalid)?;
        let learning = &graph.asr_learning;
        crate::media::speech_learning_adapter::insert_learning_batch_in(
            &transaction,
            lettuce_speech::AsrLearningBatch {
                vocabulary: learning.vocabulary.clone(),
                corrections: learning.corrections.clone(),
                ignored_suggestions: learning.ignored_suggestions.clone(),
                voice_examples: learning.voice_examples.clone(),
            },
        )
        .map_err(invalid)?;
        let jobs = lettuce_jobs::InMemoryJobStore::restore(graph.job_backup.jobs.clone())
            .map_err(invalid)?;
        crate::job_adapter::persist_changes(
            &transaction,
            &BTreeMap::new(),
            &crate::job_adapter::records_by_id(jobs.stored_records()),
        )
        .map_err(invalid)?;
        for inference in &graph.job_backup.inference {
            let evidence = &inference.evidence;
            let record = lettuce_usage::JobInferenceUsage {
                result: None,
                ..evidence.clone()
            };
            transaction
                .execute(
                    "INSERT INTO job_inference_usage (id, job_id, admitted_at, record_json, result_json) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        evidence.id.to_string(),
                        evidence.job_id.to_string(),
                        evidence.admitted_at.get(),
                        crate::encode_versioned(&record, 1).map_err(invalid)?,
                        evidence
                            .result
                            .as_ref()
                            .map(|result| crate::encode_versioned(result, 1))
                            .transpose()
                            .map_err(invalid)?
                    ],
                )
                .map_err(invalid)?;
            if let Some(basis) = &inference.cost_basis {
                transaction
                    .execute(
                        "INSERT INTO job_usage_costs (event_id, basis_json) VALUES (?1, ?2)",
                        params![
                            evidence.id.to_string(),
                            crate::encode_versioned(basis, 1).map_err(invalid)?
                        ],
                    )
                    .map_err(invalid)?;
            }
        }
        for record in &graph.job_backup.speech_transcriptions {
            crate::media::speech_adapter::insert_restored_in(&transaction, record)
                .map_err(invalid)?;
        }
        for record in &graph.job_backup.speech_syntheses {
            crate::media::tts_synthesis_adapter::insert_restored_in(&transaction, record)
                .map_err(invalid)?;
        }
        for record in &graph.job_backup.image_generations {
            crate::media::image_generation_adapter::insert_restored_in(&transaction, record)
                .map_err(invalid)?;
        }
        for receipt in &graph.job_backup.api_operation_receipts {
            crate::api_operation_adapter::insert_in(&transaction, receipt).map_err(invalid)?;
        }
        crate::job_details_adapter::insert_restored_in(&transaction, &graph.job_backup)
            .map_err(invalid)?;
        crate::models::local_model_jobs_adapter::insert_restored_in(
            &transaction,
            &graph.job_backup,
        )
        .map_err(invalid)?;
        let restored_at = lettuce_types::TimestampMillis::now().map_err(storage)?;
        for artifact in artifacts {
            crate::conversation::conversation_artifact_adapter::insert_trusted_artifact_in(
                &transaction,
                &artifact.descriptor,
                &artifact.bytes,
                restored_at,
            )
            .map_err(invalid)?;
        }
        let runtime = graph
            .conversation_runtime
            .conversations
            .iter()
            .map(|runtime| (runtime.conversation_id, runtime))
            .collect::<BTreeMap<_, _>>();
        let outbox = graph
            .conversation_outbox
            .conversations
            .iter()
            .map(|outbox| (outbox.conversation_id, outbox))
            .collect::<BTreeMap<_, _>>();
        for proof in &graph.conversation_usage.tombstones {
            crate::usage_clear::insert_tombstone_in(&transaction, proof).map_err(invalid)?;
        }
        let mut usage = BTreeMap::<_, Vec<_>>::new();
        for entry in &graph.conversation_usage.events {
            usage
                .entry(entry.event.record.turn_id)
                .or_default()
                .push(entry.event.clone());
        }
        let mut histories = graph
            .conversation_history
            .conversations
            .iter()
            .collect::<Vec<_>>();
        histories.sort_by_key(|history| {
            (
                history.aggregate.conversation.created_at,
                history.aggregate.conversation.id,
            )
        });
        for space in &graph.memory.unbound_pools {
            let pool = graph
                .memory
                .pools
                .iter()
                .find(|pool| pool.space_id == space.id)
                .ok_or(Error::InvalidData {
                    reason: "restore provider backup graph: a required value is missing",
                })?;
            transaction
                .execute(
                    "INSERT INTO memory_spaces (id, revision) VALUES (?1, ?2)",
                    params![space.id.to_string(), sql_revision(space.revision)?],
                )
                .map_err(invalid)?;
            crate::memory::memory_adapter::insert_items(&transaction, space.id, &space.items)
                .map_err(invalid)?;
            transaction
                .execute(
                    "INSERT INTO companion_memory_pools (character_id, space_id) VALUES (?1, ?2)",
                    params![pool.character_id.to_string(), space.id.to_string()],
                )
                .map_err(invalid)?;
            crate::conversation::conversation_history_writer::insert_projections_in(
                &transaction,
                space.id,
                &graph.memory_projections.projections,
            )
            .map_err(invalid)?;
        }
        let mut tombstoned = Vec::new();
        for history in histories {
            let conversation_id = history.aggregate.conversation.id;
            let mut restored_history = history.clone();
            for message in &mut restored_history.messages {
                if message.message.visibility
                    == lettuce_conversations::MessageVisibility::Tombstoned
                {
                    message.message.visibility = lettuce_conversations::MessageVisibility::Hidden;
                    tombstoned.push((conversation_id, message.message.id));
                }
            }
            let turns = runtime
                .get(&conversation_id)
                .map(|runtime| {
                    runtime
                        .turns
                        .iter()
                        .map(|turn| turn.turn.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let attempt_runtime = runtime
                .get(&conversation_id)
                .map(|runtime| {
                    runtime
                        .turns
                        .iter()
                        .flat_map(|turn| turn.attempts.iter().cloned())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let events = turns
                .iter()
                .flat_map(|turn| usage.get(&turn.id).into_iter().flatten().cloned())
                .collect::<Vec<_>>();
            let is_pool = |space: &&lettuce_transfer::BackupMemorySpace| {
                graph
                    .memory
                    .pools
                    .iter()
                    .any(|pool| pool.space_id == space.snapshot.id)
            };
            let memory = graph.memory.spaces.iter().find(|space| {
                space.conversation_id == conversation_id
                    && !is_pool(space)
                    && space.perspective_character_id.is_none()
                    && restored_history.aggregate.branches.iter().any(|branch| {
                        branch.parent_branch_id.is_none() && Some(branch.id) == space.branch_id
                    })
            });
            let pool = graph.memory.spaces.iter().find(|space| {
                is_pool(space)
                    && (space.conversation_id == conversation_id
                        || space.shared_conversation_ids.contains(&conversation_id))
            });
            let projections = [memory, pool]
                .into_iter()
                .flatten()
                .flat_map(|space| {
                    graph
                        .memory_projections
                        .projections
                        .iter()
                        .filter(|projection| projection.space_id == space.snapshot.id)
                        .cloned()
                })
                .collect::<Vec<_>>();
            let (operations, events_out) = outbox
                .get(&conversation_id)
                .map_or((&[][..], &[][..]), |outbox| {
                    (outbox.operations.as_slice(), outbox.events.as_slice())
                });
            crate::conversation::conversation_history_writer::insert_historical_conversation(
                &transaction,
                crate::conversation::conversation_history_writer::HistoricalConversation {
                    history: &restored_history,
                    turns: &turns,
                    usage: &events,
                    snapshots: Vec::new(),
                    creation: crate::conversation::conversation_history_writer::HistoricalCreation::Exact {
                        operations,
                        events: events_out,
                    },
                    memory,
                    pool,
                    memory_projections: &projections,
                    runtime: &attempt_runtime,
                    companion: None,
                },
            )
            .map_err(invalid)?;
        }
        for space in &graph.memory.spaces {
            let Some(branch_id) = space.branch_id else {
                continue;
            };
            if let Some(character_id) = space.perspective_character_id {
                let existing: bool = transaction.query_row("SELECT EXISTS(SELECT 1 FROM group_companion_memory_spaces WHERE conversation_id = ?1 AND branch_id = ?2 AND character_id = ?3)", params![space.conversation_id.to_string(), branch_id.to_string(), character_id.to_string()], |row| row.get(0)).map_err(invalid)?;
                if existing {
                    continue;
                }
                crate::memory::memory_adapter::insert_perspective_space_in(
                    &transaction,
                    space.conversation_id,
                    branch_id,
                    character_id,
                    &space.snapshot,
                )
                .map_err(invalid)?;
            } else {
                let existing: bool = transaction.query_row("SELECT EXISTS(SELECT 1 FROM conversation_memory_spaces WHERE conversation_id = ?1 AND branch_id = ?2 AND pooled = 0)", params![space.conversation_id.to_string(), branch_id.to_string()], |row| row.get(0)).map_err(invalid)?;
                if existing {
                    continue;
                }
                crate::memory::memory_adapter::insert_space_in(
                    &transaction,
                    space.conversation_id,
                    branch_id,
                    &space.snapshot,
                )
                .map_err(invalid)?;
            }
            let projections = graph
                .memory_projections
                .projections
                .iter()
                .filter(|projection| projection.space_id == space.snapshot.id)
                .cloned()
                .collect::<Vec<_>>();
            crate::conversation::conversation_history_writer::insert_memory_state(
                &transaction,
                space.conversation_id,
                space,
                true,
                &projections,
            )
            .map_err(invalid)?;
        }
        for cursor in &graph.memory.synced_cursors {
            transaction.execute("INSERT INTO memory_synced_cursors (conversation_id,branch_id,window_end) VALUES (?1,?2,?3)", params![cursor.conversation_id.to_string(),cursor.branch_id.to_string(),i64::try_from(cursor.window_end).map_err(invalid)?]).map_err(invalid)?;
        }
        for follow_up in &graph.conversation_history.scene_follow_ups {
            crate::conversation::scene_follow_up_adapter::insert_restored_in(
                &transaction,
                follow_up,
            )
            .map_err(invalid)?;
        }
        let persona_key = |persona_id: Option<lettuce_types::PersonaId>| {
            persona_id.map_or_else(|| "__default__".to_owned(), |id| id.to_string())
        };
        let companion = &graph.companion_state;
        for relationship in &companion.relationships {
            let state = &relationship.state;
            transaction
                .execute(
                    "INSERT INTO companion_relationship_states (character_id, persona_key, persona_id, closeness, trust, affection, tension, stability, interaction_count, last_interaction_at, revision, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                    params![
                        relationship.character_id.to_string(),
                        persona_key(relationship.persona_id),
                        relationship.persona_id.map(|id| id.to_string()),
                        state.closeness,
                        state.trust,
                        state.affection,
                        state.tension,
                        state.stability,
                        i64::from(state.interaction_count),
                        state.last_interaction_at.get(),
                        sql_revision(relationship.revision)?,
                        relationship.created_at.get(),
                        relationship.updated_at.get()
                    ],
                )
                .map_err(invalid)?;
        }
        for session in &companion.sessions {
            let owner = session.owner;
            transaction
                .execute(
                    "INSERT INTO companion_session_states (conversation_id, character_id, persona_key, persona_id, initial_hash, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        owner.conversation_id.to_string(),
                        owner.character_id.to_string(),
                        persona_key(owner.persona_id),
                        owner.persona_id.map(|id| id.to_string()),
                        crate::hex_decode(session.initial_state_hash.as_str()).map_err(invalid)?,
                        session.created_at.get(),
                        session.updated_at.get()
                    ],
                )
                .map_err(invalid)?;
        }
        for episode in &companion.episodes {
            transaction
                .execute(
                    "INSERT INTO companion_continuity_episodes (conversation_id, character_id, persona_key, persona_id, episode_index, previous_conversation_id, started_at, ended_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        episode.conversation_id.to_string(),
                        episode.character_id.to_string(),
                        persona_key(episode.persona_id),
                        episode.persona_id.map(|id| id.to_string()),
                        i64::from(episode.episode_index),
                        episode.previous_conversation_id.map(|id| id.to_string()),
                        episode.started_at.get(),
                        episode.ended_at.map(lettuce_types::TimestampMillis::get),
                        episode.updated_at.get()
                    ],
                )
                .map_err(invalid)?;
        }
        for soul in &companion.souls {
            let owner = match soul.conversation_id {
                Some(conversation_id) => lettuce_companions::SoulOwner::Conversation {
                    character_id: soul.character_id,
                    conversation_id,
                },
                None => lettuce_companions::SoulOwner::Character(soul.character_id),
            };
            let scope = crate::companion::soul_adapter::scope(owner);
            for table in ["companion_soul_facts", "companion_soul_states"] {
                transaction
                    .execute(
                        &format!("DELETE FROM {table} WHERE character_id = ?1 AND scope = ?2"),
                        params![soul.character_id.to_string(), scope],
                    )
                    .map_err(invalid)?;
            }
            transaction
                .execute(
                    "INSERT INTO companion_soul_states (character_id, scope, revision, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        soul.character_id.to_string(),
                        scope,
                        sql_revision(soul.revision)?,
                        soul.created_at.get(),
                        soul.updated_at.get()
                    ],
                )
                .map_err(invalid)?;
            crate::companion::soul_adapter::insert_facts(&transaction, owner, &soul.facts)
                .map_err(invalid)?;
            for receipt in &soul.receipts {
                transaction
                    .execute(
                        "INSERT INTO companion_soul_apply_receipts (operation_id, character_id, expected_revision, resulting_revision, applied_at, change_hash, scope) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![
                            receipt.operation_id.to_string(),
                            soul.character_id.to_string(),
                            sql_revision(receipt.expected_revision)?,
                            sql_revision(receipt.resulting_revision)?,
                            receipt.applied_at.get(),
                            crate::hex_decode(receipt.change_hash.as_str()).map_err(invalid)?,
                            scope
                        ],
                    )
                    .map_err(invalid)?;
            }
        }
        for note in &companion.scheduled_notes {
            crate::memory::scheduled_note_adapter::insert_restored_note_in(&transaction, note)
                .map_err(invalid)?;
        }
        for note in &companion.group_scheduled_notes {
            crate::memory::group_note_adapter::insert_restored_note_in(&transaction, note)
                .map_err(invalid)?;
        }
        for pool in &graph.memory.pools {
            transaction
                .execute(
                    "INSERT OR IGNORE INTO companion_memory_pools (character_id, space_id) VALUES (?1, ?2)",
                    params![pool.character_id.to_string(), pool.space_id.to_string()],
                )
                .map_err(invalid)?;
            let stored: String = transaction
                .query_row(
                    "SELECT space_id FROM companion_memory_pools WHERE character_id = ?1",
                    [pool.character_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(invalid)?;
            if stored != pool.space_id.to_string() {
                return Err(Error::InvalidData {
                    reason: "restore provider backup graph: a value failed validation",
                });
            }
        }
        for record in &graph.memory.manual_edits {
            crate::memory::memory_manual_adapter::insert_manual_record_in(&transaction, record)
                .map_err(invalid)?;
        }
        for receipt in &graph.memory.retrieval_accesses {
            let access = &receipt.access;
            transaction
                .execute(
                    "INSERT INTO memory_retrieval_accesses (conversation_id, turn_id, attempt_id, space_id, expected_revision, resulting_revision, selected_memory_ids_json, promoted_memory_ids_json, accessed_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        access.conversation_id.to_string(),
                        access.turn_id.to_string(),
                        access.attempt_id.to_string(),
                        access.space_id.to_string(),
                        sql_revision(access.expected_revision)?,
                        sql_revision(receipt.resulting_revision)?,
                        serde_json::to_string(&access.selected_memory_ids).map_err(invalid)?,
                        serde_json::to_string(&receipt.promoted_memory_ids).map_err(invalid)?,
                        access.accessed_at.get()
                    ],
                )
                .map_err(invalid)?;
        }
        for approval in &graph.dynamic_memory.pending_approvals {
            transaction
                .execute(
                    "INSERT INTO dynamic_memory_pending_approvals (conversation_id, branch_id, prompted_message_count, pending, skipped, updated_at) VALUES (?1, ?6, ?2, ?3, ?4, ?5)",
                    params![
                        approval.conversation_id.to_string(),
                        i64::try_from(approval.prompted_message_count).map_err(invalid)?,
                        approval.pending,
                        approval.skipped,
                        approval.updated_at.get(),
                        approval.branch_id.to_string()
                    ],
                )
                .map_err(invalid)?;
        }
        for owed in &graph.dynamic_memory.pending_suffix_rewinds {
            transaction
                .execute(
                    "INSERT INTO dynamic_memory_pending_suffix_rewinds (conversation_id, operation_key, pending_json, recorded_at) VALUES (?1, ?2, ?3, ?4)",
                    params![
                        owed.pending.tombstone.conversation_id.to_string(),
                        owed.pending.tombstone.operation.key.as_str(),
                        crate::encode_versioned(&owed.pending, 1).map_err(invalid)?,
                        owed.recorded_at.get()
                    ],
                )
                .map_err(invalid)?;
        }
        let mut runs = graph.dynamic_memory.runs.iter().collect::<Vec<_>>();
        runs.sort_by_key(|entry| (entry.run.created_at, entry.run.id));
        for entry in runs {
            crate::memory::dynamic_memory_run_adapter::insert_restored_run_in(&transaction, entry)
                .map_err(invalid)?;
        }
        for record in &graph.dynamic_memory.cycle_reverts {
            crate::memory::memory_cycle_revert_adapter::insert_revert_record_in(
                &transaction,
                record,
            )
            .map_err(invalid)?;
        }
        for dismissal in &graph.memory.error_dismissals {
            crate::memory::memory_cycle_revert_adapter::insert_dismissal_in(
                &transaction,
                dismissal.space_id,
                dismissal.job_id,
                dismissal.dismissed_at,
            )
            .map_err(invalid)?;
        }
        let carries_log =
            graph.companion_effects.version >= lettuce_transfer::COMPANION_EFFECT_BACKUP_LOG_VERSION;
        if carries_log {
            crate::conversation::companion_log_transfer::insert_message_effects_in(
                &transaction,
                &graph.companion_effects.message_effects,
            )
            .map_err(invalid)?;
        } else {
            let mut live = std::collections::HashMap::new();
            for session in &companion.sessions {
                // An old backup keeps the relationship beside the session, private or shared.
                let stored = session
                    .private_relationships
                    .iter()
                    .flatten()
                    .chain(&companion.relationships)
                    .find(|value| {
                        value.character_id == session.owner.character_id
                            && value.persona_id == session.owner.persona_id
                    });
                // A session without a stored relationship stood at its companion's baseline.
                let relationship_state = match stored {
                    Some(value) => value.state.clone(),
                    None => {
                        match crate::conversation::state_adapter::soul_baseline_runtime_state_in(
                            &transaction,
                            session.owner.character_id,
                        ) {
                            Ok(baseline) => baseline.relationship_state,
                            Err(_) => continue,
                        }
                    }
                };
                live.insert(
                    session.owner.conversation_id,
                    (
                        session.owner,
                        lettuce_companions::CompanionRuntimeState {
                            emotional_state: session.emotional_state.clone(),
                            relationship_state,
                            active_signals: session.active_signals.clone(),
                            updated_at: session.state_updated_at,
                        },
                    ),
                );
            }
            crate::conversation::companion_log_transfer::rebuild_log_from_turn_effects_in(
                &transaction,
                &graph.companion_effects.effects,
                &live,
                &tombstoned.iter().map(|(_, message)| message.to_string()).collect(),
            )
            .map_err(invalid)?;
        }
        // Before v4 an effect had its own id; the log keys it by its assistant message.
        let effect_messages = graph
            .companion_effects
            .effects
            .iter()
            .map(|effect| (effect.id, effect.assistant_message_id))
            .collect::<BTreeMap<_, _>>();
        let mut rewinds = graph.companion_effects.rewinds.iter().collect::<Vec<_>>();
        rewinds.sort_by_key(|rewind| (rewind.applied_at, rewind.operation_id));
        for rewind in rewinds {
            if carries_log {
                crate::memory::dynamic_memory_rewind_adapter::insert_restored_rewind_in(
                    &transaction,
                    rewind,
                )
                .map_err(invalid)?;
                continue;
            }
            let messages = rewind
                .invalidated_effect_ids
                .iter()
                .map(|id| {
                    effect_messages
                        .get(id)
                        .copied()
                        .unwrap_or_else(|| lettuce_types::MessageId::from_uuid(id.as_uuid()))
                })
                .collect::<Vec<_>>();
            let rekeyed = rewind
                .rekeyed(
                    messages
                        .iter()
                        .map(|id| lettuce_types::CompanionEffectId::from_uuid(id.as_uuid()))
                        .collect(),
                )
                .map_err(invalid)?;
            crate::memory::dynamic_memory_rewind_adapter::insert_restored_rewind_in(
                &transaction,
                &rekeyed,
            )
            .map_err(invalid)?;
        }
        if companion.version < lettuce_transfer::COMPANION_STATE_BACKUP_CHAT_OWNED_VERSION {
            // An older backup shared Soul and memory across a companion's chats: each chat takes its share along.
            for session in &companion.sessions {
                crate::companion_chat_state_migration::adopt_shared_in(
                    &transaction,
                    session.owner.conversation_id,
                )
                .map_err(invalid)?;
            }
        }
        let mut group_checkpoints = BTreeMap::<
            (lettuce_types::ConversationId, lettuce_types::MessageId),
            Vec<lettuce_companions::GroupCompanionCheckpoint>,
        >::new();
        for checkpoint in &graph.group_companion.checkpoints {
            group_checkpoints
                .entry((checkpoint.conversation_id, checkpoint.message_id))
                .or_default()
                .push(checkpoint.to_checkpoint());
        }
        for ((conversation_id, message_id), checkpoints) in group_checkpoints {
            crate::conversation::group_companion_adapter::replace_message_checkpoints_in(
                &transaction,
                conversation_id,
                message_id,
                &checkpoints,
            )
            .map_err(invalid)?;
        }
        for application in &graph.group_companion.persona_applications {
            crate::conversation::group_companion_adapter::record_persona_application_in(
                &transaction,
                application.conversation_id,
                application.message_id,
                application.character_id,
                &application.persona_key,
                application.applied_at,
            )
            .map_err(invalid)?;
        }
        for run in &companion.growth_runs {
            crate::companion::growth_adapter::insert_restored_in(&transaction, run)
                .map_err(invalid)?;
        }
        for run in &companion.consolidation_runs {
            crate::memory::consolidation_adapter::insert_restored_in(&transaction, run)
                .map_err(invalid)?;
        }
        for run in &companion.soul_writer_runs {
            crate::companion::soul_writer_adapter::insert_restored_in(&transaction, run)
                .map_err(invalid)?;
        }
        let creation = &graph.creation;
        for workflow in &creation.workflows {
            crate::catalog::creation_adapter::insert_restored_workflow_in(&transaction, workflow)
                .map_err(invalid)?;
        }
        for entry in &creation.lorebook_entry_runs {
            crate::lorebook::lorebook_entry_run_adapter::insert_restored_in(
                &transaction,
                &entry.run,
                &entry.attempts,
            )
            .map_err(invalid)?;
        }
        for entry in &creation.lorebook_keyword_runs {
            crate::lorebook::lorebook_keyword_run_adapter::insert_restored_in(
                &transaction,
                &entry.run,
                &entry.attempts,
            )
            .map_err(invalid)?;
        }
        for project in &creation.staged_lorebook_projects {
            crate::lorebook::staged_lorebook_adapter::insert_pending_project_in(
                &transaction,
                project,
            )
            .map_err(|error| {
                tracing::warn!(%error, "restore provider backup graph failed");
                Error::InvalidData {
                    reason: "restore provider backup graph: a value could not be read or converted",
                }
            })?;
        }
        for run in &creation.staged_lorebooks {
            crate::lorebook::staged_lorebook_adapter::insert_restored_in(&transaction, run)
                .map_err(invalid)?;
        }
        for run in &creation.staged_lorebook_writer_runs {
            crate::lorebook::staged_lorebook_writer_adapter::insert_restored_in(&transaction, run)
                .map_err(invalid)?;
        }
        crate::legacy::legacy_import_backup_adapter::insert_restored_in(
            &transaction,
            &graph.legacy_imports,
            &self.legacy_media_proof_restore_allowed,
        )
        .map_err(invalid)?;
        crate::media::playground_history_adapter::insert_restored_in(
            &transaction,
            &graph.playground_history,
        )
        .map_err(invalid)?;
        for (conversation_id, message_id) in tombstoned {
            transaction
                .execute(
                    "UPDATE conversation_messages SET visibility = 'tombstoned' WHERE conversation_id = ?1 AND id = ?2",
                    params![conversation_id.to_string(), message_id.to_string()],
                )
                .map_err(invalid)?;
        }
        for history in &graph.conversation_history.conversations {
            let conversation_id = history.aggregate.conversation.id.to_string();
            for message in &history.messages {
                for revision_id in &message.historical_media_revision_ids {
                    transaction
                        .execute(
                            "UPDATE revision_media_refs SET state = 'historical' WHERE conversation_id = ?1 AND message_revision_id = ?2",
                            params![conversation_id, revision_id.to_string()],
                        )
                        .map_err(invalid)?;
                }
                for candidate_id in &message.historical_media_candidate_ids {
                    transaction
                        .execute(
                            "UPDATE candidate_media_refs SET state = 'historical' WHERE conversation_id = ?1 AND candidate_id = ?2",
                            params![conversation_id, candidate_id.to_string()],
                        )
                        .map_err(invalid)?;
                }
            }
        }
        let detached = graph.conversation_usage.events.iter().filter(|entry| entry.conversation_id.is_some_and(|id| !runtime.contains_key(&id))).collect::<Vec<_>>();
        if !detached.is_empty() {
            let trigger: String = transaction.query_row("SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = 'usage_events_require_attempt'", [], |row| row.get(0)).map_err(invalid)?;
            transaction.execute_batch("DROP TRIGGER usage_events_require_attempt").map_err(invalid)?;
            for entry in detached {
                let conversation_id = entry.conversation_id.ok_or(Error::InvalidData {
                    reason: "restore provider backup graph: a required value is missing",
                })?;
                crate::usage_adapter::insert_usage_event_in(&transaction, &conversation_id.to_string(), &entry.event).map_err(invalid)?;
            }
            transaction.execute_batch(&trigger).map_err(invalid)?;
        }
        for entry in &graph.conversation_usage.events {
            if let Some(basis) = &entry.cost_basis {
                transaction
                    .execute(
                        "INSERT INTO usage_costs (event_id, basis_json) VALUES (?1, ?2)",
                        params![
                            entry.event.id.to_string(),
                            crate::encode_versioned(basis, 1).map_err(invalid)?
                        ],
                    )
                    .map_err(invalid)?;
            }
        }
        transaction.commit().map_err(|error| match error {
            rusqlite::Error::SqliteFailure(failure, _)
                if failure.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Error::InvalidData {
                    reason: "restore provider backup graph: a value failed validation",
                }
            }
            _ => Error::Storage {
                reason: "restore provider backup graph: a stored value is not recognised",
            },
        })?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use lettuce_conversations::{
        ArtifactTransferError, ConversationArtifactTransferPort, TrustedArtifactDescriptor,
        TrustedArtifactSink,
    };
    use lettuce_transfer::{
        BackupConversationArtifact, ProviderBackupGraph, ProviderBackupRestoreWriter,
        ProviderBackupSource,
    };

    use crate::Database;

    struct CollectedArtifact(Vec<u8>);

    impl TrustedArtifactSink for CollectedArtifact {
        fn begin(&mut self, _: &TrustedArtifactDescriptor) -> Result<(), ArtifactTransferError> {
            Ok(())
        }

        fn chunk(&mut self, bytes: &[u8]) -> Result<(), ArtifactTransferError> {
            self.0.extend_from_slice(bytes);
            Ok(())
        }

        fn finish(&mut self) -> Result<(), ArtifactTransferError> {
            Ok(())
        }
    }

    /// Exports a database with its protected artifacts, restores it into an
    /// empty one and asserts the restored graph reads back equal.
    pub(crate) fn assert_backup_round_trip(database: &Database) -> ProviderBackupGraph {
        backup_round_trip(database, |_| {}).0
    }

    /// The round trip of `assert_backup_round_trip`, keeping the restored
    /// database; `adjust` edits the exported graph before it is validated again.
    pub(crate) fn backup_round_trip(
        database: &Database,
        adjust: impl FnOnce(&mut ProviderBackupGraph),
    ) -> (ProviderBackupGraph, Database) {
        let mut graph = database.read_provider_backup_graph().expect("export graph");
        adjust(&mut graph);
        lettuce_transfer::canonicalize_and_validate(&mut graph).expect("canonical graph");
        lettuce_transfer::settle_in_flight_generation(&mut graph);
        lettuce_transfer::canonicalize_and_validate(&mut graph).expect("settled graph");
        let artifacts = lettuce_transfer::provider_backup_artifact_requirements(&graph)
            .expect("artifact requirements")
            .into_iter()
            .map(|descriptor| {
                let mut sink = CollectedArtifact(Vec::new());
                match &descriptor {
                    TrustedArtifactDescriptor::Snapshot(reference) => {
                        database.export_snapshot(reference.artifact_id, &mut sink)
                    }
                    TrustedArtifactDescriptor::Replay(reference) => {
                        database.export_replay(reference.artifact_id, &mut sink)
                    }
                }
                .expect("export artifact");
                BackupConversationArtifact {
                    descriptor,
                    bytes: zeroize::Zeroizing::new(sink.0),
                }
            })
            .collect::<Vec<_>>();
        let restored = Database::open_in_memory().expect("restore target");
        restored
            .restore_provider_backup_graph(&graph, &artifacts)
            .expect("restore graph");
        let mut round_trip = restored
            .read_provider_backup_graph()
            .expect("read restored graph");
        lettuce_transfer::canonicalize_and_validate(&mut round_trip)
            .expect("canonical restored graph");
        assert_eq!(round_trip, graph);
        (graph, restored)
    }

    #[test]
    fn backup_carries_certificates_embedding_choice_and_app_usage_but_not_the_models_folder() {
        use lettuce_settings::{
            DeviceEmbeddingSettings, DeviceSettings, DeviceSettingsStore, EmbeddingModelVersion,
            TrustedCertificate,
        };
        use lettuce_usage::AppUsageRepository;

        let root = std::env::temp_dir().join(format!(
            "device-backup-{}",
            lettuce_types::OperationId::new()
        ));
        std::fs::create_dir_all(&root).expect("fixture root");
        let source_path = root.join("source.sqlite3");
        let source = Database::open(&source_path).expect("source database");
        let settings = DeviceSettings {
            trusted_certificates: vec![TrustedCertificate {
                id: uuid::Uuid::from_u128(7),
                name: "Home lab CA".into(),
                pem: "-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----".into(),
                imported_at: 3,
            }],
            embedding: DeviceEmbeddingSettings {
                model_version: Some(EmbeddingModelVersion::V4),
                max_tokens: Some(1024),
                keep_model_loaded: true,
            },
            onnx: lettuce_settings::DeviceOnnxSettings {
                thymos_keep_model_loaded: false,
                kokoro_keep_model_loaded: true,
            },
            llm_models_dir: Some("/data/models".into()),
            retained_model_roots: Default::default(),
            speech: lettuce_settings::DeviceSpeechSettings {
                dictation_model_id: Some("base.en".into()),
                dictation_provider_account_id: None,
            },
        };
        source
            .update_device_settings(&|current| current.clone_from(&settings))
            .expect("device settings");
        source
            .add_app_usage("2026-09-20", 1_000, lettuce_types::TimestampMillis::new(1))
            .expect("usage");
        let graph = assert_backup_round_trip(&source);
        assert_eq!(
            graph.device.trusted_certificates,
            settings.trusted_certificates
        );
        assert_eq!(graph.device.embedding, settings.embedding);
        assert_eq!(graph.device.onnx, settings.onnx);
        assert_eq!(graph.device.app_usage_days.len(), 1);

        let restored = Database::open(root.join("restored.sqlite3")).expect("restored database");
        restored
            .restore_provider_backup_graph(&graph, &[])
            .expect("restore graph");
        assert_eq!(
            restored
                .load_device_settings()
                .expect("restored settings")
                .llm_models_dir,
            None
        );
        assert_eq!(
            restored
                .load_device_settings()
                .expect("restored dictation choice")
                .speech,
            settings.speech
        );
        assert_eq!(restored.load_device_settings().expect("restored retention").onnx, settings.onnx);
        source
            .add_app_usage("2026-09-20", 500, lettuce_types::TimestampMillis::new(2))
            .expect("usage after the backup");
        source
            .add_app_usage("2026-09-21", 40, lettuce_types::TimestampMillis::new(3))
            .expect("another day");
        restored
            .carry_device_local_state_from(&source_path)
            .expect("carry device-local state");
        assert_eq!(
            restored.load_device_settings().expect("carried settings"),
            settings
        );
        assert_eq!(
            restored
                .app_usage_days()
                .expect("usage days")
                .into_iter()
                .map(|day| (day.day, day.active_ms))
                .collect::<Vec<_>>(),
            vec![
                ("2026-09-20".to_owned(), 1_500),
                ("2026-09-21".to_owned(), 40)
            ]
        );
        drop((source, restored));
        std::fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn backup_round_trips_more_personas_than_the_old_authored_root_cap() {
        let database = Database::open_in_memory().expect("database");
        {
            let mut connection = database.connection().expect("database lock");
            let transaction = connection.transaction().expect("transaction");
            for _ in 0..4_097 {
                transaction
                    .execute(
                        "INSERT INTO personas (id,status,title,normalized_title,nickname,normalized_nickname,description,design_description,avatar_crop_json,image_recommendation_json,revision,created_at,updated_at) VALUES (?1,'active','Reader','reader',NULL,NULL,'Reads',NULL,NULL,NULL,1,1,1)",
                        [lettuce_types::PersonaId::new().to_string()],
                    )
                    .expect("persona fixture");
            }
            transaction.commit().expect("commit personas");
        }
        let graph = assert_backup_round_trip(&database);
        assert_eq!(graph.authored.personas.len(), 4_097);
    }

    #[test]
    fn perspective_spaces_and_group_companion_rows_round_trip_through_a_backup() {
        use lettuce_characters::{
            Character, CharacterDefaults, CharacterMedia, CharacterPresentationV1, CharacterProfile,
            CharacterProvenance, CharacterRepository,
        };
        use lettuce_companions::{
            CompanionEmotionDelta, CompanionSignalChanges, GroupCompanionCheckpoint,
            GroupCompanionEffect, GroupCompanionEffectReason, GroupCompanionMessageSource,
            GroupCompanionRepository,
        };
        use lettuce_conversations::{
            ArtifactCodec, ArtifactRetention, CharacterLaunchSnapshot, ConversationCreator,
            ConversationKind, ConversationParticipantDraft, DirectConversationDetails,
            InitialTimelineDraft, ParticipantRole, ParticipantSource, PreparedConversationLaunch,
            ProtectedArtifactBytes, ProtectedSnapshotRef, SnapshotArtifactDraft, SnapshotSelection,
            SnapshotSource,
        };
        use lettuce_types::{
            CharacterId, ContentHash, ConversationId, MessageId, MessageRevisionId, Revision,
            SnapshotArtifactId, TimestampMillis,
        };
        use rusqlite::{TransactionBehavior, params};

        let database = Database::open_in_memory().expect("database");
        let character_id = CharacterId::new();
        CharacterRepository::create(
            &database,
            lettuce_characters::CreateCharacterPlan {
                character: Character::new(
                    character_id,
                    CharacterProfile {
                        name: "Group member".into(),
                        nickname: None,
                        description: Some("A member".into()),
                        definition: None,
                        design_description: None,
                        scenario: None,
                    },
                    CharacterProvenance::default(),
                    CharacterDefaults::default(),
                    CharacterPresentationV1::default(),
                    None,
                    CharacterMedia::default(),
                    TimestampMillis::new(2),
                )
                .expect("character"),
                scenes: Vec::new(),
                variants: Vec::new(),
                starters: Vec::new(),
            },
        )
        .expect("store character");
        let bytes =
            ProtectedArtifactBytes::new(b"group companion backup launch".to_vec()).expect("bytes");
        let reference = ProtectedSnapshotRef {
            source: SnapshotSource::Character(character_id),
            source_revision: Revision::INITIAL,
            artifact_id: SnapshotArtifactId::new(),
            digest: bytes.digest(),
            schema_version: 1,
            byte_size: u64::try_from(bytes.len()).expect("byte size"),
        };
        let plan = lettuce_conversations::CreateConversationPlan {
            current_settings: None,
            conversation_id: ConversationId::new(),
            title: "Group companion backup".into(),
            kind: ConversationKind::Direct(DirectConversationDetails {
                format_version: 1,
                character: CharacterLaunchSnapshot {
                    snapshot_ref: reference.clone(),
                    source_id: character_id,
                    source_revision: Revision::INITIAL,
                    name: "Group member".into(),
                    nickname: None,
                },
                persona: SnapshotSelection::Disabled,
                scene: SnapshotSelection::Disabled,
                starter: SnapshotSelection::Disabled,
                prompt: SnapshotSelection::Disabled,
                lorebooks: SnapshotSelection::Explicit(Vec::new()),
                model: SnapshotSelection::Disabled,
                memory: SnapshotSelection::Disabled,
                voice: SnapshotSelection::Disabled,
            }),
            participants: vec![
                ConversationParticipantDraft {
                    id: lettuce_types::ConversationParticipantId::new(),
                    role: ParticipantRole::User,
                    ordinal: 0,
                    source: ParticipantSource::User,
                    enabled: true,
                    muted: false,
                    display_name: "User".into(),
                    authored_description: None,
                    model_selection: SnapshotSelection::Disabled,
                },
                ConversationParticipantDraft {
                    id: lettuce_types::ConversationParticipantId::new(),
                    role: ParticipantRole::Character,
                    ordinal: 1,
                    source: ParticipantSource::Character(character_id),
                    enabled: true,
                    muted: false,
                    display_name: "Group member".into(),
                    authored_description: None,
                    model_selection: SnapshotSelection::Disabled,
                },
            ],
            initial_timeline: InitialTimelineDraft {
                format_version: 1,
                entries: Vec::new(),
            },
            operation: lettuce_conversations::OperationToken {
                key: lettuce_jobs::IdempotencyKey::new("group-companion-backup-create")
                    .expect("operation key"),
                request_digest: ContentHash::parse(
                    blake3::hash(b"group companion backup create")
                        .to_hex()
                        .to_string(),
                )
                .expect("request digest"),
            },
        };
        let launch = PreparedConversationLaunch::new(
            plan,
            vec![SnapshotArtifactDraft {
                source: reference.source,
                source_revision: reference.source_revision,
                artifact_id: reference.artifact_id,
                digest: reference.digest,
                schema_version: reference.schema_version,
                byte_size: reference.byte_size,
                codec: ArtifactCodec::Json,
                retention: ArtifactRetention::Conversation,
                bytes,
            }],
        )
        .expect("prepared launch");
        let commit =
            ConversationCreator::create(&database, launch, TimestampMillis::new(1)).expect("create");
        let conversation_id = commit.value.conversation.id;
        let branch_id = commit.value.conversation.active_branch_id;
        let user_participant = commit
            .value
            .conversation
            .participants
            .iter()
            .find(|participant| participant.role == ParticipantRole::User)
            .expect("user participant")
            .id;
        let message_id = MessageId::new();
        let revision_id = MessageRevisionId::new();
        let checkpoint = GroupCompanionCheckpoint {
            message_id,
            character_id,
            source: GroupCompanionMessageSource {
                revision_id: Some(revision_id),
                candidate_id: None,
            },
            emotional_state: lettuce_companions::EmotionalState {
                felt: lettuce_companions::EmotionVector::default(),
                expressed: lettuce_companions::EmotionVector::default(),
                blocked: lettuce_companions::EmotionVector::default(),
                momentum: lettuce_companions::EmotionVector::default(),
                active_drivers: Vec::new(),
                confidence: 0.5,
                updated_at: TimestampMillis::new(10),
            },
            member_relationships: Vec::new(),
            effects: vec![GroupCompanionEffect {
                reason: GroupCompanionEffectReason::Witnessed,
                social_event: None,
                emotion_delta: CompanionEmotionDelta::default(),
                relationship_change: None,
                signal_changes: CompanionSignalChanges::default(),
                by_user: false,
            }],
            created_at: TimestampMillis::new(10),
        };
        let perspective_space = lettuce_types::MemorySpaceId::new();
        let perspective_item = lettuce_types::MemoryId::new();
        {
            let mut connection = database.connection().expect("database lock");
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("transaction");
            transaction
                .execute(
                    "INSERT INTO conversation_messages (
                       conversation_id, id, branch_id, author_participant_id, role,
                       timeline_ordinal, logical_time, effective_time, visibility, pinned,
                       scene_edited, active_revision_id, revision, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, 'user', 1, 1, 1, 'visible', 0, 0, ?5, 1, 1, 1)",
                    params![
                        conversation_id.to_string(),
                        message_id.to_string(),
                        branch_id.to_string(),
                        user_participant.to_string(),
                        revision_id.to_string()
                    ],
                )
                .expect("message");
            transaction
                .execute(
                    "INSERT INTO conversation_message_revisions (
                       conversation_id, id, message_id, branch_id, sequence, parts_json,
                       authored_at
                     ) VALUES (?1, ?2, ?3, ?4, 1,
                               '{\"format_version\":1,\"value\":[]}', 1)",
                    params![
                        conversation_id.to_string(),
                        revision_id.to_string(),
                        message_id.to_string(),
                        branch_id.to_string()
                    ],
                )
                .expect("revision");
            crate::conversation::group_companion_adapter::replace_message_checkpoints_in(
                &transaction,
                conversation_id,
                message_id,
                std::slice::from_ref(&checkpoint),
            )
            .expect("checkpoints");
            crate::conversation::group_companion_adapter::record_persona_application_in(
                &transaction,
                conversation_id,
                message_id,
                character_id,
                "__default__",
                TimestampMillis::new(20),
            )
            .expect("persona application");
            crate::memory::memory_adapter::insert_perspective_space_in(
                &transaction,
                conversation_id,
                branch_id,
                character_id,
                &lettuce_memory::MemorySpaceSnapshot {
                    id: perspective_space,
                    revision: Revision::INITIAL,
                    items: vec![lettuce_memory::MemoryItem {
                        id: perspective_item,
                        short_id: lettuce_memory::MemoryShortId::derived(perspective_item),
                        text: "perspective memory".into(),
                        origin: lettuce_memory::MemoryOrigin::Model,
                        category: Some(lettuce_memory::MemoryCategory::Other),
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
                        importance: lettuce_memory::Score::FULL,
                        persistence_importance: lettuce_memory::Score::FULL,
                        prompt_importance: lettuce_memory::Score::FULL,
                        volatility: lettuce_memory::Score::LEGACY_VOLATILITY,
                        access_count: 0,
                        created_at: TimestampMillis::new(1),
                        last_accessed_at: TimestampMillis::new(1),
                    }],
                },
            )
            .expect("perspective space");
            transaction.commit().expect("commit");
        }
        let (graph, restored) = backup_round_trip(&database, |_| {});
        assert_eq!(graph.group_companion.checkpoints.len(), 1);
        assert_eq!(graph.group_companion.checkpoints[0].effects.len(), 1);
        assert_eq!(graph.group_companion.persona_applications.len(), 1);
        assert!(graph.memory.spaces.iter().any(|space| {
            space.perspective_character_id == Some(character_id)
                && space
                    .snapshot
                    .items
                    .iter()
                    .any(|item| item.id == perspective_item)
        }));
        assert_eq!(
            restored
                .checkpoints_for_message(conversation_id, message_id)
                .expect("restored checkpoints"),
            vec![checkpoint]
        );
        assert_eq!(
            restored
                .recorded_persona_applications(conversation_id, &[message_id], None)
                .expect("restored persona applications"),
            vec![(message_id, character_id)]
        );
        let connection = restored.connection().expect("restored connection");
        let restored_item: String = connection
            .query_row(
                "SELECT item.text FROM group_companion_memory_spaces binding
                   JOIN memory_items item ON item.space_id = binding.space_id
                  WHERE binding.conversation_id = ?1 AND binding.branch_id = ?2
                    AND binding.character_id = ?3 AND item.id = ?4",
                params![
                    conversation_id.to_string(),
                    branch_id.to_string(),
                    character_id.to_string(),
                    perspective_item.to_string()
                ],
                |row| row.get(0),
            )
            .expect("restored perspective item");
        assert_eq!(restored_item, "perspective memory");
    }
}
