use lettuce_companions::CompanionTurnEffectRepository;
use lettuce_context::PromptDocument;
use lettuce_conversations::{
    ConversationReader, InferencePort, ProviderReplayArtifactPort, ResolvedInferenceProfile,
};
use lettuce_embeddings::MemoryEmbeddingRepository;
use lettuce_jobs::{Claim, JobStore, handle::JobHandle};
use lettuce_memory::{
    DynamicMemoryInferenceRound, DynamicMemoryRunRepository, DynamicMemoryStructuredFallbackFormat,
    MemoryItem, MemoryRepository, MemoryRepositoryError, MemorySummaryRepository,
};
use lettuce_settings::GlobalSettingsStore;
use lettuce_types::{RequestId, TimestampMillis};
use lettuce_usage::JobUsageLedger;

use crate::{
    CompanionMemoryInferenceCoordinator, CompanionMemoryInferenceError,
    CompanionMemoryLoopCoordinator, CompanionMemoryLoopError, CompanionMemoryLoopResult,
    CompanionMemoryRoundExecutionError, CompanionMemorySummaryCoordinator,
    CompanionMemoryTerminalCoordinator, CompanionMemoryTerminalError,
    CompanionMemoryTerminalFailure, CompanionPostTurnMemoryAdmission,
    CompanionPostTurnMemoryRunCoordinator, CompanionPostTurnMemoryRunDispatch,
    CompanionPostTurnMemoryRunError, MemoryCreateSeed, MemoryEmbeddingEngine,
};

#[derive(Debug, Clone, PartialEq)]
pub struct CompanionMemoryJobRunResult {
    pub dispatch: CompanionPostTurnMemoryRunDispatch,
    pub first_round_replayed: bool,
    pub summary_replayed: bool,
    pub loop_result: CompanionMemoryLoopResult,
    pub fresh_memories: Vec<MemoryItem>,
}

#[derive(Debug)]
pub struct CompanionMemoryJobRunner<'a, E: ?Sized, R: ?Sized, C: ?Sized, I: ?Sized> {
    engine: &'a E,
    repository: &'a R,
    conversations: &'a C,
    inference: &'a I,
}

impl<'a, E: ?Sized, R: ?Sized, C: ?Sized, I: ?Sized> CompanionMemoryJobRunner<'a, E, R, C, I> {
    #[must_use]
    pub const fn new(
        engine: &'a E,
        repository: &'a R,
        conversations: &'a C,
        inference: &'a I,
    ) -> Self {
        Self {
            engine,
            repository,
            conversations,
            inference,
        }
    }
}

impl<
    E: MemoryEmbeddingEngine + ?Sized,
    R: DynamicMemoryRunRepository
        + MemoryRepository
        + MemorySummaryRepository
        + lettuce_memory::MemorySummaryUnitRepository
        + lettuce_memory::MemoryTokenCountRepository
        + MemoryEmbeddingRepository
        + lettuce_characters::CharacterRepository
        + lettuce_characters::GroupRepository
        + lettuce_characters::PersonaRepository
        + lettuce_companions::GroupCompanionRepository
        + lettuce_companions::GroupCompanionMemoryRoundWriter
        + lettuce_conversations::ConversationReader
        + ProviderReplayArtifactPort
        + JobUsageLedger
        + JobStore
        + CompanionTurnEffectRepository
        + GlobalSettingsStore
        + crate::generation::runtime_text::RuntimeTextSource
        + ?Sized,
    C: ConversationReader + ?Sized,
    I: InferencePort + ?Sized,
