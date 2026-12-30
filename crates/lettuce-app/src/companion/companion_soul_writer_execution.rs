use lettuce_companions::{
    CompanionSoulWriterRoundCheckpoint, CompanionSoulWriterRun, CompanionSoulWriterRunRepository,
    CompanionSoulWriterRunRepositoryError, SoulWriterProfileTarget,
    parse_soul_writer_fallback_calls, reduce_soul_writer_calls,
    soul_writer_fact_fallback_prompt_key, soul_writer_fallback_prompt_key,
    soul_writer_tool_request,
};
use lettuce_context::{
    LifecycleStatus, PromptDocument, PromptEntryChatMode, PromptEntryInfoSource, PromptPurpose,
    PromptRenderContext, PromptRenderError, PromptRenderValues, PromptVariable, render_prompt,
};
use lettuce_conversations::{
    ContextAttributions, ContextBudgetReport, FinishReason, GenerationOperation, InferenceOutcome,
    InferencePort, InferenceRequest, MessagePart, MessageRole, OutputPolicy, PortError,
    PromptAttribution, ProposedToolCall, ProviderContextPart, ProviderNeutralContext,
    ProviderNeutralMessage, ProviderReplayArtifactPort, ResolvedInferenceProfile, ToolOutput,
    ToolPolicy, TranscriptToolCall, TranscriptToolResult,
};
use lettuce_jobs::handle::JobHandle;
use lettuce_types::{
    GenerationAttemptId, GenerationTurnId, RequestId, TimestampMillis, ToolExecutionId,
};
use serde_json::Value;
use uuid::Uuid;

use crate::{cleanup_outcome_replays, insert_in_chat_messages, rendered_message};

const MAX_SOUL_WRITER_ROUNDS: usize = 8;

