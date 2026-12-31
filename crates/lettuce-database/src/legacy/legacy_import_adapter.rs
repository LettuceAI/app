use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

use lettuce_characters::{
    Crop, ImageRecommendation, LifecycleStatus, Persona, PersonaMedia, PersonaMediaLink,
    PersonaMediaSlot, Scene, SceneAssetLink, SceneAssetSlot, SceneOwner, SceneVariant, Selection,
};
use lettuce_context::{
    LifecycleStatus as PromptLifecycleStatus, LorebookBinding, PromptBehaviorVersion,
    PromptDocument, PromptEntry, PromptProvenance,
};
use lettuce_models::{ModelProfile, ProviderAccount, SecretHeader};
use lettuce_settings::{HeaderName, SecretOwnerId, SecretRef};
use lettuce_speech::{AsrCorrectionRule, AsrIgnoredSuggestion, AsrVocabularyTerm, AsrVoiceExample};
use lettuce_transfer::{
    LegacyAsrMaterializationRequest, LegacyAsrReceipt, LegacyImportAdmission,
    LegacyImportAdmissionRequest, LegacyImportAssignment, LegacyImportExecutionRequest,
    LegacyImportMediaCompletion, LegacyImportMediaCompletionRequest, LegacyImportMediaSource,
    LegacyImportProviderSecretSource, LegacyImportReceipt, LegacyImportRepository,
    LegacyImportRepositoryError, LegacyImportRunStatus, LegacyImportSecretCompletion,
    LegacyImportSecretCompletionRequest, LegacyImportSources, LegacyMediaUse,
    LegacyPendingProviderSecret, LegacyProviderModelMaterializationRequest,
    LegacyProviderModelReceipt,
};
use lettuce_transfer::{
    LegacyCharacterMaterializationRequest, LegacyImportStage, LegacyImportStageReceipt,
    LegacyMediaPlan,
};
use lettuce_types::{
    AsrCorrectionId, AsrIgnoredSuggestionId, AsrVocabularyTermId, AsrVoiceExampleId, AssetId,
    ContentHash, LegacyImportRunId, LorebookEntryId, LorebookId, ModelProfileId, PersonaId,
    PromptDocumentId, PromptEntryId, ProviderAccountId, Revision, SceneAssetLinkId,
    TimestampMillis,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use crate::Database;

const MAX_MEDIA_PATH_BYTES: usize = 1_024;

impl Database {
    /// Keeps legacy rows verbatim in the provenance of `run_id`. Recording the
    /// same rows again is a no-op; a different row under a recorded key is a
    /// conflict.
    pub fn record_legacy_preserved_rows(
        &self,
        run_id: LegacyImportRunId,
        rows: &[lettuce_transfer::LegacyPreservedRow],
    ) -> Result<(), LegacyImportRepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        for row in rows {
            transaction
                .execute(
                    "INSERT INTO legacy_import_preserved_rows (run_id, source_table, source_key, row_json) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(run_id, source_table, source_key) DO NOTHING",
                    params![run_id.to_string(), row.source_table, row.source_key, row.row_json],
                )
                .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
            let stored: String = transaction
                .query_row(
                    "SELECT row_json FROM legacy_import_preserved_rows WHERE run_id = ?1 AND source_table = ?2 AND source_key = ?3",
                    params![run_id.to_string(), row.source_table, row.source_key],
                    |value| value.get(0),
                )
                .map_err(|_| LegacyImportRepositoryError::Storage)?;
            if stored != row.row_json {
                return Err(LegacyImportRepositoryError::Conflict);
            }
        }
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)
    }
}

impl Database {
    /// Writes each legacy concurrent message edit as a fork of its imported
    /// conversation for the user to choose; repeating it writes nothing new.
    /// A fork that cannot be written is rolled back on its own and counted
    /// as failed; its legacy row stays in the run's provenance.
    pub fn fork_legacy_message_conflicts(
        &self,
        conflicts: &[lettuce_transfer::LegacyMessageConflict],
    ) -> Result<LegacyMessageForks, LegacyImportRepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let mut forks = LegacyMessageForks::default();
        for conflict in conflicts {
            transaction
                .execute_batch("SAVEPOINT legacy_message_fork")
                .map_err(|_| LegacyImportRepositoryError::Storage)?;
            match crate::sync::conversation_sync_adapter::fork_losing_message_version(
                &transaction,
                conflict.message_id,
                &conflict.conflict_key,
                &conflict.content,
                conflict.detected_at,
            ) {
                Ok(written) => {
                    forks.written += usize::from(written);
                    transaction
                        .execute_batch("RELEASE legacy_message_fork")
                        .map_err(|_| LegacyImportRepositoryError::Storage)?;
                }
                Err(_) => {
                    forks.failed += 1;
                    transaction
                        .execute_batch(
                            "ROLLBACK TO legacy_message_fork; RELEASE legacy_message_fork",
                        )
                        .map_err(|_| LegacyImportRepositoryError::Storage)?;
                }
            }
        }
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        Ok(forks)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LegacyMessageForks {
    pub written: usize,
    pub failed: usize,
}

impl LegacyImportRepository for Database {
    fn admit(
        &self,
        mut request: LegacyImportAdmissionRequest,
    ) -> Result<LegacyImportAdmission, LegacyImportRepositoryError> {
        normalize_sources(&mut request.sources)?;
        request.skips.sort();
        if request
            .skips
            .windows(2)
            .any(|pair| pair[0].kind == pair[1].kind && pair[0].source_key == pair[1].source_key)
            || request
                .skips
                .iter()
                .any(|skip| skip.source_key.trim().is_empty())
        {
            return Err(LegacyImportRepositoryError::InvalidInput);
        }
        if request.source_schema_version == 0 {
            return Err(LegacyImportRepositoryError::InvalidInput);
        }
        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        if let Some(mut existing) = load_admission(&transaction, request.run_id)? {
            if existing.source_schema_version != request.source_schema_version
                || existing.inventory_fingerprint != request.inventory_fingerprint
                || existing.plan_fingerprint != request.plan_fingerprint
                || existing.source_fingerprint != request.source_fingerprint
                || assignment_sources(&existing.assignments) != request.sources
                || existing.skips != request.skips
            {
                return Err(LegacyImportRepositoryError::Conflict);
            }
            existing.replayed = true;
            transaction
                .commit()
                .map_err(|_| LegacyImportRepositoryError::Storage)?;
            return Ok(existing);
        }
        if let Some(source_fingerprint) = &request.source_fingerprint {
            let imported = transaction
                .query_row(
                    "SELECT id FROM legacy_import_runs WHERE source_fingerprint=?1 AND status<>'failed' LIMIT 1",
                    [source_fingerprint.as_str()],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(|_| LegacyImportRepositoryError::Storage)?;
            if let Some(imported) = imported {
                let run_id = imported
                    .parse::<LegacyImportRunId>()
                    .map_err(|_| LegacyImportRepositoryError::Storage)?;
                let mut existing = load_admission(&transaction, run_id)?
                    .ok_or(LegacyImportRepositoryError::Storage)?;
                if existing.inventory_fingerprint != request.inventory_fingerprint
                    || existing.plan_fingerprint != request.plan_fingerprint
                {
                    return Err(LegacyImportRepositoryError::Conflict);
                }
                existing.replayed = true;
                transaction
                    .commit()
                    .map_err(|_| LegacyImportRepositoryError::Storage)?;
                return Ok(existing);
            }
        }

        transaction
            .execute(
                "INSERT INTO legacy_import_runs (id,source_schema_version,inventory_fingerprint,plan_fingerprint,source_fingerprint,status,admitted_at,updated_at) VALUES (?1,?2,?3,?4,?5,'admitting',?6,?6)",
                params![
                    request.run_id.to_string(),
                    request.source_schema_version,
                    request.inventory_fingerprint.as_str(),
                    request.plan_fingerprint.as_str(),
                    request.source_fingerprint.as_ref().map(ContentHash::as_str),
                    request.admitted_at.get(),
                ],
            )
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        insert_assignments(&transaction, request.run_id, &request.sources)?;
        for skip in &request.skips {
            transaction
                .execute(
                    "INSERT INTO legacy_import_skips (run_id,source_kind,source_key,reason) VALUES (?1,?2,?3,?4)",
                    params![
                        request.run_id.to_string(),
                        skip_kind_name(skip.kind),
                        skip.source_key,
                        skip_reason_name(skip.reason),
                    ],
                )
                .map_err(|_| LegacyImportRepositoryError::Storage)?;
        }
        transaction
            .execute(
                "UPDATE legacy_import_runs SET status='admitted' WHERE id=?1 AND status='admitting'",
                [request.run_id.to_string()],
            )
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let admission = load_admission(&transaction, request.run_id)?
            .ok_or(LegacyImportRepositoryError::Storage)?;
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        Ok(admission)
    }

    fn complete_media(
        &self,
        request: LegacyImportMediaCompletionRequest,
    ) -> Result<LegacyImportMediaCompletion, LegacyImportRepositoryError> {
        if !valid_media_path(&request.relative_path) {
            return Err(LegacyImportRepositoryError::InvalidInput);
        }
        let byte_len = i64::try_from(request.byte_len)
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        if let Some(mut existing) =
            load_media_completion(&transaction, request.run_id, &request.relative_path)?
        {
            if existing.destination_asset_id != request.destination_asset_id
                || existing.blob_id != request.blob_id
                || existing.byte_len != request.byte_len
                || existing.content_hash != request.content_hash
            {
                return Err(LegacyImportRepositoryError::Conflict);
            }
            existing.replayed = true;
            transaction
                .commit()
                .map_err(|_| LegacyImportRepositoryError::Storage)?;
            return Ok(existing);
        }
        transaction
            .execute(
                "INSERT INTO legacy_import_media_completions (run_id,relative_path,destination_asset_id,blob_id,byte_len,content_hash,completed_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![
                    request.run_id.to_string(),
                    request.relative_path,
                    request.destination_asset_id.to_string(),
                    request.blob_id.to_string(),
                    byte_len,
                    request.content_hash.as_str(),
                    request.completed_at.get(),
                ],
            )
            .map_err(map_completion_insert_error)?;
        transaction
            .execute(
                "UPDATE legacy_import_runs SET status='importing',updated_at=?2 WHERE id=?1 AND status='admitted'",
                params![request.run_id.to_string(), request.completed_at.get()],
            )
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let completion =
            load_media_completion(&transaction, request.run_id, &request.relative_path)?
                .ok_or(LegacyImportRepositoryError::Storage)?;
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        Ok(completion)
    }

    fn get_media_completion(
        &self,
        run_id: LegacyImportRunId,
        relative_path: &str,
    ) -> Result<Option<LegacyImportMediaCompletion>, LegacyImportRepositoryError> {
        if !valid_media_path(relative_path) {
            return Err(LegacyImportRepositoryError::InvalidInput);
        }
        let connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        load_media_completion(&connection, run_id, relative_path)
    }

    fn get_secret_completion(
        &self,
        run_id: LegacyImportRunId,
        source: &LegacyImportProviderSecretSource,
    ) -> Result<Option<LegacyImportSecretCompletion>, LegacyImportRepositoryError> {
        let connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        load_secret_completion(&connection, run_id, source)
    }

    fn complete_secret(
        &self,
        request: LegacyImportSecretCompletionRequest,
    ) -> Result<LegacyImportSecretCompletion, LegacyImportRepositoryError> {
        if request.generation == 0 {
            return Err(LegacyImportRepositoryError::InvalidInput);
        }
        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        if let Some(mut existing) =
            load_secret_completion(&transaction, request.run_id, &request.source)?
        {
            if existing.destination_ref != request.destination_ref
                || existing.generation != request.generation
            {
                return Err(LegacyImportRepositoryError::Conflict);
            }
            existing.replayed = true;
            transaction
                .commit()
                .map_err(|_| LegacyImportRepositoryError::Storage)?;
            return Ok(existing);
        }
        let (source_kind, source_detail) = secret_source_parts(&request.source);
        transaction
            .execute(
                "INSERT INTO legacy_import_secret_completions (run_id,source_kind,source_key,source_detail,destination_ref,generation,completed_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![
                    request.run_id.to_string(),
                    source_kind,
                    request.source.provider_account_id.to_string(),
                    source_detail,
                    request.destination_ref.to_string(),
                    i64::try_from(request.generation)
                        .map_err(|_| LegacyImportRepositoryError::InvalidInput)?,
                    request.completed_at.get(),
                ],
            )
            .map_err(|_| LegacyImportRepositoryError::Conflict)?;
        let completion = load_secret_completion(&transaction, request.run_id, &request.source)?
            .ok_or(LegacyImportRepositoryError::Storage)?;
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        Ok(completion)
    }

    fn materialize(
        &self,
        request: LegacyImportExecutionRequest,
    ) -> Result<LegacyImportReceipt, LegacyImportRepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let admission = load_admission(&transaction, request.run_id)?
            .ok_or(LegacyImportRepositoryError::Conflict)?;
        if admission.plan_fingerprint != request.plan_fingerprint {
            return Err(LegacyImportRepositoryError::Conflict);
        }
        let assignments = AssignmentMaps::from_admission(&admission)?;
        validate_graph_sources(&request, &assignments)?;
        if let Some(mut receipt) = load_receipt(&transaction, request.run_id)? {
            let expected_status =
                if load_provider_model_receipt(&transaction, request.run_id)?.is_some() {
                    LegacyImportRunStatus::Partial
                } else {
                    LegacyImportRunStatus::Importing
                };
            if admission.status != expected_status {
                return Err(LegacyImportRepositoryError::Storage);
            }
            receipt.replayed = true;
            transaction
                .commit()
                .map_err(|_| LegacyImportRepositoryError::Storage)?;
            return Ok(receipt);
        }
        if !matches!(
            admission.status,
            LegacyImportRunStatus::Admitted | LegacyImportRunStatus::Importing
        ) {
            return Err(LegacyImportRepositoryError::Conflict);
        }
        let media_by_use = completed_media_by_use(&transaction, &request, &assignments)?;
        transaction
            .execute(
                "UPDATE legacy_import_runs SET status='importing',updated_at=?2 WHERE id=?1 AND status='admitted'",
                params![request.run_id.to_string(), request.completed_at.get()],
            )
            .map_err(|_| LegacyImportRepositoryError::Storage)?;

        for candidate in &request.lorebooks.lorebooks {
            let destination_id = *assignments
                .lorebooks
                .get(&candidate.id)
                .ok_or(LegacyImportRepositoryError::Conflict)?;
            let icon_asset_id = candidate
                .avatar
                .as_ref()
                .map(|_| LegacyMediaUse::LorebookAvatar {
                    lorebook_id: candidate.id,
                })
                .map(|media_use| {
                    media_by_use
                        .get(&media_use)
                        .copied()
                        .ok_or(LegacyImportRepositoryError::Conflict)
                })
                .transpose()?;
            let details = lettuce_transfer::lorebook_details_from_candidate(
                candidate,
                destination_id,
                icon_asset_id,
                |entry| assignments.entries.get(&entry).copied(),
            )
            .map_err(|error| match error {
                lettuce_transfer::CharacterPlanError::MissingReference => {
                    LegacyImportRepositoryError::Conflict
                }
                lettuce_transfer::CharacterPlanError::InvalidInput { .. } => {
                    LegacyImportRepositoryError::InvalidInput
                }
            })?;
            crate::lorebook::lorebook_adapter::insert_lorebook_details(&transaction, &details)
                .map_err(|_| LegacyImportRepositoryError::Conflict)?;
        }

        for candidate in &request.personas.personas {
            let destination_id = *assignments
                .personas
                .get(&candidate.id)
                .ok_or(LegacyImportRepositoryError::Conflict)?;
            let mut links = Vec::new();
            if candidate.avatar.is_some() {
                links.push(PersonaMediaLink {
                    asset_id: *media_by_use
                        .get(&LegacyMediaUse::PersonaAvatar {
                            persona_id: candidate.id,
                        })
                        .ok_or(LegacyImportRepositoryError::Conflict)?,
                    slot: PersonaMediaSlot::Avatar,
                    ordinal: 0,
                });
            }
            for (ordinal, _) in candidate.design_references.iter().enumerate() {
                let ordinal = u32::try_from(ordinal)
                    .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
                links.push(PersonaMediaLink {
                    asset_id: *media_by_use
                        .get(&LegacyMediaUse::PersonaDesignReference {
                            persona_id: candidate.id,
                            ordinal,
                        })
                        .ok_or(LegacyImportRepositoryError::Conflict)?,
                    slot: PersonaMediaSlot::DesignReference,
                    ordinal,
                });
            }
            let persona = Persona {
                id: destination_id,
                status: LifecycleStatus::Active,
                title: candidate.title.clone(),
                description: candidate.description.clone(),
                intro: None,
                nickname: candidate.nickname.clone(),
                design_description: candidate.design_description.clone(),
                avatar_crop: candidate
                    .avatar_crop
                    .map(|crop| Crop::new(crop.x as f32, crop.y as f32, crop.scale as f32))
                    .transpose()
                    .map_err(|_| LegacyImportRepositoryError::InvalidInput)?,
                image_recommendation: candidate.image_recommendation.as_ref().map(|value| {
                    ImageRecommendation {
                        artifact_id: None,
                        unresolved_legacy_name: Some(value.model_name.clone()),
                        strength: value.strength as f32,
                    }
                }),
                media: PersonaMedia { links },
                revision: Revision::INITIAL,
                created_at: candidate.created_at,
                updated_at: candidate.updated_at,
            };
            crate::catalog::persona_adapter::insert_persona(&transaction, persona)
                .map_err(|_| LegacyImportRepositoryError::Conflict)?;
            insert_persona_bindings(
                &transaction,
                destination_id,
                candidate,
                &assignments.lorebooks,
            )?;
        }

        if let Some(legacy_default_id) = request.personas.default_persona_id {
            let destination_id = assignments
                .personas
                .get(&legacy_default_id)
                .ok_or(LegacyImportRepositoryError::Conflict)?;
            transaction
                .execute(
                    "UPDATE persona_defaults SET default_persona_id=?1,revision=revision+1,updated_at=?2 WHERE id=1 AND default_persona_id IS NULL",
                    params![destination_id.to_string(), request.completed_at.get()],
                )
                .map_err(|_| LegacyImportRepositoryError::Storage)?;
        }

