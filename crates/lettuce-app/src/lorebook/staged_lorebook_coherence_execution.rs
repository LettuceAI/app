use lettuce_context::{
    LifecycleStatus, PromptDocument, PromptEntryChatMode, PromptEntryInfoSource, PromptPurpose,
    PromptRenderContext, PromptRenderError, PromptRenderValues, PromptVariable, render_prompt,
};
use lettuce_conversations::{
    ContextAttributions, ContextBudgetReport, FinishReason, GenerationOperation, InferencePort,
    InferenceRequest, MessageRole, OutputPolicy, PortError, PromptAttribution, ProposedToolCall,
    ProviderContextPart, ProviderNeutralContext, ProviderNeutralMessage,
    ProviderReplayArtifactPort, ToolPolicy,
};
use lettuce_creation::{
    StagedLorebookCoherenceAttempt, StagedLorebookCoherenceDecision, StagedLorebookPlannerUsage,
    StagedLorebookPlanningRun, StagedLorebookRepository, StagedLorebookRepositoryError,
    reduce_staged_lorebook_coherence_calls, staged_lorebook_coherence_tool_request,
};
use lettuce_jobs::handle::JobHandle;
use lettuce_types::{GenerationAttemptId, GenerationTurnId, RequestId, TimestampMillis};
use uuid::Uuid;

use crate::{
    cleanup_outcome_replays, condense_prompt_messages, insert_in_chat_messages, rendered_message,
};