> CompanionMemoryJobRunner<'_, E, R, C, I>
{
    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn run<F>(
        &self,
        admission: &CompanionPostTurnMemoryAdmission,
        profile: ResolvedInferenceProfile,
        time_awareness_enabled: bool,
        supersession_enabled: bool,
        structured_fallback_format: DynamicMemoryStructuredFallbackFormat,
        summary_prompt: &PromptDocument,
        memory_prompt: &PromptDocument,
        policy: &lettuce_memory::MemoryPolicy,
        duplicate_threshold: Option<lettuce_memory::Score>,
        claim: &Claim,
        handle: &JobHandle,
        stream_sink: Option<RequestId>,
        now: TimestampMillis,
        mut seeds_for_round: F,
    ) -> Result<CompanionMemoryJobRunResult, CompanionMemoryJobRunError>
    where
        F: FnMut(&DynamicMemoryInferenceRound) -> Vec<MemoryCreateSeed>,
    {
        let conversation = self
            .conversations
            .get(admission.batch.conversation_id)
            .map_err(CompanionMemoryJobRunError::Conversation)?
            .conversation;
        let group = conversation.kind.is_group();
        let cast = crate::MemoryCast::resolve(self.repository, &conversation).map_err(|error| {
            tracing::warn!(%error, "the characters and persona of a memory cycle could not be read");
            CompanionMemoryJobRunError::RuntimeInputs(
                crate::CompanionMemoryRuntimeInputError::Storage {
                    reason: "the characters and persona could not be read",
                },
            )
        })?;
        let settings = GlobalSettingsStore::load(self.repository)
            .map_err(CompanionMemoryJobRunError::Settings)?
            .settings;
        let dynamic_memory = if group {
            settings.effective_group_dynamic_memory()
        } else {
            &settings.dynamic_memory
        };
        let loop_policy = crate::CompanionMemoryLoopPolicy::from_settings(dynamic_memory);
        let summary_mode = crate::SummaryMode::from_settings(dynamic_memory);
        let mut dispatch =
            CompanionPostTurnMemoryRunCoordinator::new(self.repository, self.conversations)
                .admit_or_recover(
                    admission,
                    profile,
                    time_awareness_enabled,
                    supersession_enabled,
                    structured_fallback_format,
                    policy,
                    handle,
                    Some(claim.claim.attempt.get()),
                    now,
                )?;
        if let Err(error) = self.recount_memory(
            dispatch.run.space_id,
            dispatch.run.conversation_id,
            dispatch.run.branch_id,
            handle,
        ) {
            CompanionMemoryTerminalCoordinator::new(self.repository).settle_failure(
                dispatch.run.id,
                dispatch.attempt.id,
                &admission.batch,
                handle,
                CompanionMemoryTerminalFailure::from_inference_error(&error),
                now,
            )?;
            return Err(CompanionMemoryJobRunError::Inference(error));
        }
        self.progress(claim, 1, "memory-summarizing-conversation", now)?;
        let summary = match CompanionMemorySummaryCoordinator::new(
            self.engine,
            self.repository,
            self.conversations,
            self.inference,
        )
        .run(
            dispatch.run.id,
            dispatch.attempt.id,
            admission.batch.window_selection,
            summary_prompt,
            summary_mode,
            &cast,
            handle,
            stream_sink,
            now,
        )
        .await
        {
            Ok(summary) => summary,
            Err(error) => {
                CompanionMemoryTerminalCoordinator::new(self.repository).settle_failure(
                    dispatch.run.id,
                    dispatch.attempt.id,
                    &admission.batch,
                    handle,
                    CompanionMemoryTerminalFailure::from_inference_error(&error),
                    now,
                )?;
                return Err(CompanionMemoryJobRunError::Inference(error));
            }
        };
        self.progress(claim, 2, "memory-analyzing-memories", now)?;
        let first = match CompanionMemoryInferenceCoordinator::new(
            self.repository,
            self.conversations,
            self.inference,
        )
        .run_first_round(
            dispatch.run.id,
            dispatch.attempt.id,
            memory_prompt,
            &summary.checkpoint.summary.text,
            policy,
            &cast,
            handle,
            stream_sink,
            now,
        )
        .await
        {
            Ok(first) => first,
            Err(error) => {
                CompanionMemoryTerminalCoordinator::new(self.repository).settle_failure(
                    dispatch.run.id,
                    dispatch.attempt.id,
                    &admission.batch,
                    handle,
                    CompanionMemoryTerminalFailure::from_inference_error(&error),
                    now,
                )?;
                return Err(CompanionMemoryJobRunError::Inference(error));
            }
        };
        let mut loop_result =
            match CompanionMemoryLoopCoordinator::new(self.engine, self.repository, self.inference)
                .run_until_done(
                    dispatch.run.id,
                    dispatch.attempt.id,
                    policy,
                    loop_policy,
                    duplicate_threshold,
                    claim,
                    handle,
                    stream_sink,
                    now,
                    &mut seeds_for_round,
                )
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    CompanionMemoryTerminalCoordinator::new(self.repository).settle_failure(
                        dispatch.run.id,
                        dispatch.attempt.id,
                        &admission.batch,
                        handle,
                        CompanionMemoryTerminalFailure::from_loop_error(&error),
                        now,
                    )?;
                    return Err(CompanionMemoryJobRunError::Loop(error));
                }
            };
        self.progress(claim, 3, "memory-applying-changes", now)?;
        let repaired =
            match crate::CompanionMemoryRepairCoordinator::new(self.repository, self.inference)
                .repair_round(&dispatch.run, dispatch.attempt.id, handle, stream_sink, now)
                .await
            {
                Ok(round) => round,
                Err(crate::CompanionMemoryRepairError::Cancelled) => {
                    CompanionMemoryTerminalCoordinator::new(self.repository).settle_failure(
                        dispatch.run.id,
                        dispatch.attempt.id,
                        &admission.batch,
                        handle,
                        CompanionMemoryTerminalFailure::Cancelled,
                        now,
                    )?;
                    return Err(CompanionMemoryJobRunError::Repair(
                        crate::CompanionMemoryRepairError::Cancelled,
                    ));
                }
                Err(error) => {
                    tracing::warn!(
                        run_id = %dispatch.run.id,
                        %error,
                        "memory category repair did not run; keeping the cycle"
                    );
                    None
                }
            };
        if let Some(round) = repaired {
            let seeds = seeds_for_round(&round);
            match crate::CompanionMemoryRoundExecutor::new(self.engine, self.repository)
                .execute_round(
                    dispatch.run.id,
                    dispatch.attempt.id,
                    round.ordinal,
                    policy,
                    &seeds,
                    duplicate_threshold,
                    claim,
                    handle,
                    now,
                ) {
                Ok(executed) => {
                    loop_result
                        .projection_repairs_pending
                        .extend(executed.projection_repairs_pending);
                    loop_result.completed_rounds = loop_result.completed_rounds.saturating_add(1);
                }
                Err(CompanionMemoryRoundExecutionError::Cancelled) => {
                    let error = CompanionMemoryLoopError::Execution(
                        CompanionMemoryRoundExecutionError::Cancelled,
                    );
                    CompanionMemoryTerminalCoordinator::new(self.repository).settle_failure(
                        dispatch.run.id,
                        dispatch.attempt.id,
                        &admission.batch,
                        handle,
                        CompanionMemoryTerminalFailure::from_loop_error(&error),
                        now,
                    )?;
                    return Err(CompanionMemoryJobRunError::Loop(error));
                }
                Err(error) => {
                    tracing::warn!(
                        run_id = %dispatch.run.id,
                        %error,
                        "memory category repair round was not applied; keeping the cycle"
                    );
                }
            }
        }
        match super::companion_memory_duplicates::cycle_duplicate_candidates(
            self.repository,
            dispatch.run.id,
            dispatch.attempt.id,
        ) {
            Ok(candidates) => loop_result.duplicate_candidates = candidates,
            Err(error) => {
                tracing::warn!(run_id = %dispatch.run.id, %error, "duplicate candidate collection was unavailable; keeping the memory cycle")
            }
        }
        match super::companion_memory_duplicates::consolidate_duplicates(
            self.engine,
            self.repository,
            self.conversations,
            self.inference,
            &dispatch.run,
            dispatch.attempt.id,
            &loop_result.duplicate_candidates,
            policy,
            handle,
            now,
        )
        .await
        {
            Ok(groups) => loop_result.consolidation_groups = groups,
            Err(CompanionMemoryInferenceError::Cancelled) => {
                CompanionMemoryTerminalCoordinator::new(self.repository).settle_failure(
                    dispatch.run.id,
                    dispatch.attempt.id,
                    &admission.batch,
                    handle,
                    CompanionMemoryTerminalFailure::Cancelled,
                    now,
                )?;
                return Err(CompanionMemoryJobRunError::Inference(
                    CompanionMemoryInferenceError::Cancelled,
                ));
            }
            Err(error) => {
                tracing::warn!(run_id = %dispatch.run.id, %error, "duplicate consolidation was skipped; keeping the memory cycle")
            }
        }
        self.progress(claim, 4, "memory-organizing-memories", now)?;
        self.finish_cycle(&dispatch, &admission.batch, policy, handle, now)?;
        let terminal = CompanionMemoryTerminalCoordinator::new(self.repository).settle_success(
            dispatch.run.id,
            dispatch.attempt.id,
            &admission.batch,
            handle,
            now,
        )?;
        dispatch.attempt = terminal.attempt;
        Ok(CompanionMemoryJobRunResult {
            dispatch,
            first_round_replayed: first.replayed,
            summary_replayed: summary.replayed,
            loop_result,
            fresh_memories: terminal.fresh_memories,
        })
    }

    fn recount_memory(
        &self,
        space_id: lettuce_types::MemorySpaceId,
        conversation_id: lettuce_types::ConversationId,
        branch_id: lettuce_types::ConversationBranchId,
        handle: &JobHandle,
    ) -> Result<(), CompanionMemoryInferenceError> {
        let memory = MemoryRepository::get(self.repository, space_id)
            .map_err(CompanionMemoryInferenceError::Memory)?
            .ok_or(CompanionMemoryInferenceError::Memory(
                MemoryRepositoryError::NotFound,
            ))?;
        let summary = self
            .repository
            .get_summary_for_branch(space_id, conversation_id, branch_id)
            .map_err(CompanionMemoryInferenceError::Memory)?;
        let recounted = crate::recount_unknown_memory_tokens(
            self.engine,
            self.repository,
            &memory,
            summary.as_ref(),
            &handle.cancellation_token(),
        )
        .map_err(|error| match error {
            crate::MemoryEmbeddingBackfillError::Cancelled => {
                CompanionMemoryInferenceError::Cancelled
            }
            crate::MemoryEmbeddingBackfillError::EmbeddingUnavailable => {
                CompanionMemoryInferenceError::UnknownTokenCount
            }
            crate::MemoryEmbeddingBackfillError::Repository => {
                CompanionMemoryInferenceError::Memory(MemoryRepositoryError::Failure(
                    "memory token recount storage failed".into(),
                ))
            }
        })?;
        if recounted.unknown > 0 {
            return Err(CompanionMemoryInferenceError::UnknownTokenCount);
        }
        Ok(())
    }

    fn progress(
        &self,
        claim: &Claim,
        step: u64,
        label: &str,
        now: TimestampMillis,
    ) -> Result<(), CompanionMemoryJobRunError> {
        use lettuce_jobs::{
            JobMutation, ProgressSnapshot, SafeLabel, StageSnapshot, UnitsProgress,
        };
        let job = JobStore::get(self.repository, claim.claim.job_id)
            .map_err(CompanionMemoryJobRunError::Jobs)?
            .ok_or(CompanionMemoryJobRunError::Jobs(
                lettuce_jobs::StoreError::NotFound,
            ))?;
        let at = now.max(job.updated_at);
        self.repository
            .append_and_transition(JobMutation::StageChanged {
                claim: claim.claim.clone(),
                stage: StageSnapshot::new(label, false).expect("constant memory stage"),
                at,
            })
            .map_err(CompanionMemoryJobRunError::Jobs)?;
        self.repository
            .append_and_transition(JobMutation::Progress {
                claim: claim.claim.clone(),
                progress: ProgressSnapshot {
                    units: Some(UnitsProgress::new(step, Some(4)).expect("memory step")),
                    message: Some(SafeLabel::new(label).expect("constant memory progress label")),
                    ..ProgressSnapshot::default()
                },
                at,
            })
            .map_err(CompanionMemoryJobRunError::Jobs)?;
        Ok(())
    }

    /// Trims to `max_entries` and demotes to the hot budget once per cycle
    /// after the loop and the repair pass; replaying a finished cycle finds
    /// nothing left to change.
    fn finish_cycle(
        &self,
        dispatch: &CompanionPostTurnMemoryRunDispatch,
        batch: &crate::CompanionPostTurnMemoryBatch,
        policy: &lettuce_memory::MemoryPolicy,
        handle: &JobHandle,
        now: TimestampMillis,
    ) -> Result<(), CompanionMemoryJobRunError> {
        for attempt in 0..CYCLE_FINISH_ATTEMPTS {
            let outcome = MemoryRepository::get(self.repository, dispatch.run.space_id).and_then(
                |snapshot| {
                    let snapshot = snapshot.ok_or(MemoryRepositoryError::NotFound)?;
                    let finish = lettuce_memory::MemoryToolReducer
                        .finish_cycle(&snapshot, policy)
                        .map_err(|error| MemoryRepositoryError::Failure(error.to_string()))?;
                    let Some(change) = finish.change else {
                        return Ok(None);
                    };
                    self.repository.apply_dynamic_memory_cycle_finish(
                        dispatch.attempt.id,
                        change,
                        now,
                    )?;
                    Ok(Some((finish.trimmed_ids.len(), finish.demoted_ids.len())))
                },
            );
            match outcome {
                Ok(None) => return Ok(()),
                Ok(Some((trimmed, demoted))) => {
                    tracing::info!(
                        run_id = %dispatch.run.id,
                        trimmed,
                        demoted,
                        "applied the cycle-end memory capacity and hot budget"
                    );
                    return Ok(());
                }
                Err(MemoryRepositoryError::Conflict) if attempt + 1 < CYCLE_FINISH_ATTEMPTS => {}
                Err(MemoryRepositoryError::Conflict) => {
                    tracing::warn!(
                        run_id = %dispatch.run.id,
                        "cycle-end memory policy kept conflicting with concurrent changes; keeping the cycle"
                    );
                    return Ok(());
                }
                Err(error) => {
                    CompanionMemoryTerminalCoordinator::new(self.repository).settle_failure(
                        dispatch.run.id,
                        dispatch.attempt.id,
                        batch,
                        handle,
                        CompanionMemoryTerminalFailure::Recovery,
                        now,
                    )?;
                    return Err(CompanionMemoryJobRunError::Terminal(error.into()));
                }
            }
        }
        Ok(())
    }
}