        let persona_count = i64::try_from(request.personas.personas.len())
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        let lorebook_count = i64::try_from(request.lorebooks.lorebooks.len())
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        let lorebook_entry_count = request
            .lorebooks
            .lorebooks
            .iter()
            .try_fold(0_i64, |total, book| {
                i64::try_from(book.entries.len())
                    .ok()
                    .and_then(|count| total.checked_add(count))
            })
            .ok_or(LegacyImportRepositoryError::InvalidInput)?;
        transaction
            .execute(
                "INSERT INTO legacy_import_results (run_id,plan_fingerprint,persona_count,lorebook_count,lorebook_entry_count,completed_at) VALUES (?1,?2,?3,?4,?5,?6)",
                params![request.run_id.to_string(), request.plan_fingerprint.as_str(), persona_count, lorebook_count, lorebook_entry_count, request.completed_at.get()],
            )
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let receipt = load_receipt(&transaction, request.run_id)?
            .ok_or(LegacyImportRepositoryError::Storage)?;
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        Ok(receipt)
    }

    fn materialize_asr(
        &self,
        request: LegacyAsrMaterializationRequest,
    ) -> Result<LegacyAsrReceipt, LegacyImportRepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let admission = load_admission(&transaction, request.run_id)?
            .ok_or(LegacyImportRepositoryError::Conflict)?;
        if admission.plan_fingerprint != request.plan_fingerprint {
            return Err(LegacyImportRepositoryError::Conflict);
        }
        let assignments = AssignmentMaps::from_admission(&admission)?;
        validate_asr_sources(&request, &assignments)?;
        if let Some(mut receipt) = load_asr_receipt(&transaction, request.run_id)? {
            receipt.replayed = true;
            transaction
                .commit()
                .map_err(|_| LegacyImportRepositoryError::Storage)?;
            return Ok(receipt);
        }
        if !matches!(
            admission.status,
            LegacyImportRunStatus::Admitted
                | LegacyImportRunStatus::Importing
                | LegacyImportRunStatus::Completed
                | LegacyImportRunStatus::Partial
        ) {
            return Err(LegacyImportRepositoryError::Conflict);
        }
        let audio_assets = completed_asr_audio(&transaction, &request, &assignments)?;

        for candidate in &request.asr.vocabulary {
            let created_at = legacy_timestamp(&transaction, &candidate.created_at)?;
            let term = AsrVocabularyTerm {
                id: *assignments
                    .asr_vocabulary
                    .get(&candidate.source_id)
                    .ok_or(LegacyImportRepositoryError::Conflict)?,
                term: candidate.term.clone(),
                normalized_term: candidate.normalized_term.clone(),
                language: candidate.language.clone(),
                category: candidate.category.clone(),
                scope: candidate.scope.clone(),
                priority: candidate.priority,
                use_count: candidate.use_count,
                created_at,
                updated_at: legacy_timestamp(&transaction, &candidate.updated_at)?.max(created_at),
            };
            term.validate()
                .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
            transaction
                .execute(
                    "INSERT INTO asr_vocabulary_terms (id,term,normalized_term,language,category,scope,priority,use_count,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                    params![term.id.to_string(), term.term, term.normalized_term, term.language, term.category, term.scope, term.priority, to_i64(term.use_count)?, term.created_at.get(), term.updated_at.get()],
                )
                .map_err(|_| LegacyImportRepositoryError::Conflict)?;
        }

        for candidate in &request.asr.corrections {
            let created_at = legacy_timestamp(&transaction, &candidate.created_at)?;
            let updated_at = legacy_timestamp(&transaction, &candidate.updated_at)?.max(created_at);
            let correction = AsrCorrectionRule {
                id: *assignments
                    .asr_corrections
                    .get(&candidate.source_id)
                    .ok_or(LegacyImportRepositoryError::Conflict)?,
                wrong: candidate.wrong.clone(),
                normalized_wrong: candidate.normalized_wrong.clone(),
                correct: candidate.correct.clone(),
                normalized_correct: candidate.normalized_correct.clone(),
                language: candidate.language.clone(),
                scope: candidate.scope.clone(),
                confidence: candidate.confidence,
                use_count: candidate.use_count,
                accepted_count: candidate.accepted_count,
                rejected_count: candidate.rejected_count,
                seen_count: candidate.seen_count,
                last_seen_at: candidate
                    .last_seen_at
                    .as_deref()
                    .map(|value| legacy_timestamp(&transaction, value))
                    .transpose()?
                    .map(|value| value.min(updated_at)),
                user_approved: candidate.user_approved,
                created_at,
                updated_at,
            };
            correction
                .validate()
                .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
            transaction
                .execute(
                    "INSERT INTO asr_corrections (id,wrong,normalized_wrong,correct,normalized_correct,language,scope,confidence,use_count,accepted_count,rejected_count,seen_count,last_seen_at,user_approved,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
                    params![correction.id.to_string(), correction.wrong, correction.normalized_wrong, correction.correct, correction.normalized_correct, correction.language, correction.scope, correction.confidence, to_i64(correction.use_count)?, to_i64(correction.accepted_count)?, to_i64(correction.rejected_count)?, to_i64(correction.seen_count)?, correction.last_seen_at.map(TimestampMillis::get), correction.user_approved, correction.created_at.get(), correction.updated_at.get()],
                )
                .map_err(|_| LegacyImportRepositoryError::Conflict)?;
        }

        for candidate in &request.asr.ignored_suggestions {
            let created_at = legacy_timestamp(&transaction, &candidate.created_at)?;
            let updated_at = legacy_timestamp(&transaction, &candidate.updated_at)?.max(created_at);
            let ignored = AsrIgnoredSuggestion {
                id: *assignments
                    .asr_ignored
                    .get(&candidate.source_id)
                    .ok_or(LegacyImportRepositoryError::Conflict)?,
                wrong: candidate.wrong.clone(),
                normalized_wrong: candidate.normalized_wrong.clone(),
                correct: candidate.correct.clone(),
                normalized_correct: candidate.normalized_correct.clone(),
                language: candidate.language.clone(),
                scope: candidate.scope.clone(),
                ignored_count: candidate.ignored_count,
                last_ignored_at: legacy_timestamp(&transaction, &candidate.last_ignored_at)?
                    .min(updated_at),
                created_at,
                updated_at,
            };
            ignored
                .validate()
                .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
            transaction
                .execute(
                    "INSERT INTO asr_ignored_suggestions (id,wrong,normalized_wrong,correct,normalized_correct,language,scope,ignored_count,last_ignored_at,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                    params![ignored.id.to_string(), ignored.wrong, ignored.normalized_wrong, ignored.correct, ignored.normalized_correct, ignored.language, ignored.scope, to_i64(ignored.ignored_count)?, ignored.last_ignored_at.get(), ignored.created_at.get(), ignored.updated_at.get()],
                )
                .map_err(|_| LegacyImportRepositoryError::Conflict)?;
        }

        for candidate in &request.asr.voice_examples {
            let created_at = legacy_timestamp(&transaction, &candidate.created_at)?;
            let example = AsrVoiceExample {
                id: *assignments
                    .asr_voice_examples
                    .get(&candidate.source_id)
                    .ok_or(LegacyImportRepositoryError::Conflict)?,
                audio_asset_id: *audio_assets
                    .get(&candidate.source_id)
                    .ok_or(LegacyImportRepositoryError::Conflict)?,
                expected_text: candidate.expected_text.clone(),
                normalized_expected_text: candidate.normalized_expected_text.clone(),
                whisper_output: candidate.whisper_output.clone(),
                normalized_whisper_output: candidate.normalized_whisper_output.clone(),
                language: candidate.language.clone(),
                scope: candidate.scope.clone(),
                vocabulary_term_id: candidate
                    .vocabulary_source_id
                    .map(|id| {
                        assignments
                            .asr_vocabulary
                            .get(&id)
                            .copied()
                            .ok_or(LegacyImportRepositoryError::Conflict)
                    })
                    .transpose()?,
                correction_id: candidate
                    .correction_source_id
                    .map(|id| {
                        assignments
                            .asr_corrections
                            .get(&id)
                            .copied()
                            .ok_or(LegacyImportRepositoryError::Conflict)
                    })
                    .transpose()?,
                created_at,
                updated_at: created_at,
            };
            example
                .validate()
                .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
            transaction
                .execute(
                    "INSERT INTO asr_voice_examples (id,audio_asset_id,expected_text,normalized_expected_text,whisper_output,normalized_whisper_output,language,scope,vocabulary_term_id,correction_id,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                    params![example.id.to_string(), example.audio_asset_id.to_string(), example.expected_text, example.normalized_expected_text, example.whisper_output, example.normalized_whisper_output, example.language, example.scope, example.vocabulary_term_id.map(|id| id.to_string()), example.correction_id.map(|id| id.to_string()), example.created_at.get(), example.updated_at.get()],
                )
                .map_err(|_| LegacyImportRepositoryError::Conflict)?;
        }

        let vocabulary_count = i64::try_from(request.asr.vocabulary.len())
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        let correction_count = i64::try_from(request.asr.corrections.len())
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        let ignored_count = i64::try_from(request.asr.ignored_suggestions.len())
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        let voice_count = i64::try_from(request.asr.voice_examples.len())
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        transaction
            .execute(
                "INSERT INTO legacy_import_asr_results (run_id,plan_fingerprint,vocabulary_count,correction_count,ignored_suggestion_count,voice_example_count,completed_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![request.run_id.to_string(), request.plan_fingerprint.as_str(), vocabulary_count, correction_count, ignored_count, voice_count, request.completed_at.get()],
            )
            .map_err(|_| LegacyImportRepositoryError::Conflict)?;
        let receipt = load_asr_receipt(&transaction, request.run_id)?
            .ok_or(LegacyImportRepositoryError::Storage)?;
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        Ok(receipt)
    }

    fn materialize_characters(
        &self,
        request: LegacyCharacterMaterializationRequest,
    ) -> Result<LegacyImportStageReceipt, LegacyImportRepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let record_count = u64::try_from(request.characters.len())
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        let admission = match start_stage(
            &transaction,
            request.run_id,
            (&request.plan_fingerprint, &request.source_fingerprint),
            LegacyImportStage::Characters,
            record_count,
            None,
        )? {
            StageStart::Replayed(receipt) => {
                transaction
                    .commit()
                    .map_err(|_| LegacyImportRepositoryError::Storage)?;
                return Ok(receipt);
            }
            StageStart::Ready(admission) => admission,
        };
        let assignments = AssignmentMaps::from_admission(&admission)?;
        let media_by_use =
            completed_media_assets(&transaction, request.run_id, &request.media, &assignments)?;
        let scope = lettuce_transfer::LegacyIdScope::new();
        for candidate in &request.characters {
            let plan = lettuce_transfer::character_plan_from_candidate(
                candidate,
                &LegacyCharacterResolver {
                    assignments: &assignments,
                    media_by_use: &media_by_use,
                    scope,
                },
            )
            .map_err(|error| match error {
                lettuce_transfer::CharacterPlanError::MissingReference => {
                    LegacyImportRepositoryError::Conflict
                }
                lettuce_transfer::CharacterPlanError::InvalidInput { .. } => {
                    LegacyImportRepositoryError::InvalidInput
                }
            })?;
            crate::catalog::character_adapter::insert_character_plan(&transaction, &plan)
                .map_err(stage_insert_error)?;
        }
        for owner in &request.character_lorebooks {
            insert_owner_lorebook_bindings(
                &transaction,
                "INSERT INTO character_lorebook_bindings (character_id,lorebook_id,enabled,ordinal,revision,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                &scope
                    .uuid("character", owner.owner_id.as_uuid())
                    .to_string(),
                &owner.bindings,
                &assignments.lorebooks,
            )?;
        }
        insert_stage_result(
            &transaction,
            request.run_id,
            LegacyImportStage::Characters,
            record_count,
            request.completed_at,
        )?;
        let receipt =
            load_stage_receipt(&transaction, request.run_id, LegacyImportStage::Characters)?
                .ok_or(LegacyImportRepositoryError::Storage)?;
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        Ok(receipt)
    }

    fn materialize_audio(
        &self,
        request: lettuce_transfer::LegacyAudioMaterializationRequest,
    ) -> Result<LegacyImportStageReceipt, LegacyImportRepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let record_count = request
            .audio_providers
            .len()
            .checked_add(request.user_voices.len())
            .and_then(|count| u64::try_from(count).ok())
            .ok_or(LegacyImportRepositoryError::InvalidInput)?;
        if let StageStart::Replayed(receipt) = start_stage(
            &transaction,
            request.run_id,
            (&request.plan_fingerprint, &request.source_fingerprint),
            LegacyImportStage::Audio,
            record_count,
            None,
        )? {
            transaction
                .commit()
                .map_err(|_| LegacyImportRepositoryError::Storage)?;
            return Ok(receipt);
        }
        for provider in &request.audio_providers {
            crate::media::tts_adapter::insert_audio_provider(&transaction, provider)
                .map_err(audio_insert_error)?;
        }
        for voice in &request.user_voices {
            crate::media::tts_adapter::insert_user_voice(&transaction, voice)
                .map_err(audio_insert_error)?;
        }
        insert_stage_result(
            &transaction,
            request.run_id,
            LegacyImportStage::Audio,
            record_count,
            request.completed_at,
        )?;
        let receipt = load_stage_receipt(&transaction, request.run_id, LegacyImportStage::Audio)?
            .ok_or(LegacyImportRepositoryError::Storage)?;
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        Ok(receipt)
    }

    fn stage_receipt(
        &self,
        run_id: LegacyImportRunId,
        stage: LegacyImportStage,
        (plan_fingerprint, source_fingerprint): (&ContentHash, &ContentHash),
    ) -> Result<Option<LegacyImportStageReceipt>, LegacyImportRepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let Some(admission) = load_admission(&transaction, run_id)? else {
            return Ok(None);
        };
        if admission.plan_fingerprint != *plan_fingerprint
            || admission.source_fingerprint.as_ref() != Some(source_fingerprint)
        {
            return Err(LegacyImportRepositoryError::Conflict);
        }
        Ok(
            load_stage_receipt(&transaction, run_id, stage)?.map(|mut receipt| {
                receipt.replayed = true;
                receipt
            }),
        )
    }

    fn materialize_direct_conversations(
        &self,
        request: lettuce_transfer::LegacyDirectConversationMaterializationRequest,
    ) -> Result<LegacyImportStageReceipt, LegacyImportRepositoryError> {
        materialize_conversations(
            self,
            request,
            LegacyImportStage::DirectConversations,
            LegacyImportStage::Characters,
        )
    }

    fn materialize_creation_helper(
        &self,
        request: lettuce_transfer::LegacyCreationMaterializationRequest,
    ) -> Result<LegacyImportStageReceipt, LegacyImportRepositoryError> {
        use lettuce_creation::{
            CreationDraft, CreationProposal, CreationScene, CreationTarget, NewCreationWorkflow,
        };
        use lettuce_transfer::{LegacyBackupCreationGoal, LegacyBackupCreationMaterialization};

        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let record_count = u64::try_from(request.sessions.len())
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        if let StageStart::Replayed(receipt) = start_stage(
            &transaction,
            request.run_id,
            (&request.plan_fingerprint, &request.source_fingerprint),
            LegacyImportStage::CreationHelper,
            record_count,
            None,
        )? {
            transaction
                .commit()
                .map_err(|_| LegacyImportRepositoryError::Storage)?;
            return Ok(receipt);
        }
        let scope = lettuce_transfer::LegacyIdScope::new();
        let derived = |kind: &str, source: &str, suffix: &str| scope.derived(kind, source, suffix);
        for session in &request.sessions {
            if session.materialization != LegacyBackupCreationMaterialization::InitialDraftSeed {
                return Err(LegacyImportRepositoryError::InvalidInput);
            }
            let draft = &session.session.draft;
            let (target, initial_draft) = match session.creation_goal {
                LegacyBackupCreationGoal::Character => (
                    CreationTarget::NewCharacter,
                    CreationDraft::Character {
                        name: draft.name.clone(),
                        definition: draft.definition.clone(),
                        scenes: draft
                            .scenes
                            .iter()
                            .map(|scene| CreationScene {
                                id: lettuce_types::SceneId::from_uuid(
                                    uuid::Uuid::parse_str(&scene.source_id).map_or_else(
                                        |_| derived("scene", &session.source_id, &scene.source_id),
                                        |legacy| scope.uuid("scene", legacy),
                                    ),
                                ),
                                content: scene.content.clone(),
                                direction: scene.direction.clone(),
                            })
                            .collect(),
                        avatar: None,
                    },
                ),
                LegacyBackupCreationGoal::Persona => (
                    CreationTarget::NewPersona,
                    CreationDraft::Persona {
                        name: draft.name.clone(),
                        description: draft.description.clone(),
                        avatar: None,
                    },
                ),
                LegacyBackupCreationGoal::Lorebook => (
                    CreationTarget::NewLorebook,
                    CreationDraft::Lorebook {
                        name: draft.name.clone(),
                        description: draft.description.clone(),
                        entries: Vec::new(),
                    },
                ),
            };
            let input = NewCreationWorkflow {
                id: lettuce_types::CreationWorkflowId::from_uuid(derived(
                    "creation_workflow",
                    &session.source_id,
                    "creation-workflow",
                )),
                initial_proposal_id: lettuce_types::CreationProposalId::from_uuid(derived(
                    "creation_proposal",
                    &session.source_id,
                    "creation-proposal",
                )),
                target,
                initial_draft,
                now: TimestampMillis::new(
                    i64::try_from(session.created_at)
                        .map_err(|_| LegacyImportRepositoryError::InvalidInput)?,
                ),
            };
            if input.validate().is_err() {
                continue;
            }
            let initial = CreationProposal::initial(
                input.initial_proposal_id,
                input.initial_draft.clone(),
                input.now,
            )
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
            crate::catalog::creation_adapter::insert_workflow_in(&transaction, &input, &initial)
                .map_err(|_| LegacyImportRepositoryError::Conflict)?;
        }
        insert_stage_result(
            &transaction,
            request.run_id,
            LegacyImportStage::CreationHelper,
            record_count,
            request.completed_at,
        )?;
        let receipt = load_stage_receipt(
            &transaction,
            request.run_id,
            LegacyImportStage::CreationHelper,
        )?
        .ok_or(LegacyImportRepositoryError::Storage)?;
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        Ok(receipt)
    }

    fn complete_legacy_import_run(
        &self,
        run_id: LegacyImportRunId,
        completed_at: TimestampMillis,
    ) -> Result<LegacyImportRunStatus, LegacyImportRepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let admission =
            load_admission(&transaction, run_id)?.ok_or(LegacyImportRepositoryError::Conflict)?;
        match admission.status {
            LegacyImportRunStatus::Completed => {
                transaction
                    .commit()
                    .map_err(|_| LegacyImportRepositoryError::Storage)?;
                return Ok(LegacyImportRunStatus::Completed);
            }
            LegacyImportRunStatus::Partial => {}
            _ => return Err(LegacyImportRepositoryError::Conflict),
        }
        for stage in LegacyImportStage::ALL {
            if load_stage_receipt(&transaction, run_id, stage)?.is_none() {
                return Err(LegacyImportRepositoryError::Conflict);
            }
        }
        let changed = transaction
            .execute(
                "UPDATE legacy_import_runs SET status='completed',updated_at=?2 WHERE id=?1 AND status='partial'",
                params![run_id.to_string(), completed_at.get()],
            )
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        if changed != 1 {
            return Err(LegacyImportRepositoryError::Conflict);
        }
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        Ok(LegacyImportRunStatus::Completed)
    }

    fn materialize_usage_records(
        &self,
        request: lettuce_transfer::LegacyUsageMaterializationRequest,
    ) -> Result<LegacyImportStageReceipt, LegacyImportRepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let record_count = u64::try_from(request.records.len())
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        let admission = match start_stage(
            &transaction,
            request.run_id,
            (&request.plan_fingerprint, &request.source_fingerprint),
            LegacyImportStage::UsageRecords,
            record_count,
            None,
        )? {
            StageStart::Replayed(receipt) => {
                transaction
                    .commit()
                    .map_err(|_| LegacyImportRepositoryError::Storage)?;
                return Ok(receipt);
            }
            StageStart::Ready(admission) => admission,
        };
        let assignments = AssignmentMaps::from_admission(&admission)?;
        let tokens = |value: Option<u64>| {
            value
                .map(i64::try_from)
                .transpose()
                .map_err(|_| LegacyImportRepositoryError::InvalidInput)
        };
        for record in &request.records {
            let model_profile_id = record
                .model_id
                .parse::<ModelProfileId>()
                .ok()
                .and_then(|id| assignments.models.get(&id))
                .map(ToString::to_string);
            transaction
                .execute(
                    "INSERT INTO legacy_usage_records (run_id, source_id, recorded_at, session_source_id, character_source_id, character_name, model_source_id, model_profile_id, model_name, provider_source_id, provider_label, operation_type, finish_reason, prompt_tokens, completion_tokens, total_tokens, memory_tokens, summary_tokens, reasoning_tokens, image_tokens, audio_tokens, prompt_cost, completion_cost, total_cost, success, error_message, metadata_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27)",
                    params![
                        request.run_id.to_string(),
                        record.source_id,
                        i64::try_from(record.timestamp)
                            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?,
                        record.session_id,
                        record.character_id,
                        record.character_name,
                        record.model_id,
                        model_profile_id,
                        record.model_name,
                        record.provider_id,
                        record.provider_label,
                        record.operation_type,
                        record.finish_reason,
                        tokens(record.prompt_tokens)?,
                        tokens(record.completion_tokens)?,
                        tokens(record.total_tokens)?,
                        tokens(record.memory_tokens)?,
                        tokens(record.summary_tokens)?,
                        tokens(record.reasoning_tokens)?,
                        tokens(record.image_tokens)?,
                        tokens(record.audio_tokens)?,
                        record.prompt_cost,
                        record.completion_cost,
                        record.total_cost,
                        i64::from(record.success),
                        record.error_message,
                        serde_json::to_string(&record.metadata)
                            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?,
                    ],
                )
                .map_err(|_| LegacyImportRepositoryError::Conflict)?;
        }
        insert_stage_result(
            &transaction,
            request.run_id,
            LegacyImportStage::UsageRecords,
            record_count,
            request.completed_at,
        )?;
        let receipt = load_stage_receipt(
            &transaction,
            request.run_id,
            LegacyImportStage::UsageRecords,
        )?
        .ok_or(LegacyImportRepositoryError::Storage)?;
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        Ok(receipt)
    }

    /// Legacy LoRA library rows keep their device-local paths; a path the
    /// library already knows keeps whichever row changed last.
    fn materialize_images(
        &self,
        request: lettuce_transfer::LegacyImageMaterializationRequest,
    ) -> Result<LegacyImportStageReceipt, LegacyImportRepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let record_count = u64::try_from(request.loras.len() + request.playground.len())
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        let admission = match start_stage(
            &transaction,
            request.run_id,
            (&request.plan_fingerprint, &request.source_fingerprint),
            LegacyImportStage::Images,
            record_count,
            None,
        )? {
            StageStart::Replayed(receipt) => {
                transaction
                    .commit()
                    .map_err(|_| LegacyImportRepositoryError::Storage)?;
                return Ok(receipt);
            }
            StageStart::Ready(admission) => admission,
        };
        let assignments = AssignmentMaps::from_admission(&admission)?;
        let imported_media = assignments
            .media
            .iter()
            .map(|(path, (asset_id, _, _))| (*asset_id, path.as_str()))
            .collect::<BTreeMap<_, _>>();
        for asset_id in request
            .playground
            .iter()
            .flat_map(|entry| entry.assets.iter().flatten())
        {
            let path = imported_media
                .get(asset_id)
                .ok_or(LegacyImportRepositoryError::Conflict)?;
            load_media_completion(&transaction, request.run_id, path)?
                .filter(|completion| completion.destination_asset_id == *asset_id)
                .ok_or(LegacyImportRepositoryError::Conflict)?;
        }
        for entry in &request.playground {
            let generation = &entry.generation;
            if entry.assets.len() != generation.images.len() {
                return Err(LegacyImportRepositoryError::InvalidInput);
            }
            let model_profile_id = generation
                .model_id
                .parse::<ModelProfileId>()
                .ok()
                .and_then(|id| assignments.models.get(&id))
                .map(ToString::to_string);
            transaction
                .execute(
                    "INSERT INTO playground_history (
                        id, origin, import_run_id, source_id, created_at, provider_kind,
                        source_model_id, model_profile_id, model_name, prompt, negative_prompt,
                        seed, params_json, status, error
                     ) VALUES (?1, 'imported', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                    params![
                        entry.id,
                        request.run_id.to_string(),
                        generation.source_id,
                        generation.created_at,
                        generation.provider_id,
                        generation.model_id,
                        model_profile_id,
                        generation.model_name,
                        generation.prompt,
                        generation.negative_prompt,
                        generation.seed,
                        generation.params_json,
                        generation.status,
                        generation.error,
                    ],
                )
                .map_err(|_| LegacyImportRepositoryError::Conflict)?;
            for (ordinal, (image, asset_id)) in
                generation.images.iter().zip(&entry.assets).enumerate()
            {
                transaction
                    .execute(
                        "INSERT INTO playground_history_images (
                            history_id, ordinal, asset_id, source_asset_id, mime_type, url,
                            width, height
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        params![
                            entry.id,
                            i64::try_from(ordinal)
                                .map_err(|_| LegacyImportRepositoryError::InvalidInput)?,
                            asset_id.map(|id| id.to_string()),
                            image.legacy_asset_id,
                            image.mime_type,
                            image.url,
                            image.width,
                            image.height,
                        ],
                    )
                    .map_err(|_| LegacyImportRepositoryError::Conflict)?;
            }
        }
        let count = |value: u64| {
            i64::try_from(value).map_err(|_| LegacyImportRepositoryError::InvalidInput)
        };
        for lora in &request.loras {
            transaction
                .execute(
                    "INSERT INTO image_loras (
                        path, filename, bytes_on_disk, modified_at, sha256, keywords,
                        keyword_source, architecture, architecture_source, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                     ON CONFLICT(path) DO UPDATE SET
                        filename = excluded.filename,
                        bytes_on_disk = excluded.bytes_on_disk,
                        modified_at = excluded.modified_at,
                        sha256 = excluded.sha256,
                        keywords = excluded.keywords,
                        keyword_source = excluded.keyword_source,
                        architecture = excluded.architecture,
                        architecture_source = excluded.architecture_source,
                        created_at = excluded.created_at,
                        updated_at = excluded.updated_at
                     WHERE excluded.updated_at > image_loras.updated_at",
                    params![
                        lora.path,
                        lora.filename,
                        count(lora.bytes_on_disk)?,
                        count(lora.modified_at)?,
                        lora.sha256,
                        serde_json::to_string(&lora.keywords)
                            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?,
                        lora.keyword_source,
                        lora.architecture,
                        lora.architecture_source,
                        lora.created_at,
                        lora.updated_at,
                    ],
                )
                .map_err(|_| LegacyImportRepositoryError::Conflict)?;
        }
        insert_stage_result(
            &transaction,
            request.run_id,
            LegacyImportStage::Images,
            record_count,
            request.completed_at,
        )?;
        let receipt = load_stage_receipt(&transaction, request.run_id, LegacyImportStage::Images)?
            .ok_or(LegacyImportRepositoryError::Storage)?;
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        Ok(receipt)
    }

    /// Legacy metrics rows keep their legacy ids, except the newest row
    /// attached to each imported message: it is stored under the attempt of
    /// the message's selected candidate, where a message's metrics are looked
    /// up, unless a different row already holds that id. Rows already present
    /// are kept.
    fn materialize_llm_metrics(
        &self,
        request: lettuce_transfer::LegacyLlmMetricsMaterializationRequest,
    ) -> Result<LegacyImportStageReceipt, LegacyImportRepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let record_count = u64::try_from(request.metrics.len())
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        if let StageStart::Replayed(receipt) = start_stage(
            &transaction,
            request.run_id,
            (&request.plan_fingerprint, &request.source_fingerprint),
            LegacyImportStage::LlmMetrics,
            record_count,
            Some(LegacyImportStage::GroupConversations),
        )? {
            transaction
                .commit()
                .map_err(|_| LegacyImportRepositoryError::Storage)?;
            return Ok(receipt);
        }
        if load_stage_receipt(
            &transaction,
            request.run_id,
            LegacyImportStage::DirectConversations,
        )?
        .is_none()
        {
            return Err(LegacyImportRepositoryError::Conflict);
        }
        let ids = legacy_llm_metric_ids(&transaction, &request.metrics)?;
        for (entry, id) in request.metrics.iter().zip(ids) {
            let metric = &entry.metric;
            transaction
                .execute(
                    "INSERT INTO llm_generation_metrics
                        (id, created_at, model_path, summary_json, samples_json)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(id) DO UPDATE SET
                        created_at = excluded.created_at,
                        model_path = excluded.model_path,
                        summary_json = excluded.summary_json,
                        samples_json = excluded.samples_json,
                        message_stats_only = 0
                     WHERE llm_generation_metrics.message_stats_only = 1",
                    params![
                        id,
                        metric.created_at,
                        metric.model_path,
                        metric.summary_json,
                        metric.samples_json,
                    ],
                )
                .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        }
        insert_stage_result(
            &transaction,
            request.run_id,
            LegacyImportStage::LlmMetrics,
            record_count,
            request.completed_at,
        )?;
        let receipt =
            load_stage_receipt(&transaction, request.run_id, LegacyImportStage::LlmMetrics)?
                .ok_or(LegacyImportRepositoryError::Storage)?;
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        Ok(receipt)
    }

    fn materialize_group_conversations(
        &self,
        request: lettuce_transfer::LegacyDirectConversationMaterializationRequest,
    ) -> Result<LegacyImportStageReceipt, LegacyImportRepositoryError> {
        materialize_conversations(
            self,
            request,
            LegacyImportStage::GroupConversations,
            LegacyImportStage::Groups,
        )
    }

    fn materialize_settings(
        &self,
        request: lettuce_transfer::LegacySettingsMaterializationRequest,
    ) -> Result<LegacyImportStageReceipt, LegacyImportRepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let admission = match start_stage(
            &transaction,
            request.run_id,
            (&request.plan_fingerprint, &request.source_fingerprint),
            LegacyImportStage::Settings,
            1,
            None,
        )? {
            StageStart::Replayed(receipt) => {
                transaction
                    .commit()
                    .map_err(|_| LegacyImportRepositoryError::Storage)?;
                return Ok(receipt);
            }
            StageStart::Ready(admission) => admission,
        };
        let assignments = AssignmentMaps::from_admission(&admission)?;
        let model = |id: Option<ModelProfileId>| {
            id.map(|id| {
                assignments
                    .models
                    .get(&id)
                    .copied()
                    .ok_or(LegacyImportRepositoryError::Conflict)
            })
            .transpose()
        };
        let prompt = |id: &Option<String>| {
            id.as_ref()
                .map(|id| {
                    assignments
                        .prompts
                        .get(id)
                        .copied()
                        .ok_or(LegacyImportRepositoryError::Conflict)
                })
                .transpose()
        };
        let candidate = &request.settings;
        candidate
            .model_settings
            .validate()
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        let mut settings = candidate.value.clone();
        settings.lorebook_generator.selection = lettuce_settings::LorebookGeneratorSelection {
            model_profile_id: model(candidate.lorebook_generator_model_profile_id)?,
            planner_prompt_id: prompt(&candidate.lorebook_generator_prompt_source_ids.planner)?,
            writer_prompt_id: prompt(&candidate.lorebook_generator_prompt_source_ids.writer)?,
            refine_prompt_id: prompt(&candidate.lorebook_generator_prompt_source_ids.refine)?,
            coherence_prompt_id: prompt(&candidate.lorebook_generator_prompt_source_ids.coherence)?,
        };
        settings.dynamic_memory_prompts = lettuce_settings::DynamicMemoryPromptSelection {
            summarizer_prompt_id: prompt(&candidate.dynamic_memory_prompt_source_ids.summarizer)?,
            manager_prompt_id: prompt(&candidate.dynamic_memory_prompt_source_ids.manager)?,
        };
        settings.help_me_reply.model_profile_id = model(candidate.help_me_reply_model_profile_id)?;
        let images = candidate.image_model_profile_ids;
        settings.image_generation.avatar_model_profile_id = model(images.avatar)?;
        settings.image_generation.scene_model_profile_id = model(images.scene)?;
        settings.image_generation.scene_writer_model_profile_id = model(images.scene_writer)?;
        settings.image_generation.creation_helper_model_profile_id = model(images.creation_helper)?;
        settings.help_me_reply.roleplay_prompt_id =
            prompt(&candidate.help_me_reply_prompt_source_ids.roleplay)?;
        settings.help_me_reply.conversational_prompt_id =
            prompt(&candidate.help_me_reply_prompt_source_ids.conversational)?;
        let features = candidate.feature_model_profile_ids;
        let feature_prompts = &candidate.feature_prompt_source_ids;
        settings.creation_helper.model_profile_id = model(features.creation_helper)?;
        settings.lorebook_entry_generator.model_profile_id = model(features.lorebook_entry)?;
        settings.lorebook_entry_generator.entry_prompt_id =
            prompt(&feature_prompts.lorebook_entry)?;
        settings.lorebook_entry_generator.keyword_prompt_id =
            prompt(&feature_prompts.lorebook_keyword)?;
        settings.companion_soul_writer.model_profile_id = model(features.soul_writer)?;
        settings.companion_soul_writer.fallback_model_profile_id =
            model(features.soul_writer_fallback)?;
        settings.companion_soul_writer.prompt_id = prompt(&feature_prompts.soul_writer)?;
        let payload = serde_json::to_string(&settings)
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        let earlier_settings = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM legacy_import_stage_results WHERE stage='settings' AND run_id<>?1)",
                [request.run_id.to_string()],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        if !earlier_settings {
            let device_settings = candidate.device_settings.clone();
            if device_settings != lettuce_settings::DeviceSettings::default() {
                crate::replace_device_settings_in(&transaction, &device_settings)
                    .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
            }
            if !candidate.device_ui_state.is_empty() {
                crate::write_device_ui_state(&transaction, &candidate.device_ui_state)
                    .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
            }
            for day in &candidate.app_usage_days {
                transaction
                    .execute(
                        "INSERT INTO app_usage_days (day, active_ms, updated_at) VALUES (?1, ?2, ?3)
                         ON CONFLICT (day) DO UPDATE SET active_ms = MAX(active_ms, excluded.active_ms)",
                        params![
                            day.day,
                            i64::try_from(day.active_ms)
                                .map_err(|_| LegacyImportRepositoryError::InvalidInput)?,
                            request.completed_at.get(),
                        ],
                    )
                    .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
            }
            let changed = transaction
                .execute(
                    "UPDATE app_settings SET payload_json=?1,dynamic_memory_model_profile_id=?2,group_speaker_model_profile_id=?3,revision=revision+1,created_at=MIN(created_at,?5),updated_at=?4,model_settings_json=?6 WHERE id=1",
                    params![
                        payload,
                        model(candidate.dynamic_memory_model_profile_id)?.map(|id| id.to_string()),
                        model(candidate.group_speaker_model_profile_id)?.map(|id| id.to_string()),
                        request.completed_at.get(),
                        candidate.created_at.get(),
                        crate::encode_global_model_settings(&candidate.model_settings)
                            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?
                    ],
                )
                .map_err(|_| LegacyImportRepositoryError::Storage)?;
            if changed != 1 {
                return Err(LegacyImportRepositoryError::Conflict);
            }
        }
        insert_stage_result(
            &transaction,
            request.run_id,
            LegacyImportStage::Settings,
            1,
            request.completed_at,
        )?;
        let receipt =
            load_stage_receipt(&transaction, request.run_id, LegacyImportStage::Settings)?
                .ok_or(LegacyImportRepositoryError::Storage)?;
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        Ok(receipt)
    }

    fn materialize_groups(
        &self,
        request: lettuce_transfer::LegacyGroupMaterializationRequest,
    ) -> Result<LegacyImportStageReceipt, LegacyImportRepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let record_count = u64::try_from(request.groups.len())
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        let admission = match start_stage(
            &transaction,
            request.run_id,
            (&request.plan_fingerprint, &request.source_fingerprint),
            LegacyImportStage::Groups,
            record_count,
            Some(LegacyImportStage::Characters),
        )? {
            StageStart::Replayed(receipt) => {
                transaction
                    .commit()
                    .map_err(|_| LegacyImportRepositoryError::Storage)?;
                return Ok(receipt);
            }
            StageStart::Ready(admission) => admission,
        };
        let assignments = AssignmentMaps::from_admission(&admission)?;
        let media_by_use =
            completed_media_assets(&transaction, request.run_id, &request.media, &assignments)?;
        let scope = lettuce_transfer::LegacyIdScope::new();
        for candidate in &request.groups {
            let plan = legacy_group_plan(candidate, &assignments, &media_by_use, scope)?;
            crate::catalog::group_adapter::insert_group_rows(&transaction, &plan)
                .map_err(stage_insert_error)?;
        }
        for owner in &request.group_lorebooks {
            insert_owner_lorebook_bindings(
                &transaction,
                "INSERT INTO group_lorebook_bindings (group_id,lorebook_id,enabled,ordinal,revision,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                &scope.uuid("group", owner.owner_id.as_uuid()).to_string(),
                &owner.bindings,
                &assignments.lorebooks,
            )?;
        }
        insert_stage_result(
            &transaction,
            request.run_id,
            LegacyImportStage::Groups,
            record_count,
            request.completed_at,
        )?;
        let receipt = load_stage_receipt(&transaction, request.run_id, LegacyImportStage::Groups)?
            .ok_or(LegacyImportRepositoryError::Storage)?;
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        Ok(receipt)
    }

    fn materialize_provider_models(
        &self,
        request: LegacyProviderModelMaterializationRequest,
    ) -> Result<LegacyProviderModelReceipt, LegacyImportRepositoryError> {
        let mut connection = self
            .connection()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let admission = load_admission(&transaction, request.run_id)?
            .ok_or(LegacyImportRepositoryError::Conflict)?;
        if admission.plan_fingerprint != request.plan_fingerprint {
            return Err(LegacyImportRepositoryError::Conflict);
        }
        let assignments = AssignmentMaps::from_admission(&admission)?;
        validate_provider_model_sources(&request, &assignments)?;
        if load_receipt(&transaction, request.run_id)?.is_none() {
            return Err(LegacyImportRepositoryError::Conflict);
        }
        if let Some(mut receipt) = load_provider_model_receipt(&transaction, request.run_id)? {
            if admission.status != LegacyImportRunStatus::Partial {
                return Err(LegacyImportRepositoryError::Storage);
            }
            receipt.replayed = true;
            transaction
                .commit()
                .map_err(|_| LegacyImportRepositoryError::Storage)?;
            return Ok(receipt);
        }
        if admission.status != LegacyImportRunStatus::Importing {
            return Err(LegacyImportRepositoryError::Conflict);
        }

        for candidate in &request.provider_models.provider_accounts {
            let (destination_id, secret_owner_id) = assignments
                .providers
                .get(&candidate.id)
                .copied()
                .ok_or(LegacyImportRepositoryError::Conflict)?;
            let mut api_key_ref = None;
            let mut secret_headers = Vec::new();
            let mut config = candidate.config.clone();
            for secret in &candidate.pending_secrets {
                let source = LegacyImportProviderSecretSource {
                    provider_account_id: candidate.id,
                    secret: secret.clone(),
                };
                let destination_ref = *assignments
                    .secrets
                    .get(&source)
                    .ok_or(LegacyImportRepositoryError::Conflict)?;
                let completion = load_secret_completion(&transaction, request.run_id, &source)?
                    .ok_or(LegacyImportRepositoryError::Conflict)?;
                if completion.destination_ref != destination_ref || completion.generation == 0 {
                    return Err(LegacyImportRepositoryError::Conflict);
                }
                match secret {
                    LegacyPendingProviderSecret::ApiKey => {
                        if api_key_ref.replace(destination_ref).is_some() {
                            return Err(LegacyImportRepositoryError::InvalidInput);
                        }
                    }
                    LegacyPendingProviderSecret::Header { name } => {
                        secret_headers.push(SecretHeader {
                            name: name.clone(),
                            secret_ref: destination_ref,
                        });
                    }
                    LegacyPendingProviderSecret::SproutApiKey => {
                        let lettuce_models::ProviderConfig::Ollama(lettuce_models::OllamaConfig {
                            sprout: Some(sprout),
                        }) = &mut config
                        else {
                            return Err(LegacyImportRepositoryError::InvalidInput);
                        };
                        if sprout.api_key_ref.replace(destination_ref).is_some() {
                            return Err(LegacyImportRepositoryError::InvalidInput);
                        }
                    }
                }
            }
            let account = ProviderAccount {
                id: destination_id,
                secret_owner_id,
                provider_kind: candidate.provider_kind.clone(),
                protocol: candidate.protocol,
                label: candidate.label.clone(),
                endpoint: candidate.endpoint.clone(),
                enabled: candidate.enabled,
                streaming_enabled: candidate.streaming_enabled,
                allow_invalid_tls: candidate.allow_invalid_tls,
                api_key_ref,
                secret_headers,
                config,
                revision: Revision::INITIAL,
                created_at: candidate.created_at,
                updated_at: candidate.updated_at,
            };
            crate::validate_account(&account)
                .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
            let headers = serde_json::to_string(&account.secret_headers)
                .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
            let config =
                crate::encode_versioned(&account.config, crate::PROVIDER_CONFIG_FORMAT_VERSION)
                    .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
            transaction
                .execute(
                    "INSERT INTO provider_accounts (id,provider_kind,protocol,label,endpoint,enabled,streaming_enabled,allow_invalid_tls,api_key_secret_ref,secret_owner_id,secret_headers_json,config_json,revision,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,1,?13,?14)",
                    params![account.id.to_string(), account.provider_kind, crate::provider_protocol_name(account.protocol), account.label, account.endpoint, account.enabled, account.streaming_enabled, account.allow_invalid_tls, account.api_key_ref.map(|value| value.to_string()), account.secret_owner_id.as_uuid().to_string(), headers, config, account.created_at.get(), account.updated_at.get()],
                )
                .map_err(|_| LegacyImportRepositoryError::Conflict)?;
        }

        for candidate in &request.provider_models.model_profiles {
            let destination_id = *assignments
                .models
                .get(&candidate.id)
                .ok_or(LegacyImportRepositoryError::Conflict)?;
            let provider_account_id = assignments
                .providers
                .get(&candidate.provider_account_id)
                .map(|(destination_id, _)| *destination_id)
                .ok_or(LegacyImportRepositoryError::Conflict)?;
            let profile = ModelProfile {
                id: destination_id,
                provider_account_id,
                external_model_id: candidate.external_model_id.clone(),
                display_name: candidate.display_name.clone(),
                kind: candidate.kind,
                config: candidate.config.clone(),
                revision: Revision::INITIAL,
                created_at: candidate.created_at,
                updated_at: candidate.created_at,
            };
            crate::validate_profile(&profile)
                .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
            let config = crate::encode_versioned(
                &profile.config,
                crate::MODEL_PROFILE_CONFIG_FORMAT_VERSION,
            )
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
            transaction
                .execute(
                    "INSERT INTO model_profiles (id,provider_account_id,external_model_id,display_name,kind,config_json,revision,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,1,?7,?8)",
                    params![profile.id.to_string(), profile.provider_account_id.to_string(), profile.external_model_id, profile.display_name, crate::model_kind_name(profile.kind), config, profile.created_at.get(), profile.updated_at.get()],
                )
                .map_err(|_| LegacyImportRepositoryError::Conflict)?;
        }

        for candidate in &request.prompts.prompts {
            let destination_id = *assignments
                .prompts
                .get(&candidate.source_id)
                .ok_or(LegacyImportRepositoryError::Conflict)?;
            if destination_id
                == crate::catalog::prompt_adapter::built_in_document_id(&candidate.source_id)
            {
                continue;
            }
            let entries = candidate
                .entries
                .iter()
                .enumerate()
                .map(|(ordinal, entry)| {
                    let identity = format!("{}:{ordinal}", entry.source_id);
                    PromptEntry {
                        id: PromptEntryId::from_uuid(uuid::Uuid::new_v5(
                            &destination_id.as_uuid(),
                            identity.as_bytes(),
                        )),
                        built_in_entry_key: None,
                        name: entry.draft.name.clone(),
                        role: entry.draft.role,
                        content: entry.draft.content.clone(),
                        enabled: entry.draft.enabled,
                        injection_position: entry.draft.injection_position,
                        depth: entry.draft.depth,
                        conditional_min_messages: entry.draft.conditional_min_messages,
                        interval_turns: entry.draft.interval_turns,
                        system_prompt: entry.draft.system_prompt,
                        conditions: entry.draft.conditions.clone(),
                        payload: entry.draft.payload.clone(),
                    }
                })
                .collect();
            let document = PromptDocument {
                id: destination_id,
                status: PromptLifecycleStatus::Active,
                name: candidate.name.clone(),
                purpose: candidate.purpose,
                entries,
                condense: candidate.condense,
                behavior_version: PromptBehaviorVersion::LegacyV1,
                provenance: PromptProvenance::Imported,
                revision: Revision::INITIAL,
                created_at: candidate.created_at,
                updated_at: candidate.updated_at,
            };
            crate::catalog::prompt_adapter::insert_imported_document(&transaction, &document)
                .map_err(|_| LegacyImportRepositoryError::Conflict)?;
        }

        if let Some(legacy_default_id) = request.provider_models.default_model_profile_id {
            let destination_id = assignments
                .models
                .get(&legacy_default_id)
                .ok_or(LegacyImportRepositoryError::Conflict)?;
            transaction
                .execute(
                    "UPDATE app_settings SET default_model_profile_id=?1,revision=revision+1,updated_at=?2 WHERE id=1 AND default_model_profile_id IS NULL",
                    params![destination_id.to_string(), request.completed_at.get()],
                )
                .map_err(|_| LegacyImportRepositoryError::Storage)?;
        }

        if let Some(destination_id) = request
            .prompts
            .default_prompt_source_id
            .as_ref()
            .and_then(|source_id| assignments.prompts.get(source_id))
        {
            transaction
                .execute(
                    "UPDATE app_settings SET default_prompt_document_id=?1,revision=revision+1,updated_at=?2 WHERE id=1 AND default_prompt_document_id IS NULL",
                    params![destination_id.to_string(), request.completed_at.get()],
                )
                .map_err(|_| LegacyImportRepositoryError::Storage)?;
        }

        let provider_account_count = i64::try_from(request.provider_models.provider_accounts.len())
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        let model_profile_count = i64::try_from(request.provider_models.model_profiles.len())
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        let prompt_count = i64::try_from(request.prompts.prompts.len())
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        transaction
            .execute(
                "INSERT INTO legacy_import_provider_model_results (run_id,plan_fingerprint,provider_account_count,model_profile_count,prompt_count,completed_at) VALUES (?1,?2,?3,?4,?5,?6)",
                params![request.run_id.to_string(), request.plan_fingerprint.as_str(), provider_account_count, model_profile_count, prompt_count, request.completed_at.get()],
            )
            .map_err(|_| LegacyImportRepositoryError::Conflict)?;
        let changed = transaction
            .execute(
                "UPDATE legacy_import_runs SET status='partial',updated_at=?2 WHERE id=?1 AND status='importing'",
                params![request.run_id.to_string(), request.completed_at.get()],
            )
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        if changed != 1 {
            return Err(LegacyImportRepositoryError::Conflict);
        }
        let receipt = load_provider_model_receipt(&transaction, request.run_id)?
            .ok_or(LegacyImportRepositoryError::Storage)?;
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        Ok(receipt)
    }
}