#[derive(Debug, Clone, PartialEq)]
pub struct StagedLorebookCoherenceExecutionResult {
    pub run: StagedLorebookPlanningRun,
    pub replayed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum StagedLorebookCoherenceExecutionError {
    #[error("staged lorebook coherence execution ownership is invalid: {reason}")]
    InvalidOwnership { reason: &'static str },
    #[error("staged lorebook coherence prompt is invalid: {reason}")]
    InvalidPrompt { reason: String },
    #[error("staged lorebook coherence inference was cancelled")]
    Cancelled,
    #[error("staged lorebook coherence inference returned an invalid response: {reason}")]
    InvalidResponse { reason: String },
    #[error("staged lorebook coherence request is too large: {reason}")]
    ContextTooLarge { reason: &'static str },
    #[error("staged lorebook coherence prompt rendering failed: {0}")]
    Prompt(#[from] PromptRenderError),
    #[error("staged lorebook coherence provider failed: {0}")]
    Inference(PortError),
    #[error("staged lorebook coherence replay cleanup failed: {reason}")]
    ReplayCleanup { reason: String },
    #[error("staged lorebook coherence persistence failed: {0}")]
    Repository(StagedLorebookRepositoryError),
}

#[derive(Debug)]
pub struct StagedLorebookCoherenceExecutionCoordinator<'a, R: ?Sized, I: ?Sized> {
    repository: &'a R,
    inference: &'a I,
    job_attempt: Option<u32>,
}

impl<'a, R: ?Sized, I: ?Sized> StagedLorebookCoherenceExecutionCoordinator<'a, R, I> {
    #[must_use]
    pub const fn new(repository: &'a R, inference: &'a I) -> Self {
        Self {
            repository,
            inference,
            job_attempt: None,
        }
    }
}

impl<R, I> StagedLorebookCoherenceExecutionCoordinator<'_, R, I>
where
    R: StagedLorebookRepository
        + ProviderReplayArtifactPort
        + lettuce_usage::JobUsageLedger
        + crate::generation::runtime_text::RuntimeTextSource
        + ?Sized,
    I: InferencePort + ?Sized,
{
    pub fn with_job_attempt(mut self, attempt: u32) -> Self {
        self.job_attempt = Some(attempt);
        self
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn run(
        &self,
        project_request_id: RequestId,
        coherence_request_id: RequestId,
        prompt: &PromptDocument,
        handle: &JobHandle,
        stream_sink: Option<RequestId>,
        now: TimestampMillis,
    ) -> Result<StagedLorebookCoherenceExecutionResult, StagedLorebookCoherenceExecutionError> {
        let project = self
            .repository
            .load_staged_lorebook(project_request_id)
            .map_err(StagedLorebookCoherenceExecutionError::Repository)?;
        let run = project
            .coherence_runs
            .iter()
            .find(|run| run.request_id == coherence_request_id)
            .cloned()
            .ok_or(StagedLorebookCoherenceExecutionError::InvalidOwnership {
                reason: "coherence run is not in the project",
            })?;
        if run.job_id != handle.id() {
            return Err(StagedLorebookCoherenceExecutionError::InvalidOwnership {
                reason: "run belongs to another job",
            });
        }
        if project.project.stage == lettuce_creation::StagedLorebookStage::Cancelled {
            return Err(StagedLorebookCoherenceExecutionError::Cancelled);
        }
        if let Some(attempt) = run.attempt.clone() {
            return settle(self.repository, project_request_id, &run, attempt, true);
        }
        let prompt = run.prompt_snapshot.as_ref().unwrap_or(prompt);
        validate_ownership(&run, prompt, handle)?;
        if handle.cancellation_token().is_cancelled() {
            return Err(StagedLorebookCoherenceExecutionError::Cancelled);
        }
        let outcome = crate::jobs::job_inference_usage::run_job_inference(
            self.repository,
            self.inference,
            run.job_id,
            build_request(
                &run,
                prompt,
                &crate::generation::runtime_text::RuntimeText::load(
                    self.repository,
                    crate::BuiltInPromptId::LorebookRuntime,
                )
                .map_err(|error| {
                    StagedLorebookCoherenceExecutionError::InvalidPrompt {
                        reason: error.to_string(),
                    }
                })?,
                handle,
                stream_sink,
            )?,
            now,
        )
        .await
        .map_err(PortError::from)
        .map_err(|error| {
            if matches!(error, PortError::Cancelled) {
                StagedLorebookCoherenceExecutionError::Cancelled
            } else {
                StagedLorebookCoherenceExecutionError::Inference(error)
            }
        })?;
        if handle.cancellation_token().is_cancelled()
            || matches!(outcome.finish_reason, FinishReason::Cancelled)
        {
            cleanup_outcome_replays(self.repository, &outcome).map_err(|error| {
                StagedLorebookCoherenceExecutionError::ReplayCleanup {
                    reason: error.to_string(),
                }
            })?;
            return Err(StagedLorebookCoherenceExecutionError::Cancelled);
        }
        let valid = outcome.validate().is_ok()
            && !matches!(outcome.finish_reason, FinishReason::Error)
            && outcome.candidates.len() == 1;
        let calls = outcome
            .candidates
            .first()
            .filter(|_| valid)
            .map(|candidate| candidate.tool_calls.clone())
            .unwrap_or_default();
        let decision = if valid {
            reduce_staged_lorebook_coherence_calls(&project.project.drafts, &calls)
                .map(StagedLorebookCoherenceDecision::Proposals)
                .unwrap_or(StagedLorebookCoherenceDecision::Invalid)
        } else {
            StagedLorebookCoherenceDecision::Invalid
        };
        let attempt = StagedLorebookCoherenceAttempt {
            calls: strip_replay(calls),
            decision,
            usage: outcome
                .usage
                .as_ref()
                .map(|usage| StagedLorebookPlannerUsage {
                    input_tokens: usage.input_tokens,
                    cached_input_tokens: usage.cached_input_tokens,
                    reasoning_tokens: usage.reasoning_tokens,
                    cache_write_tokens: usage.cache_write_tokens,
                    web_search_requests: usage.web_search_requests,
                    provider_reported_cost: usage.provider_reported_cost,
                    output_tokens: usage.output_tokens,
                }),
            provider_finish_reason: outcome.provider_finish_reason.clone(),
            provider_request_id: outcome.provider_request_id.clone(),
            completed_at: now,
        };
        cleanup_outcome_replays(self.repository, &outcome).map_err(|error| {
            StagedLorebookCoherenceExecutionError::ReplayCleanup {
                reason: error.to_string(),
            }
        })?;
        if self
            .repository
            .load_staged_lorebook(project_request_id)
            .map_err(StagedLorebookCoherenceExecutionError::Repository)?
            .project
            .stage
            == lettuce_creation::StagedLorebookStage::Cancelled
        {
            return Err(StagedLorebookCoherenceExecutionError::Cancelled);
        }
        let stored = self
            .repository
            .commit_staged_lorebook_coherence_attempt_for_job_attempt(
                project_request_id,
                coherence_request_id,
                attempt,
                self.job_attempt,
            )
            .map_err(StagedLorebookCoherenceExecutionError::Repository)?;
        let run = stored
            .coherence_runs
            .iter()
            .find(|run| run.request_id == coherence_request_id)
            .ok_or(StagedLorebookCoherenceExecutionError::InvalidResponse {
                reason: "coherence run is not in the project".to_owned(),
            })?;
        settle(
            self.repository,
            project_request_id,
            run,
            run.attempt
                .clone()
                .ok_or(StagedLorebookCoherenceExecutionError::InvalidResponse {
                    reason: "stored run has no attempt".to_owned(),
                })?,
            false,
        )
    }
}

fn settle<R: StagedLorebookRepository + ?Sized>(
    repository: &R,
    project_request_id: RequestId,
    run: &lettuce_creation::StagedLorebookCoherenceRun,
    attempt: StagedLorebookCoherenceAttempt,
    replayed: bool,
) -> Result<StagedLorebookCoherenceExecutionResult, StagedLorebookCoherenceExecutionError> {
    let StagedLorebookCoherenceDecision::Proposals(proposals) = attempt.decision else {
        return Err(StagedLorebookCoherenceExecutionError::InvalidResponse {
            reason: "stored attempt decision holds no proposals".to_owned(),
        });
    };
    let run = repository
        .submit_staged_lorebook_coherence(
            project_request_id,
            run.project_revision,
            proposals,
            attempt.completed_at,
        )
        .map_err(StagedLorebookCoherenceExecutionError::Repository)?;
    Ok(StagedLorebookCoherenceExecutionResult { run, replayed })
}

fn validate_ownership(
    run: &lettuce_creation::StagedLorebookCoherenceRun,
    prompt: &PromptDocument,
    handle: &JobHandle,
) -> Result<(), StagedLorebookCoherenceExecutionError> {
    if run.job_id != handle.id()
        || prompt.id != run.prompt_id
        || prompt.revision != run.prompt_revision
        || prompt.status != LifecycleStatus::Active
        || prompt.purpose != PromptPurpose::LorebookGeneratorCoherence
    {
        return Err(StagedLorebookCoherenceExecutionError::InvalidOwnership {
            reason: "run belongs to another job, or the prompt differs from the run snapshot or is not an active prompt of the right purpose",
        });
    }
    Ok(())
}

fn build_request(
    run: &lettuce_creation::StagedLorebookCoherenceRun,
    prompt: &PromptDocument,
    text: &crate::generation::runtime_text::RuntimeText,
    handle: &JobHandle,
    stream_sink: Option<RequestId>,
) -> Result<InferenceRequest, StagedLorebookCoherenceExecutionError> {
    let mut profile = run.profile.clone();
    profile.tool_policy = ToolPolicy::Required;
    profile.output_policy = OutputPolicy::Plain;
    let request = InferenceRequest {
        turn_id: GenerationTurnId::from_uuid(Uuid::new_v5(
            &run.job_id.as_uuid(),
            b"staged-lorebook-coherence",
        )),
        attempt_id: GenerationAttemptId::from_uuid(Uuid::new_v5(&run.job_id.as_uuid(), b"native")),
        operation: GenerationOperation::Send,
        profile,
        context: render_context(run, prompt, text)?,
        cancellation: Some(handle.id()),
        stream_sink,
        media_grants: Vec::new(),
        tools: Some(staged_lorebook_coherence_tool_request(&|key| {
            text.render_with(key, []).unwrap_or_default()
        })),
        prompt_cache_key: None,
    };
    request.validate().map_err(
        |error| StagedLorebookCoherenceExecutionError::InvalidPrompt {
            reason: error.to_string(),
        },
    )?;
    Ok(request)
}

fn render_context(
    run: &lettuce_creation::StagedLorebookCoherenceRun,
    prompt: &PromptDocument,
    text: &crate::generation::runtime_text::RuntimeText,
) -> Result<ProviderNeutralContext, StagedLorebookCoherenceExecutionError> {
    let mut values = PromptRenderValues::default();
    values
        .purpose_values
        .insert(PromptVariable::DraftedEntries, run.drafted_entries.clone());
    let rendered = render_prompt(
        prompt,
        &PromptRenderContext {
            conditions: lettuce_context::PromptConditionContext {
                chat_mode: PromptEntryChatMode::Direct,
                info_source: PromptEntryInfoSource::Messages,
                participant_count: 1,
                input_scopes: vec!["text".into()],
                output_scopes: vec!["text".into()],
                provider_id: Some(run.profile.chat_profile.provider_kind.clone()),
                reasoning_enabled: run.profile.chat_profile.parameters.reasoning_mode
                    == Some(lettuce_models::ReasoningMode::Enabled)
                    || run
                        .profile
                        .chat_profile
                        .parameters
                        .reasoning_effort
                        .is_some()
                    || run
                        .profile
                        .chat_profile
                        .parameters
                        .reasoning_budget_tokens
                        .is_some(),
                ..Default::default()
            },
            values,
        },
    )?;
    let mut messages = rendered
        .relative
        .iter()
        .map(rendered_message)
        .collect::<Result<Vec<_>, _>>()
        .map_err(
            |error| StagedLorebookCoherenceExecutionError::InvalidPrompt {
                reason: error.to_string(),
            },
        )?;
    if prompt.condense {
        condense_prompt_messages(&mut messages);
    }
    let in_chat = rendered
        .in_chat
        .iter()
        .map(|entry| {
            rendered_message(entry)
                .map(|message| (entry.depth, message))
                .map_err(
                    |error| StagedLorebookCoherenceExecutionError::InvalidPrompt {
                        reason: error.to_string(),
                    },
                )
        })
        .collect::<Result<Vec<_>, _>>()?;
    insert_in_chat_messages(&mut messages, in_chat);
    messages.push(ProviderNeutralMessage {
        role: MessageRole::User,
        parts: vec![ProviderContextPart::Text {
            text: text
                .render_with(
                    lettuce_creation::STAGED_LOREBOOK_COHERENCE_FINAL_INSTRUCTION_KEY,
                    [],
                )
                .map_err(
                    |error| StagedLorebookCoherenceExecutionError::InvalidPrompt {
                        reason: error.to_string(),
                    },
                )?,
        }],
    });
    let input_bytes = messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter_map(|part| match part {
            ProviderContextPart::Text { text } => Some(text.len()),
            _ => None,
        })
        .try_fold(0usize, usize::checked_add)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or(StagedLorebookCoherenceExecutionError::ContextTooLarge {
            reason: "prompt text exceeds the byte limit",
        })?;
    Ok(ProviderNeutralContext {
        messages,
        attributions: ContextAttributions {
            usage_snapshot: Some(lettuce_conversations::UsageRecordSnapshot {
                operation_kind: Some("lorebook_coherence".into()),
                ..Default::default()
            }),
            prompt: Some(PromptAttribution {
                document_id: prompt.id,
                name: prompt.name.clone(),
                revision: prompt.revision,
                selected_entry_ids: rendered
                    .relative
                    .iter()
                    .chain(&rendered.in_chat)
                    .map(|entry| entry.entry_id)
                    .collect(),
            }),
            ..Default::default()
        },
        budget: ContextBudgetReport {
            selected_messages: 0,
            omitted_messages: 0,
            input_bytes,
            estimated_input_tokens: input_bytes.saturating_add(3) / 4,
            truncated: false,
        },
    })
}

fn strip_replay(mut calls: Vec<ProposedToolCall>) -> Vec<ProposedToolCall> {
    for call in &mut calls {
        call.provider_replay = None;
    }
    calls
}