const CYCLE_FINISH_ATTEMPTS: usize = 3;

#[derive(Debug, thiserror::Error)]
pub enum CompanionMemoryJobRunError {
    #[error("background memory run admission failed: {0}")]
    Admission(#[from] CompanionPostTurnMemoryRunError),
    #[error("background memory first-round inference failed: {0}")]
    Inference(CompanionMemoryInferenceError),
    #[error("background memory loop failed: {0}")]
    Loop(CompanionMemoryLoopError),
    #[error("background memory terminal settlement failed: {0}")]
    Terminal(#[from] CompanionMemoryTerminalError),
    #[error("background memory conversation lookup failed: {0}")]
    Conversation(lettuce_conversations::ConversationRepositoryError),
    #[error("background memory settings are unavailable: {0}")]
    Settings(lettuce_settings::GlobalSettingsStoreError),
    #[error("background memory category repair failed: {0}")]
    Repair(crate::CompanionMemoryRepairError),
    #[error("background memory runtime inputs are unavailable: {0}")]
    RuntimeInputs(crate::CompanionMemoryRuntimeInputError),
    #[error("memory job progress failed: {0}")]
    Jobs(lettuce_jobs::StoreError),
    #[error("memory job output failed: {0}")]
    Output(crate::CompanionMemoryOutputError),
}

impl CompanionMemoryJobRunError {
    #[must_use]
    pub fn terminal_failure(&self) -> Option<CompanionMemoryTerminalFailure> {
        match self {
            Self::Inference(error) => {
                Some(CompanionMemoryTerminalFailure::from_inference_error(error))
            }
            Self::Loop(error) => Some(CompanionMemoryTerminalFailure::from_loop_error(error)),
            Self::Repair(_) => Some(CompanionMemoryTerminalFailure::Cancelled),
            Self::Output(_) => Some(CompanionMemoryTerminalFailure::Recovery),
            Self::RuntimeInputs(_)
            | Self::Jobs(_)
            | Self::Admission(_)
            | Self::Terminal(_)
            | Self::Conversation(_)
            | Self::Settings(_) => None,
        }
    }
}