fn secret_source_parts(source: &LegacyImportProviderSecretSource) -> (&str, &str) {
    match &source.secret {
        LegacyPendingProviderSecret::ApiKey => ("provider_api_key", ""),
        LegacyPendingProviderSecret::Header { name } => ("provider_secret_header", name.as_str()),
        LegacyPendingProviderSecret::SproutApiKey => ("provider_sprout_api_key", ""),
    }
}

fn load_secret_completion(
    connection: &rusqlite::Connection,
    run_id: LegacyImportRunId,
    source: &LegacyImportProviderSecretSource,
) -> Result<Option<LegacyImportSecretCompletion>, LegacyImportRepositoryError> {
    let (source_kind, source_detail) = secret_source_parts(source);
    connection
        .query_row(
            "SELECT destination_ref,generation,completed_at FROM legacy_import_secret_completions WHERE run_id=?1 AND source_kind=?2 AND source_key=?3 AND source_detail=?4",
            params![run_id.to_string(), source_kind, source.provider_account_id.to_string(), source_detail],
            |row| {
                let reference = uuid::Uuid::parse_str(&row.get::<_, String>(0)?)
                    .map_err(|_| rusqlite::Error::InvalidQuery)?;
                let generation = u64::try_from(row.get::<_, i64>(1)?)
                    .map_err(|_| rusqlite::Error::InvalidQuery)?;
                Ok(LegacyImportSecretCompletion {
                    run_id,
                    source: source.clone(),
                    destination_ref: SecretRef::from_uuid(reference),
                    generation,
                    completed_at: TimestampMillis::new(row.get(2)?),
                    replayed: false,
                })
            },
        )
        .optional()
        .map_err(|_| LegacyImportRepositoryError::Storage)
}