#[derive(Debug, Clone, PartialEq)]
pub struct CompanionSoulWriterExecutionResult {
    pub draft: Value,
    pub rounds: u32,
    pub replayed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum CompanionSoulWriterExecutionError {
    #[error("companion Soul-writer execution ownership is invalid: {reason}")]
    InvalidOwnership { reason: &'static str },
    #[error("companion Soul-writer prompt is invalid: {reason}")]
    InvalidPrompt { reason: String },
    #[error("companion Soul-writer inference was cancelled")]
    Cancelled,
    #[error("companion Soul-writer inference returned an invalid response: {reason}")]
    InvalidResponse { reason: String },
    #[error("companion Soul-writer stopped before done")]
    RoundLimit,
    #[error("companion Soul-writer request is too large: {reason}")]
    ContextTooLarge { reason: &'static str },
    #[error("companion Soul-writer prompt rendering failed: {0}")]
    Prompt(#[from] PromptRenderError),
    #[error("companion Soul-writer provider failed: {0}")]
    Inference(PortError),
    #[error("companion Soul-writer replay cleanup failed: {reason}")]
    ReplayCleanup { reason: String },
    #[error("companion Soul-writer run persistence failed: {0}")]
    Run(CompanionSoulWriterRunRepositoryError),
}

#[derive(Debug)]
pub struct CompanionSoulWriterExecutionCoordinator<'a, R: ?Sized, I: ?Sized> {
    repository: &'a R,
    inference: &'a I,
    job_attempt: Option<u32>,
}

impl<'a, R: ?Sized, I: ?Sized> CompanionSoulWriterExecutionCoordinator<'a, R, I> {
    #[must_use]
    pub const fn new(repository: &'a R, inference: &'a I) -> Self {
        Self {
            repository,
            inference,
            job_attempt: None,
        }
    }
    #[must_use]
    pub const fn with_job_attempt(mut self, job_attempt: u32) -> Self {
        self.job_attempt = Some(job_attempt);
        self
    }
}

impl<
    R: CompanionSoulWriterRunRepository
        + ProviderReplayArtifactPort
        + lettuce_usage::JobUsageLedger
        + crate::generation::runtime_text::RuntimeTextSource
        + ?Sized,
    I: InferencePort + ?Sized,
> CompanionSoulWriterExecutionCoordinator<'_, R, I>
{
    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn run(
        &self,
        request_id: RequestId,
        prompt: &PromptDocument,
        handle: &JobHandle,
        stream_sink: Option<RequestId>,
        now: TimestampMillis,
    ) -> Result<CompanionSoulWriterExecutionResult, CompanionSoulWriterExecutionError> {
        let mut run = self
            .repository
            .load_companion_soul_writer_run(request_id)
            .map_err(CompanionSoulWriterExecutionError::Run)?;
        if run.job_id != handle.id()
            || prompt.id != run.prompt_id
            || prompt.revision != run.prompt_revision
            || prompt.status != LifecycleStatus::Active
            || prompt.purpose != PromptPurpose::CompanionSoulWriter
        {
            return Err(CompanionSoulWriterExecutionError::InvalidOwnership {
                reason: "run belongs to another job, or the prompt differs from the run snapshot or is not an active prompt of the right purpose",
            });
        }
        let replayed = !run.rounds.is_empty();
        if run.rounds.last().is_some_and(|round| round.completed) {
            return completed_result(&run, replayed);
        }
        let target = run
            .rounds
            .last()
            .map_or(SoulWriterProfileTarget::Primary, |round| {
                round.profile_target
            });
        if run.rounds.len() >= MAX_SOUL_WRITER_ROUNDS {
            return draft_result(&run, target, replayed);
        }
        match self
            .run_target(&mut run, prompt, handle, stream_sink, now, target, replayed)
            .await
        {
            Ok(result) => Ok(result),
            Err(CompanionSoulWriterExecutionError::Cancelled) => {
                Err(CompanionSoulWriterExecutionError::Cancelled)
            }
            Err(
                error @ (CompanionSoulWriterExecutionError::Run(_)
                | CompanionSoulWriterExecutionError::ReplayCleanup { .. }),
            ) => Err(error),
            Err(_primary_error)
                if target == SoulWriterProfileTarget::Primary
                    && run.fallback_profile.as_ref().is_some_and(|fallback| {
                        fallback.chat_profile.model_profile_id
                            != run.primary_profile.chat_profile.model_profile_id
                    })
                    && run.rounds.len() < MAX_SOUL_WRITER_ROUNDS =>
            {
                self.run_target(
                    &mut run,
                    prompt,
                    handle,
                    stream_sink,
                    now,
                    SoulWriterProfileTarget::Fallback,
                    replayed,
                )
                .await
            }
            Err(error) => Err(error),
        }
    }

    /// One model's tool loop. Once the model has returned tool calls, a later
    /// round without calls, a provider failure or the round cap ends the loop
    /// with the partial draft. A model that never returned calls gets one
    /// structured-output request on the same model, whose parsed operations
    /// all apply whether or not they include `done`.
    #[allow(clippy::too_many_arguments)]
    async fn run_target(
        &self,
        run: &mut CompanionSoulWriterRun,
        prompt: &PromptDocument,
        handle: &JobHandle,
        stream_sink: Option<RequestId>,
        now: TimestampMillis,
        target: SoulWriterProfileTarget,
        replayed: bool,
    ) -> Result<CompanionSoulWriterExecutionResult, CompanionSoulWriterExecutionError> {
        if handle.cancellation_token().is_cancelled() {
            return Err(CompanionSoulWriterExecutionError::Cancelled);
        }
        let text = SoulWriterRequestText::load(self.repository, run)?;
        let mut tool_usage = None;
        loop {
            if handle.cancellation_token().is_cancelled() {
                return Err(CompanionSoulWriterExecutionError::Cancelled);
            }
            if run.rounds.len() >= MAX_SOUL_WRITER_ROUNDS {
                return draft_result(run, target, replayed);
            }
            let request = build_request(run, prompt, &text, handle, stream_sink, target, false)?;
            let outcome = match crate::jobs::job_inference_usage::run_job_inference(
                self.repository,
                self.inference,
                handle.id(),
                request,
                now,
            )
            .await
            {
                Ok(outcome) => outcome,
                Err(crate::jobs::job_inference_usage::JobInferenceError::Evidence { reason }) => {
                    return Err(CompanionSoulWriterExecutionError::Run(
                        CompanionSoulWriterRunRepositoryError::Failure { reason },
                    ));
                }
                Err(crate::jobs::job_inference_usage::JobInferenceError::Provider(
                    PortError::Cancelled,
                )) => {
                    return Err(CompanionSoulWriterExecutionError::Cancelled);
                }
                Err(crate::jobs::job_inference_usage::JobInferenceError::Provider(error)) => {
                    tracing::warn!(?error, "Soul writer tool round failed at the provider");
                    if has_rounds(run, target) {
                        return draft_result(run, target, replayed);
                    }
                    break;
                }
            };
            if handle.cancellation_token().is_cancelled()
                || matches!(outcome.finish_reason, FinishReason::Cancelled)
            {
                cleanup(self.repository, &outcome)?;
                return Err(CompanionSoulWriterExecutionError::Cancelled);
            }
            let calls = usable_calls(&outcome);
            cleanup(self.repository, &outcome)?;
            let calls = match calls {
                Ok(calls) if !calls.is_empty() => calls,
                Ok(_) | Err(CompanionSoulWriterExecutionError::InvalidResponse { .. }) => {
                    if has_rounds(run, target) {
                        return draft_result(run, target, replayed);
                    }
                    tool_usage = outcome.usage.clone();
                    break;
                }
                Err(error) => return Err(error),
            };
            *run = commit_round(
                self.repository,
                self.job_attempt,
                run,
                target,
                calls,
                now,
                (outcome.usage.clone(), None),
            )?;
            if run.rounds.last().is_some_and(|round| round.completed) {
                return completed_result(run, replayed);
            }
        }
        let fallback = build_request(run, prompt, &text, handle, stream_sink, target, true)?;
        let fallback_outcome = crate::jobs::job_inference_usage::run_job_inference(
            self.repository,
            self.inference,
            handle.id(),
            fallback,
            now,
        )
        .await
        .map_err(|error| {
            let error = match error {
                crate::jobs::job_inference_usage::JobInferenceError::Evidence { reason } => {
                    return CompanionSoulWriterExecutionError::Run(
                        CompanionSoulWriterRunRepositoryError::Failure { reason },
                    );
                }
                crate::jobs::job_inference_usage::JobInferenceError::Provider(error) => error,
            };
            if matches!(error, PortError::Cancelled) {
                CompanionSoulWriterExecutionError::Cancelled
            } else {
                CompanionSoulWriterExecutionError::Inference(error)
            }
        })?;
        if handle.cancellation_token().is_cancelled()
            || matches!(fallback_outcome.finish_reason, FinishReason::Cancelled)
        {
            cleanup(self.repository, &fallback_outcome)?;
            return Err(CompanionSoulWriterExecutionError::Cancelled);
        }
        let calls = fallback_calls(&fallback_outcome, run);
        cleanup(self.repository, &fallback_outcome)?;
        *run = commit_round(
            self.repository,
            self.job_attempt,
            run,
            target,
            calls?,
            now,
            (tool_usage, fallback_outcome.usage.clone()),
        )?;
        draft_result(run, target, replayed)
    }
}

fn has_rounds(run: &CompanionSoulWriterRun, target: SoulWriterProfileTarget) -> bool {
    run.rounds
        .iter()
        .any(|round| round.profile_target == target)
}

/// The draft of the target's latest round, returned when the loop ends
/// without `done`.
fn draft_result(
    run: &CompanionSoulWriterRun,
    target: SoulWriterProfileTarget,
    replayed: bool,
) -> Result<CompanionSoulWriterExecutionResult, CompanionSoulWriterExecutionError> {
    let round = run
        .rounds
        .iter()
        .rev()
        .find(|round| round.profile_target == target)
        .ok_or(CompanionSoulWriterExecutionError::RoundLimit)?;
    Ok(CompanionSoulWriterExecutionResult {
        draft: round.resulting_draft.clone(),
        rounds: u32::try_from(run.rounds.len())
            .map_err(|_| CompanionSoulWriterExecutionError::RoundLimit)?,
        replayed,
    })
}

fn usable_calls(
    outcome: &InferenceOutcome,
) -> Result<Vec<ProposedToolCall>, CompanionSoulWriterExecutionError> {
    let candidate = valid_candidate(outcome)?;
    let mut calls = Vec::new();
    for call in &candidate.tool_calls {
        if call.validate().is_ok() {
            calls.push(call.clone());
            if call.name == lettuce_companions::SOUL_WRITER_DONE_TOOL_NAME {
                break;
            }
        }
    }
    Ok(calls)
}

fn fallback_calls(
    outcome: &InferenceOutcome,
    run: &CompanionSoulWriterRun,
) -> Result<Vec<ProposedToolCall>, CompanionSoulWriterExecutionError> {
    let candidate = valid_candidate(outcome)?;
    let text = candidate
        .parts
        .iter()
        .filter_map(|part| match part {
            MessagePart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    let mut calls =
        parse_soul_writer_fallback_calls(&text, run.fallback_format).map_err(|error| {
            CompanionSoulWriterExecutionError::InvalidResponse {
                reason: error.to_string(),
            }
        })?;
    if calls.is_empty() {
        return Err(CompanionSoulWriterExecutionError::InvalidResponse {
            reason: "fallback reply produced no tool calls".to_owned(),
        });
    }
    if let Some(done) = calls
        .iter()
        .position(|call| call.name == lettuce_companions::SOUL_WRITER_DONE_TOOL_NAME)
    {
        calls.truncate(done + 1);
    }
    Ok(calls)
}

fn valid_candidate(
    outcome: &InferenceOutcome,
) -> Result<&lettuce_conversations::InferenceCandidate, CompanionSoulWriterExecutionError> {
    if let Err(error) = outcome.validate() {
        return Err(CompanionSoulWriterExecutionError::InvalidResponse {
            reason: format!("outcome failed validation: {error}"),
        });
    }
    if outcome.candidates.len() != 1 {
        return Err(CompanionSoulWriterExecutionError::InvalidResponse {
            reason: "outcome has more or fewer than one candidate".to_owned(),
        });
    }
    if matches!(outcome.finish_reason, FinishReason::Error) {
        return Err(CompanionSoulWriterExecutionError::InvalidResponse {
            reason: "provider finished with an error".to_owned(),
        });
    }
    if matches!(outcome.finish_reason, FinishReason::Cancelled) {
        return Err(CompanionSoulWriterExecutionError::Cancelled);
    }
    Ok(&outcome.candidates[0])
}

fn commit_round<R: CompanionSoulWriterRunRepository + ?Sized>(
    repository: &R,
    job_attempt: Option<u32>,
    run: &CompanionSoulWriterRun,
    profile_target: SoulWriterProfileTarget,
    calls: Vec<ProposedToolCall>,
    now: TimestampMillis,
    usage: (
        Option<lettuce_conversations::InferenceUsage>,
        Option<lettuce_conversations::InferenceUsage>,
    ),
) -> Result<CompanionSoulWriterRun, CompanionSoulWriterExecutionError> {
    let (usage, fallback_usage) = usage;
    let current = run
        .rounds
        .iter()
        .rev()
        .find(|round| round.profile_target == profile_target)
        .map_or(&run.starting_draft, |round| &round.resulting_draft);
    let reduction = reduce_soul_writer_calls(Some(current), &calls, now);
    repository
        .commit_companion_soul_writer_round_for_job_attempt(
            run.request_id,
            CompanionSoulWriterRoundCheckpoint {
                usage,
                fallback_usage,
                ordinal: u32::try_from(run.rounds.len())
                    .map_err(|_| CompanionSoulWriterExecutionError::RoundLimit)?,
                profile_target,
                calls,
                resulting_draft: reduction.draft,
                completed: reduction.completed,
                reduced_at: now,
            },
            job_attempt,
        )
        .map_err(CompanionSoulWriterExecutionError::Run)
}

fn completed_result(
    run: &CompanionSoulWriterRun,
    replayed: bool,
) -> Result<CompanionSoulWriterExecutionResult, CompanionSoulWriterExecutionError> {
    let round = run.rounds.last().filter(|round| round.completed).ok_or(
        CompanionSoulWriterExecutionError::InvalidResponse {
            reason: "the last round is not completed".to_owned(),
        },
    )?;
    Ok(CompanionSoulWriterExecutionResult {
        draft: round.resulting_draft.clone(),
        rounds: u32::try_from(run.rounds.len())
            .map_err(|_| CompanionSoulWriterExecutionError::RoundLimit)?,
        replayed,
    })
}

/// Catalog text a Soul-writer request needs, rendered once per target before
/// any provider call so an unusable edit fails before inference.
struct SoulWriterRequestText {
    tools: lettuce_conversations::ToolRequest,
    fallback: String,
}

impl SoulWriterRequestText {
    fn load<R: crate::generation::runtime_text::RuntimeTextSource + ?Sized>(
        repository: &R,
        run: &CompanionSoulWriterRun,
    ) -> Result<Self, CompanionSoulWriterExecutionError> {
        let text = crate::generation::runtime_text::RuntimeText::load(
            repository,
            crate::BuiltInPromptId::CompanionRuntime,
        )
        .map_err(|error| CompanionSoulWriterExecutionError::InvalidPrompt {
            reason: error.to_string(),
        })?;
        let fallback = [
            soul_writer_fallback_prompt_key(run.fallback_format),
            soul_writer_fact_fallback_prompt_key(run.fallback_format),
        ]
        .into_iter()
        .map(|key| text.render_with(key, []))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| CompanionSoulWriterExecutionError::InvalidPrompt {
            reason: error.to_string(),
        })?
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
        Ok(Self {
            tools: soul_writer_tool_request(&|key| text.render_with(key, []).unwrap_or_default()),
            fallback,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn build_request(
    run: &CompanionSoulWriterRun,
    prompt: &PromptDocument,
    text: &SoulWriterRequestText,
    handle: &JobHandle,
    stream_sink: Option<RequestId>,
    target: SoulWriterProfileTarget,
    structured_fallback: bool,
) -> Result<InferenceRequest, CompanionSoulWriterExecutionError> {
    let mut context = render_context(run, prompt, target)?;
    let profile = profile_for(run, target)?;
    if !structured_fallback {
        replay_rounds(run, target, &mut context)?;
    } else {
        context.messages.push(ProviderNeutralMessage {
            role: MessageRole::User,
            parts: vec![ProviderContextPart::Text {
                text: text.fallback.clone(),
            }],
        });
    }
    let suffix = match (target, structured_fallback) {
        (SoulWriterProfileTarget::Primary, false) => "primary",
        (SoulWriterProfileTarget::Primary, true) => "primary-structured",
        (SoulWriterProfileTarget::Fallback, false) => "fallback",
        (SoulWriterProfileTarget::Fallback, true) => "fallback-structured",
    };
    let mut profile = profile.clone();
    profile.tool_policy = if structured_fallback {
        ToolPolicy::Disabled
    } else {
        ToolPolicy::Required
    };
    profile.output_policy = OutputPolicy::Plain;
    let request = InferenceRequest {
        turn_id: GenerationTurnId::from_uuid(Uuid::new_v5(
            &run.job_id.as_uuid(),
            b"companion-soul-writer",
        )),
        attempt_id: GenerationAttemptId::from_uuid(Uuid::new_v5(
            &run.job_id.as_uuid(),
            suffix.as_bytes(),
        )),
        operation: GenerationOperation::Send,
        profile,
        context,
        cancellation: Some(handle.id()),
        stream_sink,
        media_grants: Vec::new(),
        tools: (!structured_fallback).then(|| text.tools.clone()),
        prompt_cache_key: None,
    };
    request
        .validate()
        .map_err(|error| CompanionSoulWriterExecutionError::InvalidPrompt {
            reason: error.to_string(),
        })?;
    Ok(request)
}

fn profile_for(
    run: &CompanionSoulWriterRun,
    target: SoulWriterProfileTarget,
) -> Result<&ResolvedInferenceProfile, CompanionSoulWriterExecutionError> {
    match target {
        SoulWriterProfileTarget::Primary => Ok(&run.primary_profile),
        SoulWriterProfileTarget::Fallback => run.fallback_profile.as_ref().ok_or(
            CompanionSoulWriterExecutionError::InvalidOwnership {
                reason: "run has no fallback profile",
            },
        ),
    }
}

fn render_context(
    run: &CompanionSoulWriterRun,
    prompt: &PromptDocument,
    target: SoulWriterProfileTarget,
) -> Result<ProviderNeutralContext, CompanionSoulWriterExecutionError> {
    let values = &run.prompt_values;
    let mut render_values = PromptRenderValues {
        character_name: values.character_name.clone(),
        character_description: values.character_description.clone(),
        ..PromptRenderValues::default()
    };
    for (variable, value) in [
        (
            PromptVariable::CharacterDefinition,
            &values.character_definition,
        ),
        (
            PromptVariable::CharacterDescription,
            &values.character_description,
        ),
        (PromptVariable::OpeningContext, &values.opening_context),
        (PromptVariable::CurrentSoul, &values.current_soul),
        (PromptVariable::UserNotes, &values.user_notes),
    ] {
        render_values.purpose_values.insert(variable, value.clone());
    }
    let rendered = render_prompt(
        prompt,
        &PromptRenderContext {
            conditions: lettuce_context::PromptConditionContext {
                chat_mode: PromptEntryChatMode::Direct,
                info_source: PromptEntryInfoSource::Messages,
                message_count: 0,
                participant_count: 2,
                companion_mode_enabled: true,
                provider_id: Some(profile_for(run, target)?.chat_profile.provider_kind.clone()),
                ..Default::default()
            },
            values: render_values,
        },
    )?;
    let mut messages = rendered
        .relative
        .iter()
        .map(rendered_message)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| CompanionSoulWriterExecutionError::InvalidPrompt {
            reason: error.to_string(),
        })?;
    let in_chat = rendered
        .in_chat
        .iter()
        .map(|entry| {
            rendered_message(entry)
                .map(|message| (entry.depth, message))
                .map_err(|error| CompanionSoulWriterExecutionError::InvalidPrompt {
                    reason: error.to_string(),
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    insert_in_chat_messages(&mut messages, in_chat);
    if !values.final_instruction.trim().is_empty() {
        messages.push(ProviderNeutralMessage {
            role: MessageRole::User,
            parts: vec![ProviderContextPart::Text {
                text: values.final_instruction.clone(),
            }],
        });
    }
    let input_bytes = text_bytes(&messages)?;
    Ok(ProviderNeutralContext {
        messages,
        attributions: ContextAttributions {
            usage_snapshot: Some(lettuce_conversations::UsageRecordSnapshot {
                character_name: (!values.character_name.trim().is_empty())
                    .then(|| values.character_name.clone()),
                operation_kind: Some("reply_helper".into()),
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

fn replay_rounds(
    run: &CompanionSoulWriterRun,
    target: SoulWriterProfileTarget,
    context: &mut ProviderNeutralContext,
) -> Result<(), CompanionSoulWriterExecutionError> {
    let mut draft = run.starting_draft.clone();
    for round in run
        .rounds
        .iter()
        .filter(|round| round.profile_target == target)
    {
        let reduction = reduce_soul_writer_calls(Some(&draft), &round.calls, round.reduced_at);
        let executions = round
            .calls
            .iter()
            .enumerate()
            .zip(reduction.results)
            .map(|((index, call), result)| {
                let id = ToolExecutionId::from_uuid(Uuid::new_v5(
                    &run.job_id.as_uuid(),
                    format!("soul-writer-{}-{index}", round.ordinal).as_bytes(),
                ));
                let provider_replay = call.provider_replay.clone();
                (
                    ProviderContextPart::ToolCall(TranscriptToolCall {
                        execution_id: id,
                        provider_call_id: call.provider_call_id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                        raw_arguments: call.raw_arguments.clone(),
                        provider_replay,
                    }),
                    ProviderContextPart::ToolResult(TranscriptToolResult {
                        execution_id: id,
                        provider_call_id: call.provider_call_id.clone(),
                        name: call.name.clone(),
                        output: ToolOutput {
                            value: result,
                            is_error: false,
                        },
                    }),
                )
            })
            .collect::<Vec<_>>();
        if !executions.is_empty() {
            context.messages.push(ProviderNeutralMessage {
                role: MessageRole::Assistant,
                parts: executions.iter().map(|(call, _)| call.clone()).collect(),
            });
            context.messages.push(ProviderNeutralMessage {
                role: MessageRole::User,
                parts: executions.into_iter().map(|(_, result)| result).collect(),
            });
        }
        draft = reduction.draft;
    }
    Ok(())
}

fn text_bytes(
    messages: &[ProviderNeutralMessage],
) -> Result<u32, CompanionSoulWriterExecutionError> {
    messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter_map(|part| match part {
            ProviderContextPart::Text { text } => Some(text.len()),
            _ => None,
        })
        .try_fold(0usize, usize::checked_add)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or(CompanionSoulWriterExecutionError::ContextTooLarge {
            reason: "prompt text exceeds the byte limit",
        })
}

fn cleanup<R: ProviderReplayArtifactPort + ?Sized>(
    repository: &R,
    outcome: &InferenceOutcome,
) -> Result<(), CompanionSoulWriterExecutionError> {
    cleanup_outcome_replays(repository, outcome).map_err(|error| {
        CompanionSoulWriterExecutionError::ReplayCleanup {
            reason: error.to_string(),
        }
    })
}