fn map_completion_insert_error(error: rusqlite::Error) -> LegacyImportRepositoryError {
    match &error {
        rusqlite::Error::SqliteFailure(_, Some(message))
            if message.contains("legacy import media completion is invalid") =>
        {
            LegacyImportRepositoryError::Conflict
        }
        _ => LegacyImportRepositoryError::Storage,
    }
}

struct AssignmentMaps {
    providers: BTreeMap<ProviderAccountId, (ProviderAccountId, SecretOwnerId)>,
    models: BTreeMap<ModelProfileId, ModelProfileId>,
    prompts: BTreeMap<String, PromptDocumentId>,
    secrets: BTreeMap<LegacyImportProviderSecretSource, SecretRef>,
    personas: BTreeMap<PersonaId, PersonaId>,
    lorebooks: BTreeMap<LorebookId, LorebookId>,
    entries: BTreeMap<LorebookEntryId, LorebookEntryId>,
    asr_vocabulary: BTreeMap<i64, AsrVocabularyTermId>,
    asr_corrections: BTreeMap<i64, AsrCorrectionId>,
    asr_ignored: BTreeMap<i64, AsrIgnoredSuggestionId>,
    asr_voice_examples: BTreeMap<i64, AsrVoiceExampleId>,
    media: BTreeMap<String, (AssetId, u64, ContentHash)>,
}

impl AssignmentMaps {
    fn from_admission(
        admission: &LegacyImportAdmission,
    ) -> Result<Self, LegacyImportRepositoryError> {
        let mut maps = Self {
            providers: BTreeMap::new(),
            models: BTreeMap::new(),
            prompts: BTreeMap::new(),
            secrets: BTreeMap::new(),
            personas: BTreeMap::new(),
            lorebooks: BTreeMap::new(),
            entries: BTreeMap::new(),
            asr_vocabulary: BTreeMap::new(),
            asr_corrections: BTreeMap::new(),
            asr_ignored: BTreeMap::new(),
            asr_voice_examples: BTreeMap::new(),
            media: BTreeMap::new(),
        };
        for assignment in &admission.assignments {
            let duplicate = match assignment {
                LegacyImportAssignment::ProviderAccount {
                    legacy_id,
                    destination_id,
                    secret_owner_id,
                } => maps
                    .providers
                    .insert(*legacy_id, (*destination_id, *secret_owner_id))
                    .is_some(),
                LegacyImportAssignment::ModelProfile {
                    legacy_id,
                    destination_id,
                } => maps.models.insert(*legacy_id, *destination_id).is_some(),
                LegacyImportAssignment::Prompt {
                    legacy_id,
                    destination_id,
                } => maps
                    .prompts
                    .insert(legacy_id.clone(), *destination_id)
                    .is_some(),
                LegacyImportAssignment::ProviderSecret {
                    source,
                    destination_ref,
                } => maps
                    .secrets
                    .insert(source.clone(), *destination_ref)
                    .is_some(),
                LegacyImportAssignment::Persona {
                    legacy_id,
                    destination_id,
                } => maps.personas.insert(*legacy_id, *destination_id).is_some(),
                LegacyImportAssignment::Lorebook {
                    legacy_id,
                    destination_id,
                } => maps.lorebooks.insert(*legacy_id, *destination_id).is_some(),
                LegacyImportAssignment::LorebookEntry {
                    legacy_id,
                    destination_id,
                } => maps.entries.insert(*legacy_id, *destination_id).is_some(),
                LegacyImportAssignment::AsrVocabulary {
                    legacy_id,
                    destination_id,
                } => maps
                    .asr_vocabulary
                    .insert(*legacy_id, *destination_id)
                    .is_some(),
                LegacyImportAssignment::AsrCorrection {
                    legacy_id,
                    destination_id,
                } => maps
                    .asr_corrections
                    .insert(*legacy_id, *destination_id)
                    .is_some(),
                LegacyImportAssignment::AsrIgnoredSuggestion {
                    legacy_id,
                    destination_id,
                } => maps
                    .asr_ignored
                    .insert(*legacy_id, *destination_id)
                    .is_some(),
                LegacyImportAssignment::AsrVoiceExample {
                    legacy_id,
                    destination_id,
                } => maps
                    .asr_voice_examples
                    .insert(*legacy_id, *destination_id)
                    .is_some(),
                LegacyImportAssignment::Media {
                    relative_path,
                    destination_id,
                    byte_len,
                    content_hash,
                } => maps
                    .media
                    .insert(
                        relative_path.clone(),
                        (*destination_id, *byte_len, content_hash.clone()),
                    )
                    .is_some(),
            };
            if duplicate {
                return Err(LegacyImportRepositoryError::Storage);
            }
        }
        Ok(maps)
    }
}

fn validate_graph_sources(
    request: &LegacyImportExecutionRequest,
    assignments: &AssignmentMaps,
) -> Result<(), LegacyImportRepositoryError> {
    let providers = request
        .provider_models
        .provider_accounts
        .iter()
        .map(|candidate| candidate.id)
        .collect::<BTreeSet<_>>();
    let models = request
        .provider_models
        .model_profiles
        .iter()
        .map(|candidate| candidate.id)
        .collect::<BTreeSet<_>>();
    let prompts = request
        .prompts
        .prompts
        .iter()
        .map(|candidate| candidate.source_id.clone())
        .collect::<BTreeSet<_>>();
    let personas = request
        .personas
        .personas
        .iter()
        .map(|candidate| candidate.id)
        .collect::<BTreeSet<_>>();
    let lorebooks = request
        .lorebooks
        .lorebooks
        .iter()
        .map(|candidate| candidate.id)
        .collect::<BTreeSet<_>>();
    let entries = request
        .lorebooks
        .lorebooks
        .iter()
        .flat_map(|candidate| candidate.entries.iter().map(|entry| entry.id))
        .collect::<BTreeSet<_>>();
    if assignments
        .providers
        .keys()
        .copied()
        .collect::<BTreeSet<_>>()
        != providers
        || assignments.models.keys().copied().collect::<BTreeSet<_>>() != models
        || assignments.prompts.keys().cloned().collect::<BTreeSet<_>>() != prompts
        || assignments
            .personas
            .keys()
            .copied()
            .collect::<BTreeSet<_>>()
            != personas
        || assignments
            .lorebooks
            .keys()
            .copied()
            .collect::<BTreeSet<_>>()
            != lorebooks
        || assignments.entries.keys().copied().collect::<BTreeSet<_>>() != entries
    {
        return Err(LegacyImportRepositoryError::Conflict);
    }
    Ok(())
}

fn completed_media_by_use(
    transaction: &Transaction<'_>,
    request: &LegacyImportExecutionRequest,
    assignments: &AssignmentMaps,
) -> Result<BTreeMap<LegacyMediaUse, AssetId>, LegacyImportRepositoryError> {
    let by_use = completed_media_assets(transaction, request.run_id, &request.media, assignments)?;
    let persona_and_lorebook_uses = by_use
        .keys()
        .filter(|media_use| {
            matches!(
                media_use,
                LegacyMediaUse::PersonaAvatar { .. }
                    | LegacyMediaUse::PersonaDesignReference { .. }
                    | LegacyMediaUse::LorebookAvatar { .. }
            )
        })
        .cloned()
        .collect::<Vec<_>>();
    if persona_and_lorebook_uses != expected_media_uses(request)? {
        return Err(LegacyImportRepositoryError::Conflict);
    }
    Ok(by_use)
}

fn completed_media_assets(
    transaction: &Transaction<'_>,
    run_id: LegacyImportRunId,
    media: &LegacyMediaPlan,
    assignments: &AssignmentMaps,
) -> Result<BTreeMap<LegacyMediaUse, AssetId>, LegacyImportRepositoryError> {
    if assignments.media.len() != media.media.len() {
        return Err(LegacyImportRepositoryError::Conflict);
    }
    let mut by_use = BTreeMap::new();
    for candidate in &media.media {
        if candidate
            .uses
            .iter()
            .all(|media_use| matches!(media_use, LegacyMediaUse::AsrVoiceExample { .. }))
        {
            continue;
        }
        if candidate
            .uses
            .iter()
            .any(|media_use| matches!(media_use, LegacyMediaUse::AsrVoiceExample { .. }))
        {
            return Err(LegacyImportRepositoryError::InvalidInput);
        }
        let (destination_id, byte_len, content_hash) = assignments
            .media
            .get(&candidate.relative_path)
            .ok_or(LegacyImportRepositoryError::Conflict)?;
        if *byte_len != candidate.byte_len || *content_hash != candidate.content_hash {
            return Err(LegacyImportRepositoryError::Conflict);
        }
        let completion = load_media_completion(transaction, run_id, &candidate.relative_path)?
            .ok_or(LegacyImportRepositoryError::Conflict)?;
        if completion.destination_asset_id != *destination_id
            || completion.byte_len != candidate.byte_len
            || completion.content_hash != candidate.content_hash
        {
            return Err(LegacyImportRepositoryError::Conflict);
        }
        for media_use in &candidate.uses {
            if matches!(
                media_use,
                LegacyMediaUse::MessageAttachment { .. } | LegacyMediaUse::PlaygroundImage { .. }
            ) {
                continue;
            }
            if by_use.insert(media_use.clone(), *destination_id).is_some() {
                return Err(LegacyImportRepositoryError::Conflict);
            }
        }
    }
    Ok(by_use)
}

fn expected_media_uses(
    request: &LegacyImportExecutionRequest,
) -> Result<Vec<LegacyMediaUse>, LegacyImportRepositoryError> {
    let mut uses = Vec::new();
    for persona in &request.personas.personas {
        if persona.avatar.is_some() {
            uses.push(LegacyMediaUse::PersonaAvatar {
                persona_id: persona.id,
            });
        }
        for ordinal in 0..persona.design_references.len() {
            uses.push(LegacyMediaUse::PersonaDesignReference {
                persona_id: persona.id,
                ordinal: u32::try_from(ordinal)
                    .map_err(|_| LegacyImportRepositoryError::InvalidInput)?,
            });
        }
    }
    for lorebook in &request.lorebooks.lorebooks {
        if lorebook.avatar.is_some() {
            uses.push(LegacyMediaUse::LorebookAvatar {
                lorebook_id: lorebook.id,
            });
        }
    }
    uses.sort();
    Ok(uses)
}

fn insert_persona_bindings(
    transaction: &Transaction<'_>,
    destination_persona_id: PersonaId,
    candidate: &lettuce_transfer::LegacyPersonaCandidate,
    lorebook_assignments: &BTreeMap<LorebookId, LorebookId>,
) -> Result<(), LegacyImportRepositoryError> {
    let bindings = candidate
        .active_lorebook_ids
        .iter()
        .enumerate()
        .map(|(ordinal, legacy_lorebook_id)| {
            Ok(LorebookBinding {
                lorebook_id: *lorebook_assignments
                    .get(legacy_lorebook_id)
                    .ok_or(LegacyImportRepositoryError::Conflict)?,
                enabled: true,
                ordinal: u32::try_from(ordinal)
                    .map_err(|_| LegacyImportRepositoryError::InvalidInput)?,
                revision: Revision::INITIAL,
                created_at: candidate.created_at,
                updated_at: candidate.updated_at,
            })
        })
        .collect::<Result<Vec<_>, LegacyImportRepositoryError>>()?;
    lettuce_context::validate_bindings(&bindings)
        .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
    for binding in bindings {
        transaction
            .execute(
                "INSERT INTO persona_lorebook_bindings (persona_id,lorebook_id,enabled,ordinal,revision,created_at,updated_at) VALUES (?1,?2,1,?3,1,?4,?5)",
                params![destination_persona_id.to_string(), binding.lorebook_id.to_string(), i64::from(binding.ordinal), binding.created_at.get(), binding.updated_at.get()],
            )
            .map_err(|_| LegacyImportRepositoryError::Conflict)?;
    }
    Ok(())
}

struct LegacyCharacterResolver<'a> {
    assignments: &'a AssignmentMaps,
    media_by_use: &'a BTreeMap<LegacyMediaUse, AssetId>,
    scope: lettuce_transfer::LegacyIdScope,
}

impl lettuce_transfer::CharacterPlanResolver for LegacyCharacterResolver<'_> {
    fn character(&self, planned: lettuce_types::CharacterId) -> lettuce_types::CharacterId {
        lettuce_types::CharacterId::from_uuid(self.scope.uuid("character", planned.as_uuid()))
    }

    fn scene(&self, planned: lettuce_types::SceneId) -> lettuce_types::SceneId {
        lettuce_types::SceneId::from_uuid(self.scope.uuid("scene", planned.as_uuid()))
    }

    fn variant(&self, planned: lettuce_types::SceneVariantId) -> lettuce_types::SceneVariantId {
        lettuce_types::SceneVariantId::from_uuid(
            self.scope.uuid("scene_variant", planned.as_uuid()),
        )
    }

    fn starter(
        &self,
        planned: lettuce_types::ConversationStarterId,
    ) -> lettuce_types::ConversationStarterId {
        lettuce_types::ConversationStarterId::from_uuid(
            self.scope.uuid("conversation_starter", planned.as_uuid()),
        )
    }

    fn starter_message(
        &self,
        planned: lettuce_types::StarterMessageId,
    ) -> lettuce_types::StarterMessageId {
        lettuce_types::StarterMessageId::from_uuid(
            self.scope.uuid("starter_message", planned.as_uuid()),
        )
    }

    fn voice_profile(
        &self,
        planned: lettuce_types::VoiceProfileId,
    ) -> lettuce_types::VoiceProfileId {
        lettuce_types::VoiceProfileId::from_uuid(
            self.scope.uuid("voice_profile", planned.as_uuid()),
        )
    }

    fn audio_provider(
        &self,
        planned: lettuce_types::AudioProviderId,
    ) -> lettuce_types::AudioProviderId {
        lettuce_types::AudioProviderId::from_uuid(
            self.scope.uuid("audio_provider", planned.as_uuid()),
        )
    }

    fn model(
        &self,
        planned: ModelProfileId,
    ) -> Result<ModelProfileId, lettuce_transfer::CharacterPlanError> {
        self.assignments
            .models
            .get(&planned)
            .copied()
            .ok_or(lettuce_transfer::CharacterPlanError::MissingReference)
    }

    fn prompt(&self, source_id: &str) -> Option<PromptDocumentId> {
        self.assignments.prompts.get(source_id).copied()
    }

    fn lorebook(
        &self,
        planned: LorebookId,
    ) -> Result<LorebookId, lettuce_transfer::CharacterPlanError> {
        self.assignments
            .lorebooks
            .get(&planned)
            .copied()
            .ok_or(lettuce_transfer::CharacterPlanError::MissingReference)
    }

    fn asset(
        &self,
        media_use: &LegacyMediaUse,
    ) -> Result<AssetId, lettuce_transfer::CharacterPlanError> {
        self.media_by_use
            .get(media_use)
            .copied()
            .ok_or(lettuce_transfer::CharacterPlanError::MissingReference)
    }
}

fn insert_owner_lorebook_bindings(
    transaction: &Transaction<'_>,
    insert_sql: &str,
    owner_id: &str,
    bindings: &[LorebookBinding],
    lorebook_assignments: &BTreeMap<LorebookId, LorebookId>,
) -> Result<(), LegacyImportRepositoryError> {
    let bindings = bindings
        .iter()
        .map(|binding| {
            Ok(LorebookBinding {
                lorebook_id: *lorebook_assignments
                    .get(&binding.lorebook_id)
                    .ok_or(LegacyImportRepositoryError::Conflict)?,
                ..binding.clone()
            })
        })
        .collect::<Result<Vec<_>, LegacyImportRepositoryError>>()?;
    lettuce_context::validate_bindings(&bindings)
        .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
    for binding in bindings {
        let revision = i64::try_from(binding.revision.get())
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        transaction
            .execute(
                insert_sql,
                params![
                    owner_id,
                    binding.lorebook_id.to_string(),
                    binding.enabled,
                    i64::from(binding.ordinal),
                    revision,
                    binding.created_at.get(),
                    binding.updated_at.get()
                ],
            )
            .map_err(|_| LegacyImportRepositoryError::Conflict)?;
    }
    Ok(())
}

enum StageStart {
    Replayed(LegacyImportStageReceipt),
    Ready(LegacyImportAdmission),
}

/// Binds a later import stage to its admitted run and sealed source, replays a
/// finished stage, and otherwise requires the authored, provider and prompt
/// receipts plus the stage this one builds on.
fn start_stage(
    transaction: &Transaction<'_>,
    run_id: LegacyImportRunId,
    (plan_fingerprint, source_fingerprint): (&ContentHash, &ContentHash),
    stage: LegacyImportStage,
    record_count: u64,
    previous: Option<LegacyImportStage>,
) -> Result<StageStart, LegacyImportRepositoryError> {
    let admission =
        load_admission(transaction, run_id)?.ok_or(LegacyImportRepositoryError::Conflict)?;
    if admission.plan_fingerprint != *plan_fingerprint
        || admission.source_fingerprint.as_ref() != Some(source_fingerprint)
    {
        return Err(LegacyImportRepositoryError::Conflict);
    }
    if let Some(mut receipt) = load_stage_receipt(transaction, run_id, stage)? {
        if receipt.record_count != record_count {
            return Err(LegacyImportRepositoryError::Conflict);
        }
        receipt.replayed = true;
        return Ok(StageStart::Replayed(receipt));
    }
    if admission.status != LegacyImportRunStatus::Partial
        || load_receipt(transaction, run_id)?.is_none()
        || load_provider_model_receipt(transaction, run_id)?.is_none()
    {
        return Err(LegacyImportRepositoryError::Conflict);
    }
    if let Some(previous) = previous
        && load_stage_receipt(transaction, run_id, previous)?.is_none()
    {
        return Err(LegacyImportRepositoryError::Conflict);
    }
    Ok(StageStart::Ready(admission))
}

fn audio_insert_error(
    error: lettuce_speech::TtsConfigurationRepositoryError,
) -> LegacyImportRepositoryError {
    match error {
        lettuce_speech::TtsConfigurationRepositoryError::AlreadyExists
        | lettuce_speech::TtsConfigurationRepositoryError::ProviderMissing => {
            LegacyImportRepositoryError::Conflict
        }
        lettuce_speech::TtsConfigurationRepositoryError::InvalidData { .. } => {
            LegacyImportRepositoryError::InvalidInput
        }
        _ => LegacyImportRepositoryError::Storage,
    }
}

fn stage_insert_error(error: lettuce_characters::RepositoryError) -> LegacyImportRepositoryError {
    match error {
        lettuce_characters::RepositoryError::AlreadyExists
        | lettuce_characters::RepositoryError::NotFound
        | lettuce_characters::RepositoryError::Archived => LegacyImportRepositoryError::Conflict,
        lettuce_characters::RepositoryError::Invalid(_) => {
            LegacyImportRepositoryError::InvalidInput
        }
        _ => LegacyImportRepositoryError::Storage,
    }
}

fn legacy_group_plan(
    candidate: &lettuce_transfer::LegacyBackupGroupCandidate,
    assignments: &AssignmentMaps,
    media_by_use: &BTreeMap<LegacyMediaUse, AssetId>,
    scope: lettuce_transfer::LegacyIdScope,
) -> Result<lettuce_characters::CreateGroupPlan, LegacyImportRepositoryError> {
    let group_id = candidate.id;
    let destination_group =
        lettuce_types::GroupId::from_uuid(scope.uuid("group", group_id.as_uuid()));
    let scene_id = |id: lettuce_types::SceneId| {
        lettuce_types::SceneId::from_uuid(scope.uuid("scene", id.as_uuid()))
    };
    let asset = |media_use: LegacyMediaUse| {
        media_by_use
            .get(&media_use)
            .copied()
            .ok_or(LegacyImportRepositoryError::Conflict)
    };
    let prompt = |source_id: &Option<String>| {
        source_id
            .as_ref()
            .and_then(|source_id| assignments.prompts.get(source_id).copied())
    };
    let persona = match &candidate.persona {
        Selection::Explicit(legacy_id) => Selection::Explicit(
            assignments
                .personas
                .get(legacy_id)
                .copied()
                .ok_or(LegacyImportRepositoryError::Conflict)?,
        ),
        Selection::Inherit => Selection::Inherit,
        Selection::Disabled => Selection::Disabled,
    };
    let members = candidate
        .members
        .iter()
        .map(|member| {
            Ok(lettuce_characters::GroupMember {
                character_id: lettuce_types::CharacterId::from_uuid(
                    scope.uuid("character", member.character_id.as_uuid()),
                ),
                model_profile_override: member
                    .model_profile_override
                    .map(|legacy_id| {
                        assignments
                            .models
                            .get(&legacy_id)
                            .copied()
                            .ok_or(LegacyImportRepositoryError::Conflict)
                    })
                    .transpose()?,
                ..member.clone()
            })
        })
        .collect::<Result<Vec<_>, LegacyImportRepositoryError>>()?;
    let starting_scene = candidate
        .starting_scene
        .as_ref()
        .map(|scene| -> Result<_, LegacyImportRepositoryError> {
            let mut assets = Vec::new();
            if scene.background.is_some() {
                assets.push(SceneAssetLink {
                    id: SceneAssetLinkId::from_uuid(uuid::Uuid::new_v5(
                        &scene_id(scene.id).as_uuid(),
                        b"legacy-background",
                    )),
                    asset_id: asset(LegacyMediaUse::GroupSceneBackground {
                        group_id,
                        scene_id: scene.id,
                    })?,
                    slot: SceneAssetSlot::Background,
                    ordinal: 0,
                });
            }
            let variant_id = |id: lettuce_types::SceneVariantId| {
                lettuce_types::SceneVariantId::from_uuid(scope.uuid("scene_variant", id.as_uuid()))
            };
            Ok(lettuce_characters::GroupStartingScene {
                scene: Scene {
                    id: scene_id(scene.id),
                    owner: SceneOwner::Group(destination_group),
                    status: LifecycleStatus::Active,
                    ordinal: 0,
                    content: scene.content.clone(),
                    direction: scene.direction.clone(),
                    selected_variant_id: scene.selected_variant_id.map(variant_id),
                    assets,
                    revision: Revision::INITIAL,
                    created_at: scene.created_at,
                    updated_at: scene.created_at,
                },
                variants: scene
                    .variants
                    .iter()
                    .map(|variant| SceneVariant {
                        id: variant_id(variant.id),
                        scene_id: scene_id(scene.id),
                        ordinal: variant.ordinal,
                        content: variant.content.clone(),
                        direction: variant.direction.clone(),
                        revision: Revision::INITIAL,
                        created_at: variant.created_at,
                        updated_at: variant.created_at,
                    })
                    .collect(),
            })
        })
        .transpose()?;
    Ok(lettuce_characters::CreateGroupPlan {
        group: lettuce_characters::GroupProfile {
            id: destination_group,
            status: candidate.status,
            name: candidate.name.clone(),
            persona,
            speaker_selection: candidate.speaker_selection,
            memory_policy: candidate.memory_policy,
            disable_character_lorebooks: candidate.disable_character_lorebooks,
            time_awareness: false,
            disable_character_notes: false,
            companion_mode: false,
            group_roleplay_prompt_id: prompt(&candidate.group_roleplay_prompt_source_id)
                .or(prompt(&candidate.group_conversation_prompt_source_id)),
            presentation: candidate.chat_appearance.clone(),
            presentation_overrides: None,
            members,
            starting_scene_id: candidate
                .starting_scene
                .as_ref()
                .map(|scene| scene_id(scene.id)),
            background_asset_id: candidate
                .background
                .as_ref()
                .map(|_| asset(LegacyMediaUse::GroupBackground { group_id }))
                .transpose()?,
            revision: Revision::INITIAL,
            created_at: candidate.created_at,
            updated_at: candidate.updated_at,
        },
        starting_scene,
    })
}

fn materialize_conversations(
    database: &Database,
    request: lettuce_transfer::LegacyDirectConversationMaterializationRequest,
    stage: LegacyImportStage,
    previous: LegacyImportStage,
) -> Result<LegacyImportStageReceipt, LegacyImportRepositoryError> {
    let mut connection = database
        .connection()
        .map_err(|_| LegacyImportRepositoryError::Storage)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| LegacyImportRepositoryError::Storage)?;
    let record_count = u64::try_from(request.conversations.len())
        .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
    if let StageStart::Replayed(receipt) = start_stage(
        &transaction,
        request.run_id,
        (&request.plan_fingerprint, &request.source_fingerprint),
        stage,
        record_count,
        Some(previous),
    )? {
        transaction
            .commit()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        return Ok(receipt);
    }
    let mut companion_chats = Vec::new();
    let mut group_chats = Vec::new();
    for record in request.conversations {
        companion_chats.extend(
            record
                .companion
                .iter()
                .map(|companion| companion.owner.conversation_id),
        );
        let conversation_id = record.history.aggregate.conversation.id;
        if matches!(
            record.history.aggregate.conversation.kind,
            lettuce_conversations::ConversationKind::Group(_)
        ) {
            group_chats.push(conversation_id);
        }
        let operation = lettuce_conversations::OperationToken {
            key: lettuce_conversations::IdempotencyKey::new(format!(
                "legacy-import.{}.{conversation_id}",
                request.run_id
            ))
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?,
            request_digest: request.source_fingerprint.clone(),
        };
        crate::conversation::conversation_history_writer::insert_historical_conversation(
            &transaction,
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
                companion: record.companion.as_ref(),
            },
        )
        .map_err(|error| match error {
            lettuce_conversations::ConversationRepositoryError::Conflict => {
                LegacyImportRepositoryError::Conflict
            }
            lettuce_conversations::ConversationRepositoryError::Invalid(_)
            | lettuce_conversations::ConversationRepositoryError::ArtifactReference(_) => {
                LegacyImportRepositoryError::InvalidInput
            }
            _ => LegacyImportRepositoryError::Storage,
        })?;
        let live = record
            .companion
            .iter()
            .map(|companion| {
                (
                    companion.owner.conversation_id,
                    (companion.owner, companion.initial.clone()),
                )
            })
            .collect();
        crate::conversation::companion_log_transfer::rebuild_log_from_turn_effects_in(
            &transaction,
            &record.companion_effects,
            &live,
            &std::collections::HashSet::new(),
        )
        .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        for stats in &record.generation_stats {
            if !stats.summary.is_object() {
                return Err(LegacyImportRepositoryError::InvalidInput);
            }
            transaction
                .execute(
                    "INSERT OR IGNORE INTO llm_generation_metrics
                        (id, created_at, model_path, summary_json, samples_json, message_stats_only)
                     VALUES (?1, ?2, NULL, ?3, '[]', 1)",
                    params![
                        stats.attempt_id.to_string(),
                        stats.created_at.get(),
                        stats.summary.to_string(),
                    ],
                )
                .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        }
    }
    if !companion_chats.is_empty() || !group_chats.is_empty() || !request.companion_pools.is_empty()
    {
        hand_out_shared_state(
            &transaction,
            &companion_chats,
            &group_chats,
            &request.companion_souls,
            &request.companion_pools,
            request.completed_at,
        )?;
    }
    for note in &request.scheduled_notes {
        crate::memory::scheduled_note_adapter::insert_note_in(&transaction, note)
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
    }
    insert_stage_result(
        &transaction,
        request.run_id,
        stage,
        record_count,
        request.completed_at,
    )?;
    let receipt = load_stage_receipt(&transaction, request.run_id, stage)?
        .ok_or(LegacyImportRepositoryError::Storage)?;
    transaction
        .commit()
        .map_err(|_| LegacyImportRepositoryError::Storage)?;
    Ok(receipt)
}

/// The old app shared a companion's Soul and memory across its chats: each imported chat takes its share, and the staged originals go.
fn hand_out_shared_state(
    transaction: &rusqlite::Transaction<'_>,
    companion_chats: &[lettuce_types::ConversationId],
    group_chats: &[lettuce_types::ConversationId],
    souls: &[(
        lettuce_types::CharacterId,
        Vec<lettuce_companions::SoulFact>,
    )],
    pools: &[lettuce_transfer::LegacyCompanionPool],
    completed_at: lettuce_types::TimestampMillis,
) -> Result<(), LegacyImportRepositoryError> {
    let staging = crate::companion_pool_retirement::PoolStaging::open(transaction)
        .map_err(|_| LegacyImportRepositoryError::Storage)?;
    let chats = serde_json::to_string(
        &companion_chats
            .iter()
            .chain(group_chats)
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
    )
    .map_err(|_| LegacyImportRepositoryError::Storage)?;
    let companions = transaction
        .prepare(
            "SELECT DISTINCT character.id
               FROM conversation_participants member
               JOIN characters character ON character.id = member.source_id
              WHERE member.conversation_id IN (SELECT value FROM json_each(?1))
                AND member.role = 'character' AND member.source_kind = 'character'
                AND character.interaction_mode = 'companion'
              ORDER BY character.id",
        )
        .and_then(|mut statement| {
            statement
                .query_map([&chats], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|_| LegacyImportRepositoryError::Storage)?;
    for id in companions {
        let id = id
            .parse()
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let character = crate::catalog::character_adapter::load_character_details(transaction, id)
            .map_err(|_| LegacyImportRepositoryError::Storage)?
            .ok_or(LegacyImportRepositoryError::Storage)?
            .character;
        crate::companion::soul_adapter::stage_retired_character_baseline_in(
            transaction,
            id,
            character.defaults.companion_soul.as_ref(),
            character.created_at,
        )
        .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
    }
    for (character_id, facts) in souls {
        crate::companion::soul_adapter::stage_retired_character_soul_in(
            transaction,
            *character_id,
            facts,
            completed_at,
        )
        .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
    }
    for pool in pools {
        staging
            .insert_pool(
                transaction,
                pool.character_id,
                &pool.space.snapshot,
                Some(&pool.space),
                &pool.projections,
            )
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        for cursor in &pool.cursors {
            transaction
                .execute(
                    "INSERT INTO memory_synced_cursors (conversation_id, branch_id, window_end)
                     VALUES (?1, ?2, ?3)",
                    params![
                        cursor.conversation_id.to_string(),
                        cursor.branch_id.to_string(),
                        to_i64(cursor.window_end)?
                    ],
                )
                .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
        }
    }
    for conversation_id in companion_chats {
        crate::companion_chat_state_migration::adopt_shared_in(transaction, *conversation_id)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
    }
    for conversation_id in group_chats {
        crate::group_companion_chat_state_migration::adopt_shared_in(transaction, *conversation_id)
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
    }
    // A chat imported without memory of its own still takes the companion's along.
    crate::companion_memory_run_rehang_migration::rehang_restored_in(transaction)
        .map_err(|_| LegacyImportRepositoryError::Storage)?;
    staging
        .close(transaction)
        .map_err(|_| LegacyImportRepositoryError::Storage)
}

type HeldLlmMetric = (i64, Option<String>, String, String);

/// The id each legacy metrics row is stored under, in request order.
fn legacy_llm_metric_ids(
    transaction: &Transaction<'_>,
    metrics: &[lettuce_transfer::LegacyLlmMetricImport],
) -> Result<Vec<String>, LegacyImportRepositoryError> {
    let wanted = metrics
        .iter()
        .filter_map(|entry| entry.message_id.map(|id| id.to_string()))
        .collect::<BTreeSet<_>>();
    let mut attempts = BTreeMap::<String, Vec<String>>::new();
    if !wanted.is_empty() {
        let mut statement = transaction
            .prepare(
                "SELECT message.id, candidate.attempt_id
                 FROM conversation_messages message
                 JOIN conversation_message_candidates candidate
                   ON candidate.conversation_id = message.conversation_id
                  AND candidate.id = message.active_candidate_id
                  AND candidate.message_id = message.id
                 WHERE message.active_candidate_id IS NOT NULL",
            )
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| LegacyImportRepositoryError::Storage)?;
        for row in rows {
            let (message_id, attempt_id) = row.map_err(|_| LegacyImportRepositoryError::Storage)?;
            if wanted.contains(&message_id) {
                attempts.entry(message_id).or_default().push(attempt_id);
            }
        }
    }
    choose_llm_metric_ids(metrics, &attempts, |id| {
        transaction
            .query_row(
                "SELECT created_at, model_path, summary_json, samples_json
                 FROM llm_generation_metrics WHERE id = ?1 AND message_stats_only = 0",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(|_| LegacyImportRepositoryError::Storage)
    })
}

/// Keeps each row's legacy id except for the newest row of each message with
/// exactly one selected-candidate attempt: that row takes the attempt id,
/// unless a different row already holds it (in the table or in this import).
/// The message's imported speed stats do not hold it: the full row replaces
/// them.
fn choose_llm_metric_ids(
    metrics: &[lettuce_transfer::LegacyLlmMetricImport],
    attempts: &BTreeMap<String, Vec<String>>,
    mut held: impl FnMut(&str) -> Result<Option<HeldLlmMetric>, LegacyImportRepositoryError>,
) -> Result<Vec<String>, LegacyImportRepositoryError> {
    let mut ids = metrics
        .iter()
        .map(|entry| entry.metric.id.clone())
        .collect::<Vec<_>>();
    let mut newest = BTreeMap::<String, usize>::new();
    for (index, entry) in metrics.iter().enumerate() {
        let Some(message_id) = entry.message_id else {
            continue;
        };
        let key = (entry.metric.created_at, &entry.metric.id);
        newest
            .entry(message_id.to_string())
            .and_modify(|current| {
                let kept = &metrics[*current].metric;
                if key > (kept.created_at, &kept.id) {
                    *current = index;
                }
            })
            .or_insert(index);
    }
    let mut taken = ids.iter().cloned().collect::<BTreeSet<_>>();
    for (message_id, index) in newest {
        let Some([attempt_id]) = attempts.get(&message_id).map(Vec::as_slice) else {
            continue;
        };
        let metric = &metrics[index].metric;
        let same_row = held(attempt_id)?.is_none_or(|held| {
            held == (
                metric.created_at,
                metric.model_path.clone(),
                metric.summary_json.clone(),
                metric.samples_json.clone(),
            )
        });
        if same_row && taken.insert(attempt_id.clone()) {
            ids[index].clone_from(attempt_id);
        }
    }
    Ok(ids)
}

pub(crate) const fn stage_name(stage: LegacyImportStage) -> &'static str {
    match stage {
        LegacyImportStage::Characters => "characters",
        LegacyImportStage::Groups => "groups",
        LegacyImportStage::Audio => "audio",
        LegacyImportStage::Settings => "settings",
        LegacyImportStage::DirectConversations => "direct_conversations",
        LegacyImportStage::GroupConversations => "group_conversations",
        LegacyImportStage::UsageRecords => "usage_records",
        LegacyImportStage::CreationHelper => "creation_helper",
        LegacyImportStage::Images => "images",
        LegacyImportStage::LlmMetrics => "llm_metrics",
    }
}

fn load_stage_receipt(
    transaction: &Transaction<'_>,
    run_id: LegacyImportRunId,
    stage: LegacyImportStage,
) -> Result<Option<LegacyImportStageReceipt>, LegacyImportRepositoryError> {
    transaction
        .query_row(
            "SELECT record_count,completed_at FROM legacy_import_stage_results WHERE run_id=?1 AND stage=?2",
            params![run_id.to_string(), stage_name(stage)],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()
        .map_err(|_| LegacyImportRepositoryError::Storage)?
        .map(|(record_count, completed_at)| {
            Ok(LegacyImportStageReceipt {
                run_id,
                stage,
                record_count: u64::try_from(record_count)
                    .map_err(|_| LegacyImportRepositoryError::Storage)?,
                completed_at: TimestampMillis::new(completed_at),
                replayed: false,
            })
        })
        .transpose()
}

fn insert_stage_result(
    transaction: &Transaction<'_>,
    run_id: LegacyImportRunId,
    stage: LegacyImportStage,
    record_count: u64,
    completed_at: TimestampMillis,
) -> Result<(), LegacyImportRepositoryError> {
    transaction
        .execute(
            "INSERT INTO legacy_import_stage_results (run_id,stage,record_count,completed_at) VALUES (?1,?2,?3,?4)",
            params![
                run_id.to_string(),
                stage_name(stage),
                i64::try_from(record_count).map_err(|_| LegacyImportRepositoryError::InvalidInput)?,
                completed_at.get()
            ],
        )
        .map_err(|_| LegacyImportRepositoryError::Conflict)?;
    Ok(())
}

fn load_receipt(
    transaction: &Transaction<'_>,
    run_id: LegacyImportRunId,
) -> Result<Option<LegacyImportReceipt>, LegacyImportRepositoryError> {
    transaction
        .query_row(
            "SELECT persona_count,lorebook_count,lorebook_entry_count,completed_at FROM legacy_import_results WHERE run_id=?1",
            [run_id.to_string()],
            |row| {
                Ok(LegacyImportReceipt {
                    run_id,
                    persona_count: u64::try_from(row.get::<_, i64>(0)?)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    lorebook_count: u64::try_from(row.get::<_, i64>(1)?)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    lorebook_entry_count: u64::try_from(row.get::<_, i64>(2)?)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    completed_at: TimestampMillis::new(row.get(3)?),
                    replayed: false,
                })
            },
        )
        .optional()
        .map_err(|_| LegacyImportRepositoryError::Storage)
}

fn load_provider_model_receipt(
    transaction: &Transaction<'_>,
    run_id: LegacyImportRunId,
) -> Result<Option<LegacyProviderModelReceipt>, LegacyImportRepositoryError> {
    transaction
        .query_row(
            "SELECT provider_account_count,model_profile_count,prompt_count,completed_at FROM legacy_import_provider_model_results WHERE run_id=?1",
            [run_id.to_string()],
            |row| {
                Ok(LegacyProviderModelReceipt {
                    run_id,
                    provider_account_count: u64::try_from(row.get::<_, i64>(0)?)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    model_profile_count: u64::try_from(row.get::<_, i64>(1)?)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    prompt_count: u64::try_from(row.get::<_, i64>(2)?)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    completed_at: TimestampMillis::new(row.get(3)?),
                    replayed: false,
                })
            },
        )
        .optional()
        .map_err(|_| LegacyImportRepositoryError::Storage)
}

fn load_asr_receipt(
    transaction: &Transaction<'_>,
    run_id: LegacyImportRunId,
) -> Result<Option<LegacyAsrReceipt>, LegacyImportRepositoryError> {
    transaction
        .query_row(
            "SELECT vocabulary_count,correction_count,ignored_suggestion_count,voice_example_count,completed_at FROM legacy_import_asr_results WHERE run_id=?1",
            [run_id.to_string()],
            |row| {
                Ok(LegacyAsrReceipt {
                    run_id,
                    vocabulary_count: u64::try_from(row.get::<_, i64>(0)?)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    correction_count: u64::try_from(row.get::<_, i64>(1)?)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    ignored_suggestion_count: u64::try_from(row.get::<_, i64>(2)?)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    voice_example_count: u64::try_from(row.get::<_, i64>(3)?)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    completed_at: TimestampMillis::new(row.get(4)?),
                    replayed: false,
                })
            },
        )
        .optional()
        .map_err(|_| LegacyImportRepositoryError::Storage)
}

fn legacy_timestamp(
    transaction: &Transaction<'_>,
    value: &str,
) -> Result<TimestampMillis, LegacyImportRepositoryError> {
    let seconds = transaction
        .query_row("SELECT unixepoch(?1)", [value], |row| {
            row.get::<_, Option<i64>>(0)
        })
        .map_err(|_| LegacyImportRepositoryError::Storage)?;
    if seconds.is_none() {
        tracing::warn!("a speech learning date could not be read");
    }
    Ok(TimestampMillis::new(
        seconds.unwrap_or_default().saturating_mul(1_000),
    ))
}

fn to_i64(value: u64) -> Result<i64, LegacyImportRepositoryError> {
    i64::try_from(value).map_err(|_| LegacyImportRepositoryError::InvalidInput)
}

fn validate_asr_sources(
    request: &LegacyAsrMaterializationRequest,
    assignments: &AssignmentMaps,
) -> Result<(), LegacyImportRepositoryError> {
    let vocabulary = request
        .asr
        .vocabulary
        .iter()
        .map(|candidate| candidate.source_id)
        .collect::<Vec<_>>();
    let corrections = request
        .asr
        .corrections
        .iter()
        .map(|candidate| candidate.source_id)
        .collect::<Vec<_>>();
    let ignored = request
        .asr
        .ignored_suggestions
        .iter()
        .map(|candidate| candidate.source_id)
        .collect::<Vec<_>>();
    let voice_examples = request
        .asr
        .voice_examples
        .iter()
        .map(|candidate| candidate.source_id)
        .collect::<Vec<_>>();
    let media = request
        .media
        .media
        .iter()
        .map(|candidate| {
            (
                candidate.relative_path.clone(),
                (candidate.byte_len, candidate.content_hash.clone()),
            )
        })
        .collect::<BTreeMap<_, _>>();
    if assignments
        .asr_vocabulary
        .keys()
        .copied()
        .collect::<Vec<_>>()
        != vocabulary
        || assignments
            .asr_corrections
            .keys()
            .copied()
            .collect::<Vec<_>>()
            != corrections
        || assignments.asr_ignored.keys().copied().collect::<Vec<_>>() != ignored
        || assignments
            .asr_voice_examples
            .keys()
            .copied()
            .collect::<Vec<_>>()
            != voice_examples
        || assignments.media.len() != media.len()
        || assignments
            .media
            .iter()
            .any(|(path, (_, byte_len, hash))| media.get(path) != Some(&(*byte_len, hash.clone())))
    {
        return Err(LegacyImportRepositoryError::Conflict);
    }
    Ok(())
}

fn completed_asr_audio(
    transaction: &Transaction<'_>,
    request: &LegacyAsrMaterializationRequest,
    assignments: &AssignmentMaps,
) -> Result<BTreeMap<i64, AssetId>, LegacyImportRepositoryError> {
    let mut assets = BTreeMap::new();
    for candidate in &request.media.media {
        let voice_ids = candidate
            .uses
            .iter()
            .filter_map(|media_use| match media_use {
                LegacyMediaUse::AsrVoiceExample { source_id } => Some(*source_id),
                _ => None,
            })
            .collect::<Vec<_>>();
        if voice_ids.is_empty() {
            continue;
        }
        if voice_ids.len() != candidate.uses.len() {
            return Err(LegacyImportRepositoryError::InvalidInput);
        }
        let (destination_id, byte_len, content_hash) = assignments
            .media
            .get(&candidate.relative_path)
            .ok_or(LegacyImportRepositoryError::Conflict)?;
        let completion =
            load_media_completion(transaction, request.run_id, &candidate.relative_path)?
                .ok_or(LegacyImportRepositoryError::Conflict)?;
        if completion.destination_asset_id != *destination_id
            || completion.byte_len != *byte_len
            || completion.content_hash != *content_hash
        {
            return Err(LegacyImportRepositoryError::Conflict);
        }
        for source_id in voice_ids {
            if assets.insert(source_id, *destination_id).is_some() {
                return Err(LegacyImportRepositoryError::Conflict);
            }
        }
    }
    if assets.keys().copied().collect::<Vec<_>>()
        != request
            .asr
            .voice_examples
            .iter()
            .map(|candidate| candidate.source_id)
            .collect::<Vec<_>>()
    {
        return Err(LegacyImportRepositoryError::Conflict);
    }
    Ok(assets)
}

fn validate_provider_model_sources(
    request: &LegacyProviderModelMaterializationRequest,
    assignments: &AssignmentMaps,
) -> Result<(), LegacyImportRepositoryError> {
    let provider_ids = request
        .provider_models
        .provider_accounts
        .iter()
        .map(|provider| provider.id)
        .collect::<Vec<_>>();
    let model_ids = request
        .provider_models
        .model_profiles
        .iter()
        .map(|model| model.id)
        .collect::<Vec<_>>();
    let secret_sources = request
        .provider_models
        .provider_accounts
        .iter()
        .flat_map(|provider| {
            provider.pending_secrets.iter().cloned().map(|secret| {
                LegacyImportProviderSecretSource {
                    provider_account_id: provider.id,
                    secret,
                }
            })
        })
        .collect::<Vec<_>>();
    let prompt_ids = request
        .prompts
        .prompts
        .iter()
        .map(|prompt| prompt.source_id.clone())
        .collect::<Vec<_>>();
    let mut expected_provider_ids = assignments.providers.keys().copied().collect::<Vec<_>>();
    let mut expected_model_ids = assignments.models.keys().copied().collect::<Vec<_>>();
    let expected_secret_sources = assignments.secrets.keys().cloned().collect::<Vec<_>>();
    let expected_prompt_ids = assignments.prompts.keys().cloned().collect::<Vec<_>>();
    let mut provider_ids = provider_ids;
    let mut model_ids = model_ids;
    let mut secret_sources = secret_sources;
    let mut prompt_ids = prompt_ids;
    provider_ids.sort_unstable();
    model_ids.sort_unstable();
    secret_sources.sort();
    prompt_ids.sort();
    expected_provider_ids.sort_unstable();
    expected_model_ids.sort_unstable();
    if provider_ids != expected_provider_ids
        || model_ids != expected_model_ids
        || secret_sources != expected_secret_sources
        || prompt_ids != expected_prompt_ids
        || has_duplicates(&provider_ids)
        || has_duplicates(&model_ids)
        || has_duplicates(&secret_sources)
        || has_duplicates(&prompt_ids)
        || request.provider_models.model_profiles.iter().any(|model| {
            !assignments
                .providers
                .contains_key(&model.provider_account_id)
        })
        || request
            .provider_models
            .default_provider_account_id
            .is_some_and(|id| !assignments.providers.contains_key(&id))
        || request
            .provider_models
            .default_model_profile_id
            .is_some_and(|id| !assignments.models.contains_key(&id))
    {
        return Err(LegacyImportRepositoryError::Conflict);
    }
    Ok(())
}

fn normalize_sources(sources: &mut LegacyImportSources) -> Result<(), LegacyImportRepositoryError> {
    sources.provider_account_ids.sort_unstable();
    sources.model_profile_ids.sort_unstable();
    sources.prompt_ids.sort();
    sources.provider_secrets.sort();
    sources.persona_ids.sort_unstable();
    sources.lorebook_ids.sort_unstable();
    sources.lorebook_entry_ids.sort_unstable();
    sources.asr_vocabulary_ids.sort_unstable();
    sources.asr_correction_ids.sort_unstable();
    sources.asr_ignored_suggestion_ids.sort_unstable();
    sources.asr_voice_example_ids.sort_unstable();
    sources.media.sort();
    if has_duplicates(&sources.provider_account_ids)
        || has_duplicates(&sources.model_profile_ids)
        || has_duplicates(&sources.prompt_ids)
        || has_duplicates(&sources.provider_secrets)
        || has_duplicates(&sources.lorebook_ids)
        || has_duplicates(&sources.lorebook_entry_ids)
        || has_duplicates(&sources.asr_vocabulary_ids)
        || has_duplicates(&sources.asr_correction_ids)
        || has_duplicates(&sources.asr_ignored_suggestion_ids)
        || has_duplicates(&sources.asr_voice_example_ids)
        || sources.asr_vocabulary_ids.iter().any(|id| *id <= 0)
        || sources.asr_correction_ids.iter().any(|id| *id <= 0)
        || sources.asr_ignored_suggestion_ids.iter().any(|id| *id <= 0)
        || sources.asr_voice_example_ids.iter().any(|id| *id <= 0)
        || has_duplicates(&sources.media)
        || sources.media.iter().any(|source| {
            !valid_media_path(&source.relative_path) || i64::try_from(source.byte_len).is_err()
        })
        || sources.provider_secrets.iter().any(|source| {
            sources
                .provider_account_ids
                .binary_search(&source.provider_account_id)
                .is_err()
        })
    {
        return Err(LegacyImportRepositoryError::InvalidInput);
    }
    Ok(())
}

fn has_duplicates<T: PartialEq>(values: &[T]) -> bool {
    values.windows(2).any(|pair| pair[0] == pair[1])
}

fn valid_media_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_MEDIA_PATH_BYTES
        && !path.starts_with('/')
        && !path.contains('\\')
        && path
            .split('/')
            .all(|component| !component.is_empty() && component != "." && component != "..")
}

fn insert_assignments(
    transaction: &Transaction<'_>,
    run_id: LegacyImportRunId,
    sources: &LegacyImportSources,
) -> Result<(), LegacyImportRepositoryError> {
    for source_id in &sources.provider_account_ids {
        insert_assignment(
            transaction,
            run_id,
            "provider_account",
            &source_id.to_string(),
            "",
            lettuce_transfer::LegacyIdScope
                .source("provider_account", &source_id.to_string())
                .to_string(),
            Some(
                lettuce_transfer::LegacyIdScope
                    .source("secret_owner", &source_id.to_string())
                    .to_string(),
            ),
        )?;
    }
    for source_id in &sources.model_profile_ids {
        insert_assignment(
            transaction,
            run_id,
            "model_profile",
            &source_id.to_string(),
            "",
            lettuce_transfer::LegacyIdScope
                .source("model_profile", &source_id.to_string())
                .to_string(),
            None,
        )?;
    }
    for source_id in &sources.prompt_ids {
        let destination = if sources.built_in_prompt_ids.contains(source_id) {
            crate::catalog::prompt_adapter::built_in_document_id(source_id).to_string()
        } else {
            lettuce_transfer::LegacyIdScope
                .source("prompt", source_id)
                .to_string()
        };
        insert_assignment(
            transaction,
            run_id,
            "prompt",
            source_id,
            "",
            destination,
            None,
        )?;
    }
    for source in &sources.provider_secrets {
        let (source_kind, source_detail) = match &source.secret {
            LegacyPendingProviderSecret::ApiKey => ("provider_api_key", ""),
            LegacyPendingProviderSecret::Header { name } => {
                ("provider_secret_header", name.as_str())
            }
            LegacyPendingProviderSecret::SproutApiKey => ("provider_sprout_api_key", ""),
        };
        insert_assignment(
            transaction,
            run_id,
            source_kind,
            &source.provider_account_id.to_string(),
            source_detail,
            SecretRef::new().to_string(),
            None,
        )?;
    }
    for source_id in &sources.persona_ids {
        insert_assignment(
            transaction,
            run_id,
            "persona",
            &source_id.to_string(),
            "",
            lettuce_transfer::LegacyIdScope
                .source("persona", &source_id.to_string())
                .to_string(),
            None,
        )?;
    }
    for source_id in &sources.lorebook_ids {
        insert_assignment(
            transaction,
            run_id,
            "lorebook",
            &source_id.to_string(),
            "",
            lettuce_transfer::LegacyIdScope
                .source("lorebook", &source_id.to_string())
                .to_string(),
            None,
        )?;
    }
    for source_id in &sources.lorebook_entry_ids {
        insert_assignment(
            transaction,
            run_id,
            "lorebook_entry",
            &source_id.to_string(),
            "",
            lettuce_transfer::LegacyIdScope
                .source("lorebook_entry", &source_id.to_string())
                .to_string(),
            None,
        )?;
    }
    for source_id in &sources.asr_vocabulary_ids {
        insert_assignment(
            transaction,
            run_id,
            "asr_vocabulary",
            &source_id.to_string(),
            "",
            lettuce_transfer::LegacyIdScope
                .source("asr_vocabulary", &source_id.to_string())
                .to_string(),
            None,
        )?;
    }
    for source_id in &sources.asr_correction_ids {
        insert_assignment(
            transaction,
            run_id,
            "asr_correction",
            &source_id.to_string(),
            "",
            lettuce_transfer::LegacyIdScope
                .source("asr_correction", &source_id.to_string())
                .to_string(),
            None,
        )?;
    }
    for source_id in &sources.asr_ignored_suggestion_ids {
        insert_assignment(
            transaction,
            run_id,
            "asr_ignored_suggestion",
            &source_id.to_string(),
            "",
            lettuce_transfer::LegacyIdScope
                .source("asr_ignored_suggestion", &source_id.to_string())
                .to_string(),
            None,
        )?;
    }
    for source_id in &sources.asr_voice_example_ids {
        insert_assignment(
            transaction,
            run_id,
            "asr_voice_example",
            &source_id.to_string(),
            "",
            lettuce_transfer::LegacyIdScope
                .source("asr_voice_example", &source_id.to_string())
                .to_string(),
            None,
        )?;
    }
    for source in &sources.media {
        insert_media_assignment(
            transaction,
            run_id,
            &source.relative_path,
            lettuce_transfer::LegacyIdScope
                .source("media", &source.relative_path)
                .to_string(),
            source.byte_len,
            &source.content_hash,
        )?;
    }
    Ok(())
}

fn insert_assignment(
    transaction: &Transaction<'_>,
    run_id: LegacyImportRunId,
    source_kind: &str,
    source_key: &str,
    source_detail: &str,
    destination_id: String,
    auxiliary_id: Option<String>,
) -> Result<(), LegacyImportRepositoryError> {
    transaction
        .execute(
            "INSERT INTO legacy_import_assignments (run_id,source_kind,source_key,source_detail,destination_id,auxiliary_id,expected_byte_len,expected_content_hash) VALUES (?1,?2,?3,?4,?5,?6,NULL,NULL)",
            params![run_id.to_string(), source_kind, source_key, source_detail, destination_id, auxiliary_id],
        )
        .map_err(|_| LegacyImportRepositoryError::Storage)?;
    Ok(())
}

fn insert_media_assignment(
    transaction: &Transaction<'_>,
    run_id: LegacyImportRunId,
    source_key: &str,
    destination_id: String,
    byte_len: u64,
    content_hash: &ContentHash,
) -> Result<(), LegacyImportRepositoryError> {
    transaction
        .execute(
            "INSERT INTO legacy_import_assignments (run_id,source_kind,source_key,source_detail,destination_id,auxiliary_id,expected_byte_len,expected_content_hash) VALUES (?1,'media',?2,'',?3,NULL,?4,?5)",
            params![
                run_id.to_string(),
                source_key,
                destination_id,
                i64::try_from(byte_len).map_err(|_| LegacyImportRepositoryError::InvalidInput)?,
                content_hash.as_str(),
            ],
        )
        .map_err(|_| LegacyImportRepositoryError::Storage)?;
    Ok(())
}

fn load_admission(
    transaction: &Transaction<'_>,
    run_id: LegacyImportRunId,
) -> Result<Option<LegacyImportAdmission>, LegacyImportRepositoryError> {
    let row = transaction
        .query_row(
            "SELECT source_schema_version,inventory_fingerprint,plan_fingerprint,status,admitted_at,source_fingerprint FROM legacy_import_runs WHERE id=?1",
            [run_id.to_string()],
            |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )
        .optional()
        .map_err(|_| LegacyImportRepositoryError::Storage)?;
    let Some((source_schema_version, inventory, plan, status, admitted_at, source)) = row else {
        return Ok(None);
    };
    Ok(Some(LegacyImportAdmission {
        run_id,
        source_schema_version,
        inventory_fingerprint: ContentHash::parse(inventory)
            .map_err(|_| LegacyImportRepositoryError::Storage)?,
        plan_fingerprint: ContentHash::parse(plan)
            .map_err(|_| LegacyImportRepositoryError::Storage)?,
        source_fingerprint: source
            .map(ContentHash::parse)
            .transpose()
            .map_err(|_| LegacyImportRepositoryError::Storage)?,
        status: parse_status(&status)?,
        assignments: load_assignments(transaction, run_id)?,
        skips: load_skips(transaction, run_id)?,
        admitted_at: TimestampMillis::new(admitted_at),
        replayed: false,
    }))
}

fn skip_kind_name(kind: lettuce_transfer::LegacyImportSkipKind) -> &'static str {
    match kind {
        lettuce_transfer::LegacyImportSkipKind::SettingsDefaultProviderAccount => {
            "settings_default_provider_account"
        }
        lettuce_transfer::LegacyImportSkipKind::SettingsDefaultModelProfile => {
            "settings_default_model_profile"
        }
        lettuce_transfer::LegacyImportSkipKind::PersonaAvatar => "persona_avatar",
        lettuce_transfer::LegacyImportSkipKind::PersonaDesignReference => {
            "persona_design_reference"
        }
        lettuce_transfer::LegacyImportSkipKind::LorebookAvatar => "lorebook_avatar",
        lettuce_transfer::LegacyImportSkipKind::PersonaLorebookBinding => {
            "persona_lorebook_binding"
        }
        lettuce_transfer::LegacyImportSkipKind::LorebookEntryKeyword => "lorebook_entry_keyword",
        lettuce_transfer::LegacyImportSkipKind::LegacyValue => "legacy_value",
        lettuce_transfer::LegacyImportSkipKind::ModelReference => "model_reference",
        lettuce_transfer::LegacyImportSkipKind::PromptReference => "prompt_reference",
        lettuce_transfer::LegacyImportSkipKind::SceneReference => "scene_reference",
        lettuce_transfer::LegacyImportSkipKind::ChatTemplateReference => "chat_template_reference",
        lettuce_transfer::LegacyImportSkipKind::LorebookReference => "lorebook_reference",
        lettuce_transfer::LegacyImportSkipKind::CharacterReference => "character_reference",
        lettuce_transfer::LegacyImportSkipKind::PersonaReference => "persona_reference",
        lettuce_transfer::LegacyImportSkipKind::MessageVariantReference => {
            "message_variant_reference"
        }
        lettuce_transfer::LegacyImportSkipKind::ModelProfile => "model_profile",
        lettuce_transfer::LegacyImportSkipKind::GroupProfile => "group_profile",
        lettuce_transfer::LegacyImportSkipKind::GroupReference => "group_reference",
        lettuce_transfer::LegacyImportSkipKind::CharacterMedia => "character_media",
        lettuce_transfer::LegacyImportSkipKind::GroupMedia => "group_media",
        lettuce_transfer::LegacyImportSkipKind::VoiceReference => "voice_reference",
        lettuce_transfer::LegacyImportSkipKind::SessionLink => "session_link",
        lettuce_transfer::LegacyImportSkipKind::MessageConflict => "message_conflict",
    }
}

fn skip_reason_name(reason: lettuce_transfer::LegacyImportSkipReason) -> &'static str {
    match reason {
        lettuce_transfer::LegacyImportSkipReason::MissingProviderAccount => {
            "missing_provider_account"
        }
        lettuce_transfer::LegacyImportSkipReason::MissingModelProfile => "missing_model_profile",
        lettuce_transfer::LegacyImportSkipReason::MissingMediaFile => "missing_media_file",
        lettuce_transfer::LegacyImportSkipReason::MissingLorebook => "missing_lorebook",
        lettuce_transfer::LegacyImportSkipReason::InvalidRegex => "invalid_regex",
        lettuce_transfer::LegacyImportSkipReason::MalformedLegacyValue => "malformed_legacy_value",
        lettuce_transfer::LegacyImportSkipReason::UnknownLegacyValue => "unknown_legacy_value",
        lettuce_transfer::LegacyImportSkipReason::MissingPrompt => "missing_prompt",
        lettuce_transfer::LegacyImportSkipReason::MissingScene => "missing_scene",
        lettuce_transfer::LegacyImportSkipReason::MissingSceneVariant => "missing_scene_variant",
        lettuce_transfer::LegacyImportSkipReason::MissingChatTemplate => "missing_chat_template",
        lettuce_transfer::LegacyImportSkipReason::MissingCharacter => "missing_character",
        lettuce_transfer::LegacyImportSkipReason::MissingPersona => "missing_persona",
        lettuce_transfer::LegacyImportSkipReason::MissingMessageVariant => {
            "missing_message_variant"
        }
        lettuce_transfer::LegacyImportSkipReason::UndersizedGroup => "undersized_group",
        lettuce_transfer::LegacyImportSkipReason::MissingGroup => "missing_group",
        lettuce_transfer::LegacyImportSkipReason::MissingUserVoice => "missing_user_voice",
        lettuce_transfer::LegacyImportSkipReason::IncompatibleReference => "incompatible_reference",
        lettuce_transfer::LegacyImportSkipReason::MissingSession => "missing_session",
        lettuce_transfer::LegacyImportSkipReason::MissingMessage => "missing_message",
        lettuce_transfer::LegacyImportSkipReason::NoForkPoint => "no_fork_point",
    }
}

fn load_skips(
    transaction: &Transaction<'_>,
    run_id: LegacyImportRunId,
) -> Result<Vec<lettuce_transfer::LegacyImportSkip>, LegacyImportRepositoryError> {
    let mut statement = transaction
        .prepare(
            "SELECT source_kind,source_key,reason FROM legacy_import_skips WHERE run_id=?1 ORDER BY source_kind,source_key",
        )
        .map_err(|_| LegacyImportRepositoryError::Storage)?;
    let rows = statement
        .query_map([run_id.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|_| LegacyImportRepositoryError::Storage)?;
    let mut skips = rows
        .map(|row| {
            let (kind, source_key, reason) =
                row.map_err(|_| LegacyImportRepositoryError::Storage)?;
            let kind = match kind.as_str() {
                "settings_default_provider_account" => {
                    lettuce_transfer::LegacyImportSkipKind::SettingsDefaultProviderAccount
                }
                "settings_default_model_profile" => {
                    lettuce_transfer::LegacyImportSkipKind::SettingsDefaultModelProfile
                }
                "persona_avatar" => lettuce_transfer::LegacyImportSkipKind::PersonaAvatar,
                "persona_design_reference" => {
                    lettuce_transfer::LegacyImportSkipKind::PersonaDesignReference
                }
                "lorebook_avatar" => lettuce_transfer::LegacyImportSkipKind::LorebookAvatar,
                "persona_lorebook_binding" => {
                    lettuce_transfer::LegacyImportSkipKind::PersonaLorebookBinding
                }
                "lorebook_entry_keyword" => {
                    lettuce_transfer::LegacyImportSkipKind::LorebookEntryKeyword
                }
                "legacy_value" => lettuce_transfer::LegacyImportSkipKind::LegacyValue,
                "model_reference" => lettuce_transfer::LegacyImportSkipKind::ModelReference,
                "prompt_reference" => lettuce_transfer::LegacyImportSkipKind::PromptReference,
                "scene_reference" => lettuce_transfer::LegacyImportSkipKind::SceneReference,
                "chat_template_reference" => {
                    lettuce_transfer::LegacyImportSkipKind::ChatTemplateReference
                }
                "lorebook_reference" => lettuce_transfer::LegacyImportSkipKind::LorebookReference,
                "character_reference" => lettuce_transfer::LegacyImportSkipKind::CharacterReference,
                "persona_reference" => lettuce_transfer::LegacyImportSkipKind::PersonaReference,
                "message_variant_reference" => {
                    lettuce_transfer::LegacyImportSkipKind::MessageVariantReference
                }
                "model_profile" => lettuce_transfer::LegacyImportSkipKind::ModelProfile,
                "group_profile" => lettuce_transfer::LegacyImportSkipKind::GroupProfile,
                "group_reference" => lettuce_transfer::LegacyImportSkipKind::GroupReference,
                "character_media" => lettuce_transfer::LegacyImportSkipKind::CharacterMedia,
                "group_media" => lettuce_transfer::LegacyImportSkipKind::GroupMedia,
                "voice_reference" => lettuce_transfer::LegacyImportSkipKind::VoiceReference,
                "session_link" => lettuce_transfer::LegacyImportSkipKind::SessionLink,
                "message_conflict" => lettuce_transfer::LegacyImportSkipKind::MessageConflict,
                _ => return Err(LegacyImportRepositoryError::Storage),
            };
            let reason = match reason.as_str() {
                "missing_provider_account" => {
                    lettuce_transfer::LegacyImportSkipReason::MissingProviderAccount
                }
                "missing_model_profile" => {
                    lettuce_transfer::LegacyImportSkipReason::MissingModelProfile
                }
                "missing_media_file" => lettuce_transfer::LegacyImportSkipReason::MissingMediaFile,
                "missing_lorebook" => lettuce_transfer::LegacyImportSkipReason::MissingLorebook,
                "invalid_regex" => lettuce_transfer::LegacyImportSkipReason::InvalidRegex,
                "malformed_legacy_value" => {
                    lettuce_transfer::LegacyImportSkipReason::MalformedLegacyValue
                }
                "unknown_legacy_value" => {
                    lettuce_transfer::LegacyImportSkipReason::UnknownLegacyValue
                }
                "missing_prompt" => lettuce_transfer::LegacyImportSkipReason::MissingPrompt,
                "missing_scene" => lettuce_transfer::LegacyImportSkipReason::MissingScene,
                "missing_scene_variant" => {
                    lettuce_transfer::LegacyImportSkipReason::MissingSceneVariant
                }
                "missing_chat_template" => {
                    lettuce_transfer::LegacyImportSkipReason::MissingChatTemplate
                }
                "missing_character" => lettuce_transfer::LegacyImportSkipReason::MissingCharacter,
                "missing_persona" => lettuce_transfer::LegacyImportSkipReason::MissingPersona,
                "missing_message_variant" => {
                    lettuce_transfer::LegacyImportSkipReason::MissingMessageVariant
                }
                "undersized_group" => lettuce_transfer::LegacyImportSkipReason::UndersizedGroup,
                "missing_group" => lettuce_transfer::LegacyImportSkipReason::MissingGroup,
                "missing_user_voice" => lettuce_transfer::LegacyImportSkipReason::MissingUserVoice,
                "incompatible_reference" => {
                    lettuce_transfer::LegacyImportSkipReason::IncompatibleReference
                }
                "missing_session" => lettuce_transfer::LegacyImportSkipReason::MissingSession,
                "missing_message" => lettuce_transfer::LegacyImportSkipReason::MissingMessage,
                "no_fork_point" => lettuce_transfer::LegacyImportSkipReason::NoForkPoint,
                _ => return Err(LegacyImportRepositoryError::Storage),
            };
            Ok(lettuce_transfer::LegacyImportSkip {
                kind,
                source_key,
                reason,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    skips.sort();
    Ok(skips)
}

fn parse_status(value: &str) -> Result<LegacyImportRunStatus, LegacyImportRepositoryError> {
    match value {
        "admitted" => Ok(LegacyImportRunStatus::Admitted),
        "importing" => Ok(LegacyImportRunStatus::Importing),
        "completed" => Ok(LegacyImportRunStatus::Completed),
        "partial" => Ok(LegacyImportRunStatus::Partial),
        "failed" => Ok(LegacyImportRunStatus::Failed),
        _ => Err(LegacyImportRepositoryError::Storage),
    }
}

fn load_media_completion(
    transaction: &rusqlite::Connection,
    run_id: LegacyImportRunId,
    relative_path: &str,
) -> Result<Option<LegacyImportMediaCompletion>, LegacyImportRepositoryError> {
    transaction
        .query_row(
            "SELECT destination_asset_id,blob_id,byte_len,content_hash,completed_at FROM legacy_import_media_completions WHERE run_id=?1 AND relative_path=?2",
            params![run_id.to_string(), relative_path],
            |row| {
                let byte_len = u64::try_from(row.get::<_, i64>(2)?)
                    .map_err(|_| rusqlite::Error::InvalidQuery)?;
                Ok(LegacyImportMediaCompletion {
                    run_id,
                    relative_path: relative_path.to_owned(),
                    destination_asset_id: parse_database_id(row.get(0)?)?,
                    blob_id: parse_database_id(row.get(1)?)?,
                    byte_len,
                    content_hash: ContentHash::parse(row.get::<_, String>(3)?)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                    completed_at: TimestampMillis::new(row.get(4)?),
                    replayed: false,
                })
            },
        )
        .optional()
        .map_err(|_| LegacyImportRepositoryError::Storage)
}

fn parse_database_id<T: FromStr>(value: String) -> Result<T, rusqlite::Error> {
    value.parse().map_err(|_| rusqlite::Error::InvalidQuery)
}

fn load_assignments(
    transaction: &Transaction<'_>,
    run_id: LegacyImportRunId,
) -> Result<Vec<LegacyImportAssignment>, LegacyImportRepositoryError> {
    let mut statement = transaction
        .prepare(
            "SELECT source_kind,source_key,source_detail,destination_id,auxiliary_id,expected_byte_len,expected_content_hash FROM legacy_import_assignments WHERE run_id=?1 ORDER BY CASE source_kind WHEN 'provider_account' THEN 1 WHEN 'model_profile' THEN 2 WHEN 'provider_api_key' THEN 3 WHEN 'provider_secret_header' THEN 4 WHEN 'provider_sprout_api_key' THEN 5 WHEN 'prompt' THEN 6 WHEN 'persona' THEN 7 WHEN 'lorebook' THEN 8 WHEN 'lorebook_entry' THEN 9 WHEN 'asr_vocabulary' THEN 10 WHEN 'asr_correction' THEN 11 WHEN 'asr_ignored_suggestion' THEN 12 WHEN 'asr_voice_example' THEN 13 ELSE 14 END,source_key,source_detail",
        )
        .map_err(|_| LegacyImportRepositoryError::Storage)?;
    statement
        .query_map([run_id.to_string()], |row| {
            let source_kind: String = row.get(0)?;
            let source_key: String = row.get(1)?;
            let source_detail: String = row.get(2)?;
            let destination_id: String = row.get(3)?;
            let auxiliary_id: Option<String> = row.get(4)?;
            let expected_byte_len: Option<i64> = row.get(5)?;
            let expected_content_hash: Option<String> = row.get(6)?;
            parse_assignment(
                &source_kind,
                source_key,
                source_detail,
                destination_id,
                auxiliary_id,
                expected_byte_len,
                expected_content_hash,
            )
            .map_err(|_| rusqlite::Error::InvalidQuery)
        })
        .map_err(|_| LegacyImportRepositoryError::Storage)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| LegacyImportRepositoryError::Storage)
}

fn parse_assignment(
    source_kind: &str,
    source_key: String,
    source_detail: String,
    destination_id: String,
    auxiliary_id: Option<String>,
    expected_byte_len: Option<i64>,
    expected_content_hash: Option<String>,
) -> Result<LegacyImportAssignment, LegacyImportRepositoryError> {
    match source_kind {
        "provider_account" => Ok(LegacyImportAssignment::ProviderAccount {
            legacy_id: ProviderAccountId::from_str(&source_key)
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
            destination_id: ProviderAccountId::from_str(&destination_id)
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
            secret_owner_id: SecretOwnerId::from_uuid(
                uuid::Uuid::parse_str(
                    auxiliary_id
                        .as_deref()
                        .ok_or(LegacyImportRepositoryError::Storage)?,
                )
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
            ),
        }),
        "model_profile" => Ok(LegacyImportAssignment::ModelProfile {
            legacy_id: ModelProfileId::from_str(&source_key)
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
            destination_id: ModelProfileId::from_str(&destination_id)
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
        }),
        "prompt" => Ok(LegacyImportAssignment::Prompt {
            legacy_id: source_key,
            destination_id: PromptDocumentId::from_str(&destination_id)
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
        }),
        "provider_api_key" => Ok(LegacyImportAssignment::ProviderSecret {
            source: LegacyImportProviderSecretSource {
                provider_account_id: ProviderAccountId::from_str(&source_key)
                    .map_err(|_| LegacyImportRepositoryError::Storage)?,
                secret: LegacyPendingProviderSecret::ApiKey,
            },
            destination_ref: SecretRef::from_uuid(
                uuid::Uuid::parse_str(&destination_id)
                    .map_err(|_| LegacyImportRepositoryError::Storage)?,
            ),
        }),
        "provider_sprout_api_key" => Ok(LegacyImportAssignment::ProviderSecret {
            source: LegacyImportProviderSecretSource {
                provider_account_id: ProviderAccountId::from_str(&source_key)
                    .map_err(|_| LegacyImportRepositoryError::Storage)?,
                secret: LegacyPendingProviderSecret::SproutApiKey,
            },
            destination_ref: SecretRef::from_uuid(
                uuid::Uuid::parse_str(&destination_id)
                    .map_err(|_| LegacyImportRepositoryError::Storage)?,
            ),
        }),
        "provider_secret_header" => Ok(LegacyImportAssignment::ProviderSecret {
            source: LegacyImportProviderSecretSource {
                provider_account_id: ProviderAccountId::from_str(&source_key)
                    .map_err(|_| LegacyImportRepositoryError::Storage)?,
                secret: LegacyPendingProviderSecret::Header {
                    name: HeaderName::new(source_detail)
                        .map_err(|_| LegacyImportRepositoryError::Storage)?,
                },
            },
            destination_ref: SecretRef::from_uuid(
                uuid::Uuid::parse_str(&destination_id)
                    .map_err(|_| LegacyImportRepositoryError::Storage)?,
            ),
        }),
        "persona" => Ok(LegacyImportAssignment::Persona {
            legacy_id: PersonaId::from_str(&source_key)
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
            destination_id: PersonaId::from_str(&destination_id)
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
        }),
        "lorebook" => Ok(LegacyImportAssignment::Lorebook {
            legacy_id: LorebookId::from_str(&source_key)
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
            destination_id: LorebookId::from_str(&destination_id)
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
        }),
        "lorebook_entry" => Ok(LegacyImportAssignment::LorebookEntry {
            legacy_id: LorebookEntryId::from_str(&source_key)
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
            destination_id: LorebookEntryId::from_str(&destination_id)
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
        }),
        "asr_vocabulary" => Ok(LegacyImportAssignment::AsrVocabulary {
            legacy_id: source_key
                .parse()
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
            destination_id: AsrVocabularyTermId::from_str(&destination_id)
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
        }),
        "asr_correction" => Ok(LegacyImportAssignment::AsrCorrection {
            legacy_id: source_key
                .parse()
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
            destination_id: AsrCorrectionId::from_str(&destination_id)
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
        }),
        "asr_ignored_suggestion" => Ok(LegacyImportAssignment::AsrIgnoredSuggestion {
            legacy_id: source_key
                .parse()
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
            destination_id: AsrIgnoredSuggestionId::from_str(&destination_id)
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
        }),
        "asr_voice_example" => Ok(LegacyImportAssignment::AsrVoiceExample {
            legacy_id: source_key
                .parse()
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
            destination_id: AsrVoiceExampleId::from_str(&destination_id)
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
        }),
        "media" => Ok(LegacyImportAssignment::Media {
            relative_path: source_key,
            destination_id: AssetId::from_str(&destination_id)
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
            byte_len: u64::try_from(expected_byte_len.ok_or(LegacyImportRepositoryError::Storage)?)
                .map_err(|_| LegacyImportRepositoryError::Storage)?,
            content_hash: ContentHash::parse(
                expected_content_hash.ok_or(LegacyImportRepositoryError::Storage)?,
            )
            .map_err(|_| LegacyImportRepositoryError::Storage)?,
        }),
        _ => Err(LegacyImportRepositoryError::Storage),
    }
}

fn assignment_sources(assignments: &[LegacyImportAssignment]) -> LegacyImportSources {
    let mut sources = LegacyImportSources {
        provider_account_ids: Vec::new(),
        model_profile_ids: Vec::new(),
        prompt_ids: Vec::new(),
        built_in_prompt_ids: Vec::new(),
        provider_secrets: Vec::new(),
        persona_ids: Vec::new(),
        lorebook_ids: Vec::new(),
        lorebook_entry_ids: Vec::new(),
        asr_vocabulary_ids: Vec::new(),
        asr_correction_ids: Vec::new(),
        asr_ignored_suggestion_ids: Vec::new(),
        asr_voice_example_ids: Vec::new(),
        media: Vec::new(),
    };
    for assignment in assignments {
        match assignment {
            LegacyImportAssignment::ProviderAccount { legacy_id, .. } => {
                sources.provider_account_ids.push(*legacy_id);
            }
            LegacyImportAssignment::ModelProfile { legacy_id, .. } => {
                sources.model_profile_ids.push(*legacy_id);
            }
            LegacyImportAssignment::Prompt {
                legacy_id,
                destination_id,
            } => {
                sources.prompt_ids.push(legacy_id.clone());
                if *destination_id
                    == crate::catalog::prompt_adapter::built_in_document_id(legacy_id)
                {
                    sources.built_in_prompt_ids.push(legacy_id.clone());
                }
            }
            LegacyImportAssignment::ProviderSecret { source, .. } => {
                sources.provider_secrets.push(source.clone());
            }
            LegacyImportAssignment::Persona { legacy_id, .. } => {
                sources.persona_ids.push(*legacy_id);
            }
            LegacyImportAssignment::Lorebook { legacy_id, .. } => {
                sources.lorebook_ids.push(*legacy_id);
            }
            LegacyImportAssignment::LorebookEntry { legacy_id, .. } => {
                sources.lorebook_entry_ids.push(*legacy_id);
            }
            LegacyImportAssignment::AsrVocabulary { legacy_id, .. } => {
                sources.asr_vocabulary_ids.push(*legacy_id);
            }
            LegacyImportAssignment::AsrCorrection { legacy_id, .. } => {
                sources.asr_correction_ids.push(*legacy_id);
            }
            LegacyImportAssignment::AsrIgnoredSuggestion { legacy_id, .. } => {
                sources.asr_ignored_suggestion_ids.push(*legacy_id);
            }
            LegacyImportAssignment::AsrVoiceExample { legacy_id, .. } => {
                sources.asr_voice_example_ids.push(*legacy_id);
            }
            LegacyImportAssignment::Media {
                relative_path,
                byte_len,
                content_hash,
                ..
            } => {
                sources.media.push(LegacyImportMediaSource {
                    relative_path: relative_path.clone(),
                    byte_len: *byte_len,
                    content_hash: content_hash.clone(),
                });
            }
        }
    }
    sources
}

#[cfg(test)]
mod tests {
    use std::fs;

    use lettuce_settings::HeaderName;
    use lettuce_transfer::{
        LEGACY_DATABASE_SCHEMA_VERSION, LegacyImportAdmissionRequest, LegacyImportAssignment,
        LegacyImportProviderSecretSource, LegacyImportRepository, LegacyImportRepositoryError,
        LegacyImportRunStatus, LegacyImportSources, LegacyPendingProviderSecret,
    };
    use lettuce_types::{
        ContentHash, LegacyImportRunId, LorebookEntryId, LorebookId, ModelProfileId, PersonaId,
        ProviderAccountId, TimestampMillis,
    };

    use crate::Database;

    fn database_path(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "lettuce-legacy-import-{label}-{}.sqlite3",
            LegacyImportRunId::new()
        ))
    }

    #[test]
    fn admission_seals_skips_and_replays_them() {
        use lettuce_transfer::{LegacyImportSkip, LegacyImportSkipKind, LegacyImportSkipReason};
        let database = Database::open_in_memory().expect("database");
        let run_id = LegacyImportRunId::new();
        let missing_provider = LegacyImportSkip {
            kind: LegacyImportSkipKind::SettingsDefaultProviderAccount,
            source_key: ProviderAccountId::new().to_string(),
            reason: LegacyImportSkipReason::MissingProviderAccount,
        };
        let missing_default = LegacyImportSkip {
            kind: LegacyImportSkipKind::SettingsDefaultModelProfile,
            source_key: ModelProfileId::new().to_string(),
            reason: LegacyImportSkipReason::MissingModelProfile,
        };
        let mut admitted_request = request(run_id);
        admitted_request.skips = vec![missing_default.clone(), missing_provider.clone()];
        let admitted = database
            .admit(admitted_request.clone())
            .expect("admit with skips");
        let mut expected = vec![missing_default, missing_provider.clone()];
        expected.sort();
        assert_eq!(admitted.skips, expected);
        let replay = database
            .admit(admitted_request.clone())
            .expect("replay with skips");
        assert!(replay.replayed);
        assert_eq!(replay.skips, expected);
        let mut changed = admitted_request;
        changed.skips = vec![missing_provider];
        assert_eq!(
            database.admit(changed),
            Err(LegacyImportRepositoryError::Conflict)
        );
        let connection = database.connection().expect("connection");
        assert!(
            connection
                .execute(
                    "DELETE FROM legacy_import_skips WHERE run_id=?1",
                    [run_id.to_string()]
                )
                .is_err()
        );
        assert!(
            connection
                .execute(
                    "UPDATE legacy_import_skips SET reason='missing_model_profile' WHERE run_id=?1",
                    [run_id.to_string()]
                )
                .is_err()
        );
    }

    fn request(run_id: LegacyImportRunId) -> LegacyImportAdmissionRequest {
        let provider_account_id = ProviderAccountId::new();
        LegacyImportAdmissionRequest {
            source_fingerprint: None,
            skips: Vec::new(),
            run_id,
            source_schema_version: LEGACY_DATABASE_SCHEMA_VERSION,
            inventory_fingerprint: ContentHash::parse("ab".repeat(32)).expect("inventory hash"),
            plan_fingerprint: ContentHash::parse("cd".repeat(32)).expect("plan hash"),
            sources: LegacyImportSources {
                provider_account_ids: vec![provider_account_id],
                model_profile_ids: vec![ModelProfileId::new()],
                prompt_ids: Vec::new(),
                built_in_prompt_ids: Vec::new(),
                provider_secrets: vec![
                    LegacyImportProviderSecretSource {
                        provider_account_id,
                        secret: LegacyPendingProviderSecret::Header {
                            name: HeaderName::new("x-alpha-key").expect("header name"),
                        },
                    },
                    LegacyImportProviderSecretSource {
                        provider_account_id,
                        secret: LegacyPendingProviderSecret::ApiKey,
                    },
                    LegacyImportProviderSecretSource {
                        provider_account_id,
                        secret: LegacyPendingProviderSecret::Header {
                            name: HeaderName::new("x-zeta-key").expect("header name"),
                        },
                    },
                ],
                persona_ids: vec![PersonaId::new()],
                lorebook_ids: vec![LorebookId::new()],
                lorebook_entry_ids: vec![LorebookEntryId::new()],
                asr_vocabulary_ids: vec![3],
                asr_correction_ids: vec![4],
                asr_ignored_suggestion_ids: vec![5],
                asr_voice_example_ids: vec![6],
                media: vec![lettuce_transfer::LegacyImportMediaSource {
                    relative_path: "images/avatar.png".to_owned(),
                    byte_len: 42,
                    content_hash: ContentHash::parse("12".repeat(32)).expect("media hash"),
                }],
            },
            admitted_at: TimestampMillis::new(100),
        }
    }

    #[test]
    fn entity_assignments_do_not_depend_on_source_fingerprint() {
        let path = database_path("source-independent");
        let database = Database::open(&path).expect("open database");
        let first_request = request(LegacyImportRunId::new());
        let mut second_request = first_request.clone();
        second_request.run_id = LegacyImportRunId::new();
        second_request.source_fingerprint =
            Some(ContentHash::parse("12".repeat(32)).expect("fingerprint"));
        database.admit(first_request.clone()).expect("first source");
        database
            .admit(second_request.clone())
            .expect("second source");
        let connection = database.connection().expect("database lock");
        let ids = |run: LegacyImportRunId| {
            let mut statement = connection.prepare("SELECT source_kind,source_key,destination_id FROM legacy_import_assignments WHERE run_id=?1 AND source_kind NOT IN ('provider_api_key','provider_secret_header','provider_sprout_api_key') ORDER BY source_kind,source_key").expect("statement");
            statement
                .query_map([run.to_string()], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .expect("rows")
                .collect::<Result<Vec<_>, _>>()
                .expect("ids")
        };
        assert_eq!(ids(first_request.run_id), ids(second_request.run_id));
        drop(connection);
        drop(database);
        fs::remove_file(path).expect("remove database");
    }

    #[test]
    fn admission_replays_assignments_and_conflicts_after_reopen() {
        let path = database_path("replay");
        let run_id = LegacyImportRunId::new();
        let original = request(run_id);
        let first_database = Database::open(&path).expect("open database");
        let first = first_database
            .admit(original.clone())
            .expect("admit import");
        assert_eq!(first.status, LegacyImportRunStatus::Admitted);
        assert!(!first.replayed);
        assert_eq!(first.assignments.len(), 13);
        assert!(first.assignments.iter().any(|assignment| matches!(
            assignment,
            LegacyImportAssignment::AsrVocabulary { legacy_id: 3, .. }
        )));
        assert!(first.assignments.iter().any(|assignment| matches!(
            assignment,
            LegacyImportAssignment::AsrCorrection { legacy_id: 4, .. }
        )));
        assert!(first.assignments.iter().any(|assignment| matches!(
            assignment,
            LegacyImportAssignment::AsrIgnoredSuggestion { legacy_id: 5, .. }
        )));
        assert!(first.assignments.iter().any(|assignment| matches!(
            assignment,
            LegacyImportAssignment::AsrVoiceExample { legacy_id: 6, .. }
        )));
        let provider_assignments = first
            .assignments
            .iter()
            .filter(|assignment| {
                matches!(
                    assignment,
                    LegacyImportAssignment::ProviderAccount { .. }
                        | LegacyImportAssignment::ModelProfile { .. }
                        | LegacyImportAssignment::ProviderSecret { .. }
                )
            })
            .count();
        assert_eq!(provider_assignments, 5);
        let secret_order = first
            .assignments
            .iter()
            .filter_map(|assignment| match assignment {
                LegacyImportAssignment::ProviderSecret { source, .. } => {
                    Some(match &source.secret {
                        LegacyPendingProviderSecret::ApiKey => "api_key",
                        LegacyPendingProviderSecret::Header { name } => name.as_str(),
                        LegacyPendingProviderSecret::SproutApiKey => "sprout",
                    })
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(secret_order, vec!["api_key", "x-alpha-key", "x-zeta-key"]);
        let replay = first_database
            .admit(original.clone())
            .expect("replay import");
        assert!(replay.replayed);
        assert_eq!(replay.assignments, first.assignments);
        assert_eq!(replay.admitted_at, first.admitted_at);
        drop(first_database);

        let reopened = Database::open(&path).expect("reopen database");
        let reopened_replay = reopened
            .admit(original.clone())
            .expect("replay after reopen");
        assert!(reopened_replay.replayed);
        assert_eq!(reopened_replay.assignments, first.assignments);

        let mut changed_source = original.clone();
        changed_source.sources.persona_ids = vec![PersonaId::new()];
        assert_eq!(
            reopened.admit(changed_source),
            Err(LegacyImportRepositoryError::Conflict)
        );
        let mut changed_plan = original;
        changed_plan.plan_fingerprint =
            ContentHash::parse("ef".repeat(32)).expect("changed plan hash");
        assert_eq!(
            reopened.admit(changed_plan),
            Err(LegacyImportRepositoryError::Conflict)
        );
        let connection = reopened.connection().expect("database lock");
        assert!(
            connection
                .execute(
                    "UPDATE legacy_import_runs SET plan_fingerprint=?2 WHERE id=?1",
                    rusqlite::params![run_id.to_string(), "11".repeat(32)],
                )
                .is_err()
        );
        assert!(
            connection
                .execute(
                    "INSERT INTO legacy_import_assignments (run_id,source_kind,source_key,destination_id) VALUES (?1,'media','images/late.png',?2)",
                    rusqlite::params![run_id.to_string(), lettuce_types::AssetId::new().to_string()],
                )
                .is_err()
        );
        let domain_rows: u32 = connection
            .query_row(
                "SELECT (SELECT count(*) FROM personas) + (SELECT count(*) FROM lorebooks) + (SELECT count(*) FROM lorebook_entries) + (SELECT count(*) FROM media_assets)",
                [],
                |row| row.get(0),
            )
            .expect("domain row count");
        assert_eq!(domain_rows, 0);
        let secret_columns: u32 = connection
            .query_row(
                "SELECT count(*) FROM pragma_table_info('legacy_import_assignments') WHERE lower(name) LIKE '%value%' OR lower(name) LIKE '%bytes%'",
                [],
                |row| row.get(0),
            )
            .expect("secret-bearing columns");
        assert_eq!(secret_columns, 0);
        drop(connection);
        drop(reopened);
        fs::remove_file(path).expect("remove database");
    }

    #[test]
    fn assignment_failure_rolls_back_the_entire_admission() {
        let path = database_path("rollback");
        let run_id = LegacyImportRunId::new();
        let database = Database::open(&path).expect("open database");
        database
            .connection()
            .expect("database lock")
            .execute_batch(
                "CREATE TRIGGER reject_legacy_lorebook_assignment BEFORE INSERT ON legacy_import_assignments WHEN NEW.source_kind='lorebook' BEGIN SELECT RAISE(ABORT, 'test rollback'); END;",
            )
            .expect("install rollback trigger");
        assert_eq!(
            database.admit(request(run_id)),
            Err(LegacyImportRepositoryError::Storage)
        );
        let connection = database.connection().expect("database lock");
        let run_count: u32 = connection
            .query_row(
                "SELECT count(*) FROM legacy_import_runs WHERE id=?1",
                [run_id.to_string()],
                |row| row.get(0),
            )
            .expect("run count");
        let assignment_count: u32 = connection
            .query_row(
                "SELECT count(*) FROM legacy_import_assignments WHERE run_id=?1",
                [run_id.to_string()],
                |row| row.get(0),
            )
            .expect("assignment count");
        assert_eq!((run_count, assignment_count), (0, 0));
        drop(connection);
        drop(database);
        fs::remove_file(path).expect("remove database");
    }

    #[test]
    fn assignment_identity_collisions_are_rejected() {
        let path = database_path("identity-collision");
        let run_id = LegacyImportRunId::new();
        let database = Database::open(&path).expect("open database");
        let connection = database.connection().expect("database lock");
        connection
            .execute(
                "INSERT INTO legacy_import_runs (id,source_schema_version,inventory_fingerprint,plan_fingerprint,status,admitted_at,updated_at) VALUES (?1,92,?2,?3,'admitting',1,1)",
                rusqlite::params![run_id.to_string(), "ab".repeat(32), "cd".repeat(32)],
            )
            .expect("insert admitting run");
        let destination_id = ProviderAccountId::new().to_string();
        let secret_owner_id = uuid::Uuid::new_v4().to_string();
        connection
            .execute(
                "INSERT INTO legacy_import_assignments (run_id,source_kind,source_key,source_detail,destination_id,auxiliary_id) VALUES (?1,'provider_account',?2,'',?3,?4)",
                rusqlite::params![
                    run_id.to_string(),
                    ProviderAccountId::new().to_string(),
                    destination_id,
                    secret_owner_id,
                ],
            )
            .expect("insert first assignment");
        assert!(
            connection
                .execute(
                    "INSERT INTO legacy_import_assignments (run_id,source_kind,source_key,source_detail,destination_id,auxiliary_id) VALUES (?1,'provider_account',?2,'',?3,?4)",
                    rusqlite::params![
                        run_id.to_string(),
                        ProviderAccountId::new().to_string(),
                        destination_id,
                        uuid::Uuid::new_v4().to_string(),
                    ],
                )
                .is_err()
        );
        assert!(
            connection
                .execute(
                    "INSERT INTO legacy_import_assignments (run_id,source_kind,source_key,source_detail,destination_id,auxiliary_id) VALUES (?1,'provider_account',?2,'',?3,?4)",
                    rusqlite::params![
                        run_id.to_string(),
                        ProviderAccountId::new().to_string(),
                        ProviderAccountId::new().to_string(),
                        secret_owner_id,
                    ],
                )
                .is_err()
        );
        drop(connection);
        drop(database);
        fs::remove_file(path).expect("remove database");
    }

    #[test]
    fn metrics_take_the_attempt_id_only_when_no_different_row_holds_it() {
        let metric = |id: &str, created_at: i64, message: Option<u128>| {
            lettuce_transfer::LegacyLlmMetricImport {
                metric: lettuce_transfer::LegacyLlmMetricRecord {
                    id: id.to_owned(),
                    created_at,
                    model_path: None,
                    summary_json: format!("{{\"n\":{created_at}}}"),
                    samples_json: "[]".to_owned(),
                    message_source_id: None,
                },
                message_id: message
                    .map(|value| lettuce_types::MessageId::from_uuid(uuid::Uuid::from_u128(value))),
            }
        };
        let message = |value: u128| uuid::Uuid::from_u128(value).to_string();
        let metrics = [
            metric("older", 1, Some(1)),
            metric("newer", 2, Some(1)),
            metric("held-elsewhere", 3, Some(2)),
            metric("already-imported", 4, Some(3)),
            metric("ambiguous", 5, Some(4)),
            metric("unlinked", 6, None),
            metric("no-candidate", 7, Some(5)),
        ];
        let attempts = std::collections::BTreeMap::from([
            (message(1), vec!["attempt-1".to_owned()]),
            (message(2), vec!["attempt-2".to_owned()]),
            (message(3), vec!["attempt-3".to_owned()]),
            (
                message(4),
                vec!["attempt-4a".to_owned(), "attempt-4b".to_owned()],
            ),
        ]);
        let ids = super::choose_llm_metric_ids(&metrics, &attempts, |id| {
            Ok(match id {
                "attempt-2" => Some((3, None, "{\"other\":true}".to_owned(), "[]".to_owned())),
                "attempt-3" => Some((4, None, "{\"n\":4}".to_owned(), "[]".to_owned())),
                _ => None,
            })
        })
        .expect("ids");
        assert_eq!(
            ids,
            [
                "older",
                "attempt-1",
                "held-elsewhere",
                "attempt-3",
                "ambiguous",
                "unlinked",
                "no-candidate"
            ]
        );
    }
}
