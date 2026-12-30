use std::collections::{BTreeMap, BTreeSet};

use chrono::{Local, LocalResult, TimeZone};
use lettuce_companions::GroupCompanionRepository;
use lettuce_context::{
    LifecycleStatus, PromptDocument, PromptEntryChatMode, PromptEntryInfoSource, PromptEntryRole,
    PromptPurpose, PromptRenderContext, PromptRenderError, PromptVariable, render_prompt,
};
use lettuce_conversations::{
    ContextAttributions, ContextBudgetReport, ConversationReader, ConversationRepositoryError,
    FinishReason, GenerationOperation, InferenceOutcome, InferencePort, InferenceRequest,
    MessagePart, MessageRenderSource, MessageRole, PortError, PromptAttribution,
    ProviderContextPart, ProviderNeutralContext, ProviderNeutralMessage,
    ProviderReplayArtifactPort, ToolPolicy,
};
use lettuce_jobs::handle::JobHandle;
use lettuce_memory::{
    DynamicMemoryAttempt, DynamicMemoryAttemptStatus, DynamicMemoryInferenceRound,
    DynamicMemoryRoundFinishReason, DynamicMemoryRoundKind, DynamicMemoryRun,
    DynamicMemoryRunRepository, DynamicMemoryRunRepositoryError,
    DynamicMemoryStructuredFallbackFormat, MemoryPolicy, MemoryRepository, MemoryRepositoryError,
    MemorySpaceSnapshot, NewDynamicMemoryInferenceRound, NewDynamicMemoryToolCall,
    memory_operations_fallback_prompt_key, parse_memory_operations_from_text,
};
use lettuce_types::{
    DynamicMemoryAttemptId, DynamicMemoryRunId, GenerationAttemptId, GenerationTurnId, MessageId,
    RequestId, TimestampMillis, ToolExecutionId,
};
use lettuce_usage::JobUsageLedger;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionMemoryFirstRoundResult {
    pub round: DynamicMemoryInferenceRound,
    pub replayed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum CompanionMemoryInferenceError {
    #[error("background memory ownership is invalid: {reason}")]
    InvalidOwnership { reason: &'static str },
    #[error("background memory prompt is invalid: {reason}")]
    InvalidPrompt { reason: String },
    #[error("background memory source content is invalid: {reason}")]
    InvalidSource { reason: &'static str },
    #[error("background memory request is too large: {reason}")]
    ContextTooLarge { reason: &'static str },
    #[error("background memory contains an unknown token count")]
    UnknownTokenCount,
    #[error("background memory inference was cancelled")]
    Cancelled,
    #[error("background memory inference returned multiple candidates: {reason}")]
    MultipleCandidates { reason: String },
    #[error("background memory inference returned no tool calls: {reason}")]
    NoToolCalls { reason: String },
    #[error("background memory response could not be processed: {reason}")]
    InvalidResponse { reason: String },
    #[error(
        "background memory inference returned inconsistent protected replay material: {reason}"
    )]
    InvalidSignedReplay { reason: &'static str },
    #[error("background memory conversation read failed: {0}")]
    Conversation(ConversationRepositoryError),
    #[error("background memory read failed: {0}")]
    Memory(MemoryRepositoryError),
    #[error("background memory run failed: {0}")]
    Run(DynamicMemoryRunRepositoryError),
    #[error("background memory prompt rendering failed: {0}")]
    Prompt(PromptRenderError),
    #[error("background memory provider failed: {0}")]
    Inference(PortError),
    #[error("background memory provider replay cleanup failed: {reason}")]
    ReplayCleanup { reason: String },
}

#[derive(Debug)]
pub struct CompanionMemoryInferenceCoordinator<'a, R: ?Sized, C: ?Sized, I: ?Sized> {
    repository: &'a R,
    conversations: &'a C,
    inference: &'a I,
}

impl<
    'a,
    R: DynamicMemoryRunRepository
        + MemoryRepository
        + ProviderReplayArtifactPort
        + JobUsageLedger
        + crate::generation::runtime_text::RuntimeTextSource
        + GroupCompanionRepository
        + ?Sized,
    C: ConversationReader + ?Sized,
    I: InferencePort + ?Sized,
> CompanionMemoryInferenceCoordinator<'a, R, C, I>
{
    #[must_use]
    pub const fn new(repository: &'a R, conversations: &'a C, inference: &'a I) -> Self {
        Self {
            repository,
            conversations,
            inference,
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn run_first_round(
        &self,
        run_id: DynamicMemoryRunId,
        attempt_id: DynamicMemoryAttemptId,
        prompt: &PromptDocument,
        previous_summary: &str,
        policy: &MemoryPolicy,
        cast: &crate::MemoryCast,
        handle: &JobHandle,
        stream_sink: Option<RequestId>,
        now: TimestampMillis,
    ) -> Result<CompanionMemoryFirstRoundResult, CompanionMemoryInferenceError> {
        let run = self
            .repository
            .load_dynamic_memory_run(run_id)
            .map_err(CompanionMemoryInferenceError::Run)?;
        let attempt = self
            .repository
            .load_dynamic_memory_attempt(attempt_id)
            .map_err(CompanionMemoryInferenceError::Run)?;
        validate_ownership(&run, &attempt, handle)?;

        let rounds = self
            .repository
            .list_dynamic_memory_inference_rounds(run.id, attempt.id)
            .map_err(CompanionMemoryInferenceError::Run)?;
        if let Some(first) = rounds.first() {
            if first.run_id != run.id || first.attempt_id != attempt.id {
                return Err(CompanionMemoryInferenceError::InvalidOwnership {
                    reason: "stored first round belongs to another run or attempt",
                });
            }
            if first.ordinal != 0 {
                return Err(CompanionMemoryInferenceError::InvalidOwnership {
                    reason: "stored first round is not ordinal zero",
                });
            }
            return Ok(CompanionMemoryFirstRoundResult {
                round: first.clone(),
                replayed: true,
            });
        }

        if handle.cancellation_token().is_cancelled() {
            self.cancel_attempt(&attempt, now)?;
            return Err(CompanionMemoryInferenceError::Cancelled);
        }
        let aggregate = self
            .conversations
            .get(run.conversation_id)
            .map_err(CompanionMemoryInferenceError::Conversation)?;
        let memory = self
            .repository
            .get(run.space_id)
            .map_err(CompanionMemoryInferenceError::Memory)?
            .ok_or(CompanionMemoryInferenceError::InvalidOwnership {
                reason: "memory space of the run does not exist",
            })?;
        if memory.id != run.space_id {
            return Err(CompanionMemoryInferenceError::InvalidOwnership {
                reason: "memory space id differs from the run space",
            });
        }
        let sources = materialize_sources(self.conversations, &run)?;
        let group_companion_members = run
            .group_companion_members
            .iter()
            .map(|(label, character_id)| {
                let name = cast
                    .character_name(*character_id)
                    .unwrap_or(label)
                    .to_owned();
                (label.clone(), *character_id, name)
            })
            .collect::<Vec<_>>();
        let text = crate::generation::runtime_text::RuntimeText::load(
            self.repository,
            crate::BuiltInPromptId::MemoryRuntime,
        )
        .map_err(|error| CompanionMemoryInferenceError::InvalidPrompt {
            reason: format!("memory runtime prompt text could not be loaded: {error}"),
        })?;
        let source_audiences = if run.group_companion_members.is_empty() {
            BTreeMap::new()
        } else {
            self.repository
                .branch_audience(run.conversation_id, run.branch_id)
                .map_err(|error| CompanionMemoryInferenceError::InvalidPrompt {
                    reason: format!("the group message audience could not be read: {error:?}"),
                })?
                .audience
        };
        let request = build_first_request(
            &run,
            &attempt,
            prompt,
            &text,
            previous_summary,
            policy,
            &memory,
            &sources,
            cast,
            &source_audiences,
            &group_companion_members,
            aggregate.conversation.kind.is_group(),
            aggregate.conversation.participants.len(),
            handle,
            stream_sink,
            now,
        )?;
        let request_context = request.context.clone();
        let outcome = match run_memory_request_with_fallback(
            self.repository,
            self.inference,
            handle,
            request,
            run.structured_fallback_format,
            MemoryFallbackKind::Operations,
            now,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(CompanionMemoryInferenceError::Cancelled) => {
                self.cancel_attempt(&attempt, now)?;
                return Err(CompanionMemoryInferenceError::Cancelled);
            }
            Err(error) => return Err(error),
        };
        if handle.cancellation_token().is_cancelled() {
            cleanup_outcome_replays(self.repository, &outcome)?;
            self.cancel_attempt(&attempt, now)?;
            return Err(CompanionMemoryInferenceError::Cancelled);
        }
        let planned = match plan_memory_round(
            &run,
            0,
            DynamicMemoryRoundKind::Manager,
            request_context,
            &outcome,
            now,
        ) {
            Ok(round) => round,
            Err(CompanionMemoryInferenceError::Cancelled) => {
                cleanup_outcome_replays(self.repository, &outcome)?;
                self.cancel_attempt(&attempt, now)?;
                return Err(CompanionMemoryInferenceError::Cancelled);
            }
            Err(error) => {
                cleanup_outcome_replays(self.repository, &outcome)?;
                return Err(error);
            }
        };
        let round = match self
            .repository
            .admit_dynamic_memory_inference_round(run.id, attempt.id, 0, 0, planned)
        {
            Ok(round) => round,
            Err(error) => {
                cleanup_outcome_replays(self.repository, &outcome)?;
                return Err(CompanionMemoryInferenceError::Run(error));
            }
        };
        Ok(CompanionMemoryFirstRoundResult {
            round,
            replayed: false,
        })
    }

    fn cancel_attempt(
        &self,
        attempt: &DynamicMemoryAttempt,
        now: TimestampMillis,
    ) -> Result<(), CompanionMemoryInferenceError> {
        self.repository
            .transition_dynamic_memory_attempt(
                attempt.id,
                attempt.revision,
                DynamicMemoryAttemptStatus::Cancelled,
                None,
                now,
            )
            .map_err(CompanionMemoryInferenceError::Run)?;
        Ok(())
    }
}

/// Which structured fallback a request falls back to when the model answers
/// without tool calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemoryFallbackKind {
    Operations,
    Repairs,
}

impl MemoryFallbackKind {
    fn prompt_key(self, format: DynamicMemoryStructuredFallbackFormat) -> &'static str {
        match self {
            Self::Operations => memory_operations_fallback_prompt_key(format),
            Self::Repairs => lettuce_memory::memory_repairs_fallback_prompt_key(format),
        }
    }

    /// A repair response is re-checked after parsing, and the structured
    /// fallback still runs when no usable `retag_memory` call came back.
    fn accepts(self, outcome: &InferenceOutcome) -> bool {
        match self {
            Self::Operations => true,
            Self::Repairs => {
                !crate::companion::companion_memory_repair::repaired_categories(outcome).is_empty()
            }
        }
    }
}

#[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
pub(crate) async fn run_memory_request_with_fallback<R, I>(
    repository: &R,
    inference: &I,
    handle: &JobHandle,
    request: InferenceRequest,
    format: DynamicMemoryStructuredFallbackFormat,
    kind: MemoryFallbackKind,
    now: TimestampMillis,
) -> Result<InferenceOutcome, CompanionMemoryInferenceError>
where
    I: InferencePort + ?Sized,
    R: JobUsageLedger
        + ProviderReplayArtifactPort
        + crate::generation::runtime_text::RuntimeTextSource
        + ?Sized,
{
    use crate::jobs::job_inference_usage::{JobInferenceError, run_job_inference};

    let primary =
        match run_job_inference(repository, inference, handle.id(), request.clone(), now).await {
            Ok(outcome) if outcome.finish_reason == FinishReason::Cancelled => {
                cleanup_outcome_replays(repository, &outcome)?;
                return Err(CompanionMemoryInferenceError::Cancelled);
            }
            Ok(outcome) if outcome_has_tool_calls(&outcome) && kind.accepts(&outcome) => {
                return Ok(outcome);
            }
            Ok(outcome) => Some(outcome),
            Err(JobInferenceError::Provider(PortError::Cancelled)) => {
                return Err(CompanionMemoryInferenceError::Cancelled);
            }
            Err(JobInferenceError::Evidence { reason }) => {
                tracing::warn!(%reason, "dynamic-memory inference usage evidence failed");
                return Err(CompanionMemoryInferenceError::Run(
                    DynamicMemoryRunRepositoryError::Storage {
                        reason: "inference usage evidence could not be recorded",
                    },
                ));
            }
            Err(JobInferenceError::Provider(_)) => None,
        };
    if handle.cancellation_token().is_cancelled() {
        if let Some(primary) = &primary {
            cleanup_outcome_replays(repository, primary)?;
        }
        return Err(CompanionMemoryInferenceError::Cancelled);
    }
    let fallback_prompt = crate::generation::runtime_text::RuntimeText::load(
        repository,
        crate::BuiltInPromptId::MemoryRuntime,
    )
    .and_then(|text| text.render_with(kind.prompt_key(format), []));
    let fallback_prompt = match fallback_prompt {
        Ok(prompt) => prompt,
        Err(error) => {
            if let Some(primary) = &primary {
                cleanup_outcome_replays(repository, primary)?;
            }
            return Err(CompanionMemoryInferenceError::InvalidPrompt {
                reason: format!("fallback prompt could not be rendered: {error}"),
            });
        }
    };
    let mut fallback = request;
    fallback.profile.tool_policy = ToolPolicy::Disabled;
    fallback.profile.output_policy = lettuce_conversations::OutputPolicy::Plain;
    fallback.tools = None;
    fallback.context.messages.push(ProviderNeutralMessage {
        role: MessageRole::User,
        parts: vec![ProviderContextPart::Text {
            text: fallback_prompt,
        }],
    });
    if let Err(error) = fallback.validate() {
        if let Some(primary) = &primary {
            cleanup_outcome_replays(repository, primary)?;
        }
        return Err(CompanionMemoryInferenceError::InvalidPrompt {
            reason: format!("fallback request failed validation: {error}"),
        });
    }
    let mut outcome = match run_job_inference(repository, inference, handle.id(), fallback, now)
        .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            if let Some(primary) = &primary {
                cleanup_outcome_replays(repository, primary)?;
            }
            return Err(match error {
                JobInferenceError::Provider(PortError::Cancelled) => {
                    CompanionMemoryInferenceError::Cancelled
                }
                JobInferenceError::Provider(error) => {
                    CompanionMemoryInferenceError::Inference(error)
                }
                JobInferenceError::Evidence { reason } => {
                    tracing::warn!(%reason, "dynamic-memory fallback usage evidence failed");
                    CompanionMemoryInferenceError::Run(DynamicMemoryRunRepositoryError::Storage {
                        reason: "fallback inference usage evidence could not be recorded",
                    })
                }
            });
        }
    };
    let parsed = parse_fallback_outcome(&mut outcome, format, kind);
    if let Err(error) = parsed {
        if let Some(primary) = &primary {
            cleanup_outcome_replays(repository, primary)?;
        }
        cleanup_outcome_replays(repository, &outcome)?;
        return Err(error);
    }
    if let Some(primary) = &primary {
        cleanup_outcome_replays(repository, primary)?;
    }
    if let Some(primary_usage) = primary.as_ref().and_then(|outcome| outcome.usage.as_ref()) {
        match &mut outcome.usage {
            Some(usage) => {
                usage.provider_reported_cost = usage
                    .provider_reported_cost
                    .zip(primary_usage.provider_reported_cost)
                    .and_then(|(a, b)| a.checked_add(b));
                usage.cache_write_tokens = usage
                    .cache_write_tokens
                    .zip(primary_usage.cache_write_tokens)
                    .and_then(|(a, b)| a.checked_add(b));
                usage.web_search_requests = usage
                    .web_search_requests
                    .zip(primary_usage.web_search_requests)
                    .and_then(|(a, b)| a.checked_add(b));
                usage.cached_input_tokens = usage
                    .cached_input_tokens
                    .zip(primary_usage.cached_input_tokens)
                    .and_then(|(a, b)| a.checked_add(b));
                usage.reasoning_tokens = usage
                    .reasoning_tokens
                    .zip(primary_usage.reasoning_tokens)
                    .and_then(|(a, b)| a.checked_add(b));
                usage.image_tokens = usage
                    .image_tokens
                    .zip(primary_usage.image_tokens)
                    .and_then(|(a, b)| a.checked_add(b));
                usage.audio_tokens = usage
                    .audio_tokens
                    .zip(primary_usage.audio_tokens)
                    .and_then(|(a, b)| a.checked_add(b));
                usage.total_tokens = (usage.total_tokens.is_some()
                    || primary_usage.total_tokens.is_some())
                .then(|| {
                    usage
                        .effective_total_tokens()
                        .saturating_add(primary_usage.effective_total_tokens())
                });
                usage.input_tokens = usage
                    .input_tokens
                    .saturating_add(primary_usage.input_tokens);
                usage.output_tokens = usage
                    .output_tokens
                    .saturating_add(primary_usage.output_tokens);
            }
            None => outcome.usage = Some(primary_usage.clone()),
        }
    }
    Ok(outcome)
}

fn parse_fallback_outcome(
    outcome: &mut InferenceOutcome,
    format: DynamicMemoryStructuredFallbackFormat,
    kind: MemoryFallbackKind,
) -> Result<(), CompanionMemoryInferenceError> {
    match outcome.finish_reason {
        FinishReason::Cancelled => return Err(CompanionMemoryInferenceError::Cancelled),
        FinishReason::Error => {
            return Err(CompanionMemoryInferenceError::InvalidResponse {
                reason: "fallback returned an error completion".to_owned(),
            });
        }
        FinishReason::Stop | FinishReason::Length => {}
    }
    outcome
        .validate()
        .map_err(|error| CompanionMemoryInferenceError::InvalidResponse {
            reason: format!("fallback outcome failed validation: {error}"),
        })?;
    if outcome.candidates.len() != 1 || !outcome.candidates[0].tool_calls.is_empty() {
        return Err(CompanionMemoryInferenceError::InvalidResponse {
            reason: "fallback outcome does not have exactly one candidate without tool calls"
                .to_owned(),
        });
    }
    let text = outcome.candidates[0]
        .parts
        .iter()
        .filter_map(|part| match part {
            MessagePart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    if text.is_empty() {
        return Err(CompanionMemoryInferenceError::NoToolCalls {
            reason: "fallback candidate has no text".to_owned(),
        });
    }
    let mut calls = match kind {
        MemoryFallbackKind::Operations => parse_memory_operations_from_text(&text, format)
            .map_err(|error| CompanionMemoryInferenceError::InvalidResponse {
                reason: format!("fallback operations could not be parsed: {error}"),
            })?,
        MemoryFallbackKind::Repairs => {
            lettuce_memory::parse_memory_repairs_from_text(&text, format)
                .map_err(|error| CompanionMemoryInferenceError::InvalidResponse {
                    reason: format!("fallback repairs could not be parsed: {error}"),
                })?
                .into_iter()
                .enumerate()
                .map(
                    |(index, (text, category))| lettuce_conversations::ProposedToolCall {
                        provider_call_id: Some(format!("fallback_repair_{}", index + 1)),
                        name: lettuce_memory::MEMORY_REPAIR_TOOL_NAME.to_owned(),
                        arguments: serde_json::json!({
                            "text": text,
                            "category": category.as_str()
                        }),
                        raw_arguments: None,
                        provider_replay: None,
                    },
                )
                .collect()
        }
    };
    if kind == MemoryFallbackKind::Repairs {
        if calls.is_empty() {
            return Err(CompanionMemoryInferenceError::InvalidResponse {
                reason: "fallback repairs text contained no repairs".to_owned(),
            });
        }
    } else if calls.is_empty() {
        calls.push(lettuce_conversations::ProposedToolCall {
            provider_call_id: Some("fallback_done".to_owned()),
            name: "done".to_owned(),
            arguments: serde_json::json!({}),
            raw_arguments: None,
            provider_replay: None,
        });
    }
    for call in &mut calls {
        call.provider_replay = outcome.candidates[0].provider_replay.clone();
    }
    outcome.candidates[0].parts.clear();
    outcome.candidates[0].tool_calls = calls;
    Ok(())
}

fn outcome_has_tool_calls(outcome: &InferenceOutcome) -> bool {
    outcome.candidates.len() == 1 && !outcome.candidates[0].tool_calls.is_empty()
}

fn validate_ownership(
    run: &DynamicMemoryRun,
    attempt: &DynamicMemoryAttempt,
    handle: &JobHandle,
) -> Result<(), CompanionMemoryInferenceError> {
    if attempt.run_id != run.id {
        return Err(CompanionMemoryInferenceError::InvalidOwnership {
            reason: "attempt belongs to another run",
        });
    }
    if attempt.job_id != handle.id() {
        return Err(CompanionMemoryInferenceError::InvalidOwnership {
            reason: "attempt belongs to another job",
        });
    }
    if attempt.status != DynamicMemoryAttemptStatus::Processing {
        return Err(CompanionMemoryInferenceError::InvalidOwnership {
            reason: "attempt is not processing",
        });
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MaterializedSource {
    pub(crate) message_id: lettuce_types::MessageId,
    pub(crate) role: MessageRole,
    pub(crate) effective_time: TimestampMillis,
    /// Known only for generated messages and edits of them.
    pub(crate) author: Option<lettuce_types::ConversationParticipantId>,
    /// The text already opens with the name of a copied message's speaker.
    pub(crate) names_speaker: bool,
    pub(crate) text: String,
}

pub(crate) fn materialize_sources<C: ConversationReader + ?Sized>(
    conversations: &C,
    run: &DynamicMemoryRun,
) -> Result<Vec<MaterializedSource>, CompanionMemoryInferenceError> {
    run.source_messages
        .iter()
        .map(|source| {
            let (parts, author) = match source.render_source {
                MessageRenderSource::Revision(id) => {
                    let revision = conversations
                        .get_message_revision(id)
                        .map_err(CompanionMemoryInferenceError::Conversation)?;
                    if revision.message_id != source.message_id {
                        return Err(CompanionMemoryInferenceError::InvalidSource {
                            reason: "source revision belongs to a different message",
                        });
                    }
                    let author = match revision
                        .supersedes_candidate_id
                        .map(|id| conversations.get_candidate(id))
                    {
                        Some(Ok(candidate)) => Some(candidate.author_participant_id),
                        None | Some(Err(ConversationRepositoryError::NotFound)) => None,
                        Some(Err(error)) => {
                            return Err(CompanionMemoryInferenceError::Conversation(error));
                        }
                    };
                    (revision.parts, author)
                }
                MessageRenderSource::Candidate(id) => {
                    let candidate = conversations
                        .get_candidate(id)
                        .map_err(CompanionMemoryInferenceError::Conversation)?;
                    if candidate.message_id != source.message_id {
                        return Err(CompanionMemoryInferenceError::InvalidSource {
                            reason: "source candidate belongs to a different message",
                        });
                    }
                    if source.role != MessageRole::Assistant {
                        return Err(CompanionMemoryInferenceError::InvalidSource {
                            reason: "source candidate is not an assistant message",
                        });
                    }
                    (candidate.parts, Some(candidate.author_participant_id))
                }
            };
            let speaker = parts.iter().find_map(|part| match part {
                MessagePart::Annotation { annotation } => match &annotation.payload {
                    lettuce_conversations::AnnotationPayload::HistoricalSpeaker {
                        name, ..
                    } => Some(name.clone()),
                    _ => None,
                },
                _ => None,
            });
            let text = parts
                .into_iter()
                .filter_map(|part| match part {
                    MessagePart::Text { text } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let names_speaker = speaker.is_some();
            let text = speaker.map_or_else(|| text.clone(), |name| format!("{name}: {text}"));
            Ok(MaterializedSource {
                message_id: source.message_id,
                role: source.role,
                effective_time: source.effective_time,
                author,
                names_speaker,
                text,
            })
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn build_first_request(
    run: &DynamicMemoryRun,
    attempt: &DynamicMemoryAttempt,
    prompt: &PromptDocument,
    text: &crate::generation::runtime_text::RuntimeText,
    previous_summary: &str,
    policy: &MemoryPolicy,
    memory: &MemorySpaceSnapshot,
    sources: &[MaterializedSource],
    cast: &crate::MemoryCast,
    source_audiences: &BTreeMap<MessageId, BTreeSet<lettuce_types::CharacterId>>,
    group_companion_members: &[(String, lettuce_types::CharacterId, String)],
    is_group: bool,
    participant_count: usize,
    handle: &JobHandle,
    stream_sink: Option<RequestId>,
    now: TimestampMillis,
) -> Result<InferenceRequest, CompanionMemoryInferenceError> {
    if prompt.status != LifecycleStatus::Active {
        return Err(CompanionMemoryInferenceError::InvalidPrompt {
            reason: "memory manager prompt is not active".to_owned(),
        });
    }
    if prompt.purpose != PromptPurpose::DynamicMemoryManager {
        return Err(CompanionMemoryInferenceError::InvalidPrompt {
            reason: "prompt purpose is not dynamic memory manager".to_owned(),
        });
    }
    if memory.id != run.space_id {
        return Err(CompanionMemoryInferenceError::InvalidPrompt {
            reason: "memory snapshot belongs to another space than the run".to_owned(),
        });
    }
    if sources.len() != run.source_messages.len() {
        return Err(CompanionMemoryInferenceError::InvalidPrompt {
            reason: "materialized sources differ from the run source messages".to_owned(),
        });
    }
    policy
        .validate()
        .map_err(|error| CompanionMemoryInferenceError::InvalidPrompt {
            reason: format!("memory policy failed validation: {error}"),
        })?;
    let current_tokens =
        memory
            .items
            .iter()
            .filter(|item| !item.is_cold)
            .try_fold(0u32, |total, item| {
                let count = item
                    .token_count
                    .ok_or(CompanionMemoryInferenceError::UnknownTokenCount)?;
                total
                    .checked_add(count)
                    .ok_or(CompanionMemoryInferenceError::ContextTooLarge {
                        reason: "memory token total overflowed",
                    })
            })?;
    if sources
        .iter()
        .any(|source| !matches!(source.role, MessageRole::User | MessageRole::Assistant))
    {
        return Err(CompanionMemoryInferenceError::InvalidSource {
            reason: "a source message has a role other than user or assistant",
        });
    }
    let transcript = sources
        .iter()
        .map(|source| -> Result<String, CompanionMemoryInferenceError> {
            let role = if source.role == MessageRole::User {
                "user"
            } else {
                "assistant"
            };
            let label = cast
                .speaker(source)
                .map_or_else(|| role.to_owned(), |name| format!("{role}: {name}"));
            let heard = if group_companion_members.is_empty() {
                String::new()
            } else {
                let labels = group_companion_members
                    .iter()
                    .filter(|(_, character_id, _)| {
                        source_audiences
                            .get(&source.message_id)
                            .is_some_and(|members| members.contains(character_id))
                    })
                    .map(|(label, _, _)| label.clone())
                    .collect::<Vec<_>>()
                    .join(", ");
                text.render_with(
                    "memory_transcript_heard",
                    [(PromptVariable::GroupCompanionHeard, labels)],
                )
                .map_err(|error| CompanionMemoryInferenceError::InvalidPrompt {
                    reason: format!("memory transcript heard text could not be rendered: {error}"),
                })?
            };
            Ok(if run.time_awareness_enabled {
                let timestamp = format_message_timestamp(source.effective_time);
                if source.text.is_empty() {
                    if heard.is_empty() {
                        format!("[message:{}] {label}: {timestamp}", source.message_id)
                    } else {
                        format!(
                            "[message:{}] {} {label}: {timestamp}",
                            source.message_id, heard
                        )
                    }
                } else if heard.is_empty() {
                    format!(
                        "[message:{}] {label}: {timestamp} {}",
                        source.message_id, source.text
                    )
                } else {
                    format!(
                        "[message:{}] {} {label}: {timestamp} {}",
                        source.message_id, heard, source.text
                    )
                }
            } else if !group_companion_members.is_empty() {
                if heard.is_empty() {
                    format!("[message:{}] {label}: {}", source.message_id, source.text)
                } else {
                    format!(
                        "[message:{}] {} {label}: {}",
                        source.message_id, heard, source.text
                    )
                }
            } else {
                format!("{label}: {}", source.text)
            })
        })
        .collect::<Result<Vec<_>, CompanionMemoryInferenceError>>()?
        .join("\n");
    let memory_lines = memory
        .items
        .iter()
        .filter(|item| item.superseded_by.is_none())
        .map(|item| {
            crate::memory::memory_tool_result::memory_id_line(text, item.short_id, &item.text)
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| CompanionMemoryInferenceError::InvalidPrompt {
            reason: format!("memory id line could not be rendered: {error}"),
        })?;
    let identity_error = |error: crate::generation::runtime_text::RuntimeTextError| {
        CompanionMemoryInferenceError::InvalidPrompt {
            reason: format!("memory people text could not be rendered: {error}"),
        }
    };
    let mut values = cast.render_values(text).map_err(identity_error)?;
    values
        .purpose_values
        .insert(PromptVariable::MaxEntries, policy.max_entries.to_string());
    values.purpose_values.insert(
        PromptVariable::CurrentMemoryTokens,
        current_tokens.to_string(),
    );
    values.purpose_values.insert(
        PromptVariable::HotTokenBudget,
        policy.hot_token_budget.to_string(),
    );
    if !group_companion_members.is_empty() {
        values.purpose_values.insert(
            PromptVariable::GroupCompanionMembers,
            group_companion_members
                .iter()
                .map(|(label, _, name)| format!("- {label}: {name}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    if run.time_awareness_enabled {
        crate::companion::companion_memory_summary::insert_time_values(&mut values, now);
    }
    let rendered = render_prompt(
        prompt,
        &PromptRenderContext {
            conditions: lettuce_context::PromptConditionContext {
                chat_mode: if is_group {
                    PromptEntryChatMode::Group
                } else {
                    PromptEntryChatMode::Direct
                },
                info_source: PromptEntryInfoSource::Messages,
                message_count: sources.len(),
                participant_count,
                recent_text: transcript.clone(),
                dynamic_memory_enabled: true,
                has_memory_summary: !previous_summary.trim().is_empty(),
                has_key_memories: memory.items.iter().any(|item| item.superseded_by.is_none()),
                provider_id: Some(run.profile.chat_profile.provider_kind.clone()),
                reasoning_enabled: run.profile.chat_profile.parameters.reasoning_mode.is_some()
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
                companion_mode_enabled: run.supersession_enabled,
                time_awareness_enabled: run.time_awareness_enabled,
                ..Default::default()
            },
            values,
        },
    )
    .map_err(CompanionMemoryInferenceError::Prompt)?;
    let fragment = |key: &str, variables: Vec<(PromptVariable, String)>| {
        text.render_with(key, variables).map_err(|error| {
            CompanionMemoryInferenceError::InvalidPrompt {
                reason: format!("memory prompt fragment {key} could not be rendered: {error}"),
            }
        })
    };
    let runtime_input = fragment(
        "memory_runtime_input",
        vec![
            (PromptVariable::PreviousSummary, previous_summary.to_owned()),
            (PromptVariable::SelectedMessages, transcript),
            (
                PromptVariable::SelectedMemories,
                if memory_lines.is_empty() {
                    fragment("memory_none", Vec::new())?
                } else {
                    memory_lines.join("\n")
                },
            ),
        ],
    )?;
    let mut messages = rendered
        .relative
        .iter()
        .map(rendered_message)
        .collect::<Result<Vec<_>, _>>()?;
    let selected_entry_ids = rendered
        .relative
        .iter()
        .chain(&rendered.in_chat)
        .map(|entry| entry.entry_id)
        .collect::<Vec<_>>();
    if crate::companion::memory_cast::lacks_identity(prompt, selected_entry_ids.iter().copied())
        && let Some(people) = cast.people_text(text).map_err(identity_error)?
    {
        crate::companion::memory_cast::add_people(&mut messages, people);
    }
    if prompt.condense {
        crate::condense_prompt_messages(&mut messages);
    }
    let mut in_chat = rendered
        .in_chat
        .iter()
        .map(|entry| rendered_message(entry).map(|message| (entry.depth, message)))
        .collect::<Result<Vec<_>, _>>()?;
    in_chat.push((
        0,
        ProviderNeutralMessage {
            role: MessageRole::User,
            parts: vec![ProviderContextPart::Text {
                text: runtime_input,
            }],
        },
    ));
    insert_in_chat_messages(&mut messages, in_chat);
    let input_bytes = messages
        .iter()
        .flat_map(|message| &message.parts)
        .try_fold(0usize, |total, part| match part {
            ProviderContextPart::Text { text } => total.checked_add(text.len()),
            _ => None,
        })
        .and_then(|size| u32::try_from(size).ok())
        .ok_or(CompanionMemoryInferenceError::ContextTooLarge {
            reason: "prompt text exceeds the byte limit",
        })?;
    let request = InferenceRequest {
        turn_id: GenerationTurnId::from_uuid(run.id.as_uuid()),
        attempt_id: GenerationAttemptId::from_uuid(attempt.id.as_uuid()),
        operation: GenerationOperation::Send,
        profile: run.profile.clone(),
        context: ProviderNeutralContext {
            messages,
            attributions: ContextAttributions {
                usage_snapshot: Some(lettuce_conversations::UsageRecordSnapshot {
                    operation_kind: Some("memory_manager".into()),
                    ..Default::default()
                }),
                prompt: Some(PromptAttribution {
                    document_id: prompt.id,
                    name: prompt.name.clone(),
                    revision: prompt.revision,
                    selected_entry_ids,
                }),
                ..Default::default()
            },
            budget: ContextBudgetReport {
                selected_messages: u32::try_from(sources.len()).map_err(|_| {
                    CompanionMemoryInferenceError::ContextTooLarge {
                        reason: "source message count does not fit in u32",
                    }
                })?,
                omitted_messages: 0,
                input_bytes,
                estimated_input_tokens: input_bytes.saturating_add(3) / 4,
                truncated: false,
            },
        },
        cancellation: Some(handle.id()),
        stream_sink,
        media_grants: Vec::new(),
        tools: Some(run.tool_request.clone()),
        prompt_cache_key: None,
    };
    request
        .validate()
        .map_err(|error| CompanionMemoryInferenceError::InvalidPrompt {
            reason: format!("inference request failed validation: {error}"),
        })?;
    Ok(request)
}

pub(crate) fn format_message_timestamp(effective_time: TimestampMillis) -> String {
    let datetime = match Local.timestamp_millis_opt(effective_time.get()) {
        LocalResult::Single(datetime) | LocalResult::Ambiguous(datetime, _) => datetime,
        LocalResult::None => Local::now(),
    };
    format!("<time>{}</time>", datetime.format("%Y-%m-%d %H:%M"))
}

pub(crate) fn rendered_message(
    entry: &lettuce_context::RenderedPromptMessage,
) -> Result<ProviderNeutralMessage, CompanionMemoryInferenceError> {
    if entry.payload.is_some() {
        return Err(CompanionMemoryInferenceError::InvalidPrompt {
            reason: "rendered prompt message carries a payload".to_owned(),
        });
    }
    Ok(ProviderNeutralMessage {
        role: match entry.role {
            PromptEntryRole::System => MessageRole::System,
            PromptEntryRole::User => MessageRole::User,
            PromptEntryRole::Assistant => MessageRole::Assistant,
        },
        parts: vec![ProviderContextPart::Text {
            text: entry.content.trim().to_owned(),
        }],
    })
}

pub(crate) fn insert_in_chat_messages(
    messages: &mut Vec<ProviderNeutralMessage>,
    in_chat: Vec<(u32, ProviderNeutralMessage)>,
) {
    let base_len = messages.len();
    let mut inserts = in_chat
        .into_iter()
        .enumerate()
        .map(|(index, (depth, message))| (base_len.saturating_sub(depth as usize), index, message))
        .collect::<Vec<_>>();
    inserts.sort_by_key(|(position, index, _)| (*position, *index));
    for (offset, (position, _, message)) in inserts.into_iter().enumerate() {
        messages.insert((position + offset).min(messages.len()), message);
    }
}

pub(crate) fn plan_memory_round(
    run: &DynamicMemoryRun,
    ordinal: u8,
    kind: DynamicMemoryRoundKind,
    request_context: ProviderNeutralContext,
    outcome: &InferenceOutcome,
    now: TimestampMillis,
) -> Result<NewDynamicMemoryInferenceRound, CompanionMemoryInferenceError> {
    outcome
        .validate()
        .map_err(|error| CompanionMemoryInferenceError::InvalidResponse {
            reason: format!("outcome failed validation: {error}"),
        })?;
    if outcome.candidates.len() != 1 {
        return Err(CompanionMemoryInferenceError::MultipleCandidates {
            reason: format!(
                "outcome has {} candidates instead of one",
                outcome.candidates.len()
            ),
        });
    }
    let candidate = &outcome.candidates[0];
    let finish_reason = match outcome.finish_reason {
        FinishReason::Stop => DynamicMemoryRoundFinishReason::Stop,
        FinishReason::Length => DynamicMemoryRoundFinishReason::Length,
        FinishReason::Cancelled => return Err(CompanionMemoryInferenceError::Cancelled),
        FinishReason::Error => {
            return Err(CompanionMemoryInferenceError::InvalidResponse {
                reason: "provider returned an error completion".to_owned(),
            });
        }
    };
    if candidate.tool_calls.is_empty() {
        return Err(CompanionMemoryInferenceError::NoToolCalls {
            reason: "candidate has no tool calls".to_owned(),
        });
    }
    // Text and reasoning commonly accompany native tool calls, including
    // OpenRouter replies without protected provider replay. Keep those parts
    // as evidence; replay consistency is checked separately below.
    if candidate.parts.iter().any(|part| {
        !matches!(
            part,
            MessagePart::Text { .. } | MessagePart::ReasoningSummary { .. }
        )
    }) {
        return Err(CompanionMemoryInferenceError::InvalidResponse {
            reason: "candidate has unsupported parts next to tool calls".to_owned(),
        });
    }
    if candidate
        .tool_calls
        .iter()
        .any(|call| call.provider_replay.as_ref() != candidate.provider_replay.as_ref())
    {
        return Err(CompanionMemoryInferenceError::InvalidSignedReplay {
            reason: "a tool call carries a different provider replay than the candidate",
        });
    }
    let calls = candidate
        .tool_calls
        .iter()
        .map(|call| {
            let definition_version = run
                .tool_request
                .definitions
                .iter()
                .find(|definition| definition.name == call.name)
                .map_or(1, |definition| definition.version);
            Ok(NewDynamicMemoryToolCall {
                id: ToolExecutionId::new(),
                definition_version,
                call: call.clone(),
            })
        })
        .collect::<Result<Vec<_>, CompanionMemoryInferenceError>>()?;
    let round = NewDynamicMemoryInferenceRound {
        ordinal,
        kind,
        request_context,
        parts: candidate.parts.clone(),
        provider_replay: candidate.provider_replay.clone(),
        usage: outcome.usage.clone(),
        finish_reason,
        provider_request_id: outcome.provider_request_id.clone(),
        calls,
        admitted_at: now,
    };
    round
        .validate()
        .map_err(|error| CompanionMemoryInferenceError::InvalidResponse {
            reason: format!("planned round failed validation: {error}"),
        })?;
    Ok(round)
}

pub(crate) fn cleanup_outcome_replays<R: ProviderReplayArtifactPort + ?Sized>(
    repository: &R,
    outcome: &InferenceOutcome,
) -> Result<(), CompanionMemoryInferenceError> {
    let mut ids = std::collections::BTreeSet::new();
    for candidate in &outcome.candidates {
        if let Some(replay) = &candidate.provider_replay {
            ids.insert(replay.artifact_id);
        }
        ids.extend(
            candidate
                .tool_calls
                .iter()
                .filter_map(|call| call.provider_replay.as_ref())
                .map(|replay| replay.artifact_id),
        );
    }
    for id in ids {
        repository
            .cleanup_orphan_provider_replay(id)
            .map_err(|error| CompanionMemoryInferenceError::ReplayCleanup {
                reason: error.to_string(),
            })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, sync::Mutex};

    use lettuce_context::PromptRepository;
    use lettuce_conversations::{
        InferenceCandidate, InferenceUsage, InferenceWarningCode, OutputPolicy, ProposedToolCall,
        SafetyContext, ToolPolicy,
    };
    use lettuce_memory::{MemoryCategory, MemoryItem, Score};

    fn dynamic_memory_tool_request() -> lettuce_conversations::ToolRequest {
        crate::companion::companion_memory_run::test_memory_tool_request(false, false)
    }
    use lettuce_models::{
        CapabilityStatus, ChatParameterResolutionInput, ChatRequirements, ExpectedModelIdentity,
        ModelCapabilities, ModelKind, ModelProfile, ModelProfileConfig, ProviderAccount,
        ProviderConfig, ProviderProtocol,
    };
    use lettuce_settings::SecretOwnerId;
    use lettuce_types::{
        JobId, MemoryId, MemorySpaceId, MessageCandidateId, MessageId, MessageRevisionId,
        ModelProfileId, ProviderAccountId, Revision,
    };

    use super::*;
    use crate::{AppBackend, BuiltInPromptId};

    struct ScriptedInference {
        outcomes: Mutex<VecDeque<Result<InferenceOutcome, PortError>>>,
        requests: Mutex<Vec<InferenceRequest>>,
    }

    #[async_trait::async_trait]
    impl InferencePort for ScriptedInference {
        async fn run(&self, request: InferenceRequest) -> Result<InferenceOutcome, PortError> {
            self.requests.lock().expect("requests").push(request);
            self.outcomes
                .lock()
                .expect("outcomes")
                .pop_front()
                .expect("scripted outcome")
        }
    }

    fn profile() -> lettuce_conversations::ResolvedInferenceProfile {
        let account_id = ProviderAccountId::new();
        let profile_id = ModelProfileId::new();
        let account = ProviderAccount {
            id: account_id,
            secret_owner_id: SecretOwnerId::new(),
            provider_kind: "ollama".into(),
            protocol: ProviderProtocol::Ollama,
            label: "Ollama".into(),
            endpoint: Some("http://127.0.0.1:11434".into()),
            enabled: true,
            streaming_enabled: false,
            allow_invalid_tls: false,
            api_key_ref: None,
            secret_headers: Vec::new(),
            config: ProviderConfig::Standard,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        };
        let model = ModelProfile {
            id: profile_id,
            provider_account_id: account_id,
            external_model_id: "memory-model".into(),
            display_name: "Memory model".into(),
            kind: ModelKind::Chat,
            config: ModelProfileConfig {
                llama_cpp: Default::default(),
                stable_diffusion: Default::default(),
                feature_parameters: Default::default(),
                chat_parameters: Default::default(),
                capabilities: ModelCapabilities {
                    input_modalities: lettuce_models::ModalityCapabilities {
                        text: CapabilityStatus::Supported,
                        ..Default::default()
                    },
                    output_modalities: lettuce_models::ModalityCapabilities {
                        text: CapabilityStatus::Supported,
                        ..Default::default()
                    },
                    tools: CapabilityStatus::Supported,
                    ..Default::default()
                },
            },
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        };
        let expected = ExpectedModelIdentity {
            model_profile_id: profile_id,
            model_revision: model.revision,
            provider_account_id: account_id,
            provider_account_revision: account.revision,
            external_model_id: model.external_model_id.clone(),
            display_name: model.display_name.clone(),
            provider_protocol: account.protocol,
            model_kind: ModelKind::Chat,
        };
        lettuce_conversations::ResolvedInferenceProfile {
            chat_profile: lettuce_models::resolve_chat_profile(
                &expected,
                &model,
                &account,
                &ChatParameterResolutionInput::default(),
                &ChatRequirements {
                    require_tools: true,
                    ..Default::default()
                },
            )
            .expect("profile"),
            tool_policy: ToolPolicy::Required,
            output_policy: OutputPolicy::Plain,
            safety_policy: SafetyContext::Standard,
            correlation_id: None,
        }
    }

    fn fallback_request() -> InferenceRequest {
        InferenceRequest {
            turn_id: GenerationTurnId::new(),
            attempt_id: GenerationAttemptId::new(),
            operation: GenerationOperation::Send,
            profile: profile(),
            context: ProviderNeutralContext {
                messages: vec![ProviderNeutralMessage {
                    role: MessageRole::User,
                    parts: vec![ProviderContextPart::Text {
                        text: "memory input".to_owned(),
                    }],
                }],
                attributions: ContextAttributions::default(),
                budget: ContextBudgetReport::default(),
            },
            cancellation: None,
            stream_sink: None,
            media_grants: Vec::new(),
            tools: Some(dynamic_memory_tool_request()),
            prompt_cache_key: None,
        }
    }

    fn text_outcome(text: &str, usage: Option<InferenceUsage>) -> InferenceOutcome {
        InferenceOutcome {
            provider_response_id: None,
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts: vec![MessagePart::Text {
                    text: text.to_owned(),
                }],
                tool_calls: Vec::new(),
                provider_replay: None,
                media: Vec::new(),
            }],
            usage,
            finish_reason: FinishReason::Stop,
            provider_finish_reason: Some("stop".to_owned()),
            provider_request_id: None,
            warning_codes: Vec::new(),
        }
    }

    fn usage_fixture() -> (lettuce_database::Database, JobId) {
        use lettuce_jobs::{JobKind, JobSpec, JobStore, JobSubject, OutcomeRef, SubjectKind};
        let database = lettuce_database::Database::open_in_memory().expect("usage database");
        crate::BuiltInPromptService::new(&database)
            .expect("built-in prompt catalog")
            .bootstrap(TimestampMillis::new(1))
            .expect("bootstrap built-in prompts");
        let job = database
            .create_or_get(
                JobSpec::new(
                    JobKind::ArtifactInstall,
                    JobSubject::new(SubjectKind::ArtifactInstall, "memory-usage").expect("subject"),
                    OutcomeRef::ArtifactInstallation(lettuce_types::AssetId::new()),
                )
                .with_resources(vec![lettuce_jobs::ResourceClass::Network]),
            )
            .expect("job")
            .job;
        (database, job.id)
    }

    #[tokio::test]
    async fn tool_less_primary_uses_legacy_xml_fallback_request() {
        let scripted = ScriptedInference {
            outcomes: Mutex::new(VecDeque::from([
                Ok(text_outcome(
                    "plain prose",
                    Some(InferenceUsage {
                        image_tokens: None,
                        audio_tokens: None,
                        total_tokens: None,
                        provider_reported_cost: None,
                        cache_write_tokens: None,
                        web_search_requests: None,
                        cached_input_tokens: Some(0),
                        reasoning_tokens: Some(1),
                        input_tokens: 3,
                        output_tokens: 2,
                    }),
                )),
                Ok(text_outcome(
                    "<memory_ops><done summary=\"captured\" /></memory_ops>",
                    Some(InferenceUsage {
                        image_tokens: None,
                        audio_tokens: None,
                        total_tokens: None,
                        provider_reported_cost: None,
                        cache_write_tokens: None,
                        web_search_requests: None,
                        cached_input_tokens: Some(2),
                        reasoning_tokens: Some(3),
                        input_tokens: 5,
                        output_tokens: 4,
                    }),
                )),
            ])),
            requests: Mutex::new(Vec::new()),
        };
        let (database, job_id) = usage_fixture();
        let outcome = run_memory_request_with_fallback(
            &database,
            &scripted,
            &JobHandle::new(job_id),
            fallback_request(),
            DynamicMemoryStructuredFallbackFormat::Xml,
            MemoryFallbackKind::Operations,
            TimestampMillis::new(1),
        )
        .await
        .expect("fallback");
        let evidence = database.job_usage(job_id).expect("dispatch evidence");
        assert_eq!(evidence.len(), 2);
        for (input, output) in [(3, 2), (5, 4)] {
            assert!(evidence.iter().any(|event| matches!(&event.result,
                Some(lettuce_usage::JobInferenceUsageResult::Response { usage: Some(usage), .. })
                    if usage.input_tokens == input && usage.output_tokens == output)));
        }
        assert_eq!(outcome.candidates[0].tool_calls[0].name, "done");
        assert_eq!(
            outcome.candidates[0].tool_calls[0].arguments,
            serde_json::json!({"summary":"captured"})
        );
        assert_eq!(
            outcome.usage,
            Some(InferenceUsage {
                image_tokens: None,
                audio_tokens: None,
                total_tokens: None,
                provider_reported_cost: None,
                cache_write_tokens: None,
                web_search_requests: None,
                cached_input_tokens: Some(2),
                reasoning_tokens: Some(4),
                input_tokens: 8,
                output_tokens: 6,
            })
        );
        let requests = scripted.requests.lock().expect("requests");
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].profile.tool_policy, ToolPolicy::Disabled);
        assert!(requests[1].tools.is_none());
        assert!(matches!(
            requests[1].context.messages.last().map(|message| &message.parts[..]),
            Some([ProviderContextPart::Text { text }])
                if text == r#"Return only XML. Format: <memory_ops><create_memory important="false"><text>...</text><category>plot_event</category></create_memory><delete_memory confidence="0.9"><text>123456</text></delete_memory><pin_memory><id>123456</id></pin_memory><unpin_memory><id>123456</id></unpin_memory><done><summary>optional note</summary></done></memory_ops>. Use an empty <memory_ops /> when no changes are needed. Do not use markdown."#
        ));
    }

    #[tokio::test]
    async fn provider_error_and_empty_json_operations_settle_as_done() {
        let scripted = ScriptedInference {
            outcomes: Mutex::new(VecDeque::from([
                Err(PortError::Unavailable),
                Ok(text_outcome("{\"operations\":[]}", None)),
            ])),
            requests: Mutex::new(Vec::new()),
        };
        let (database, job_id) = usage_fixture();
        let outcome = run_memory_request_with_fallback(
            &database,
            &scripted,
            &JobHandle::new(job_id),
            fallback_request(),
            DynamicMemoryStructuredFallbackFormat::Json,
            MemoryFallbackKind::Operations,
            TimestampMillis::new(1),
        )
        .await
        .expect("empty fallback");
        assert_eq!(outcome.candidates[0].tool_calls.len(), 1);
        assert_eq!(outcome.candidates[0].tool_calls[0].name, "done");
        assert_eq!(
            outcome.candidates[0].tool_calls[0]
                .provider_call_id
                .as_deref(),
            Some("fallback_done")
        );
        let requests = scripted.requests.lock().expect("requests");
        assert!(matches!(
            requests[1].context.messages.last().map(|message| &message.parts[..]),
            Some([ProviderContextPart::Text { text }])
                if text == r#"Return only JSON. Format: {"operations":[{"name":"create_memory","arguments":{"text":"...","category":"plot_event","important":false}},{"name":"delete_memory","arguments":{"text":"123456","confidence":0.9}},{"name":"pin_memory","arguments":{"id":"123456"}},{"name":"unpin_memory","arguments":{"id":"123456"}},{"name":"done","arguments":{"summary":"optional note"}}]}. Use {"operations":[]} when no changes are needed. Do not use markdown."#
        ));
    }

    #[tokio::test]
    async fn cancelled_memory_dispatch_never_starts_fallback() {
        for response in [false, true] {
            let (database, job_id) = usage_fixture();
            let mut cancelled = text_outcome(
                "partial",
                Some(InferenceUsage {
                    image_tokens: None,
                    audio_tokens: None,
                    total_tokens: None,
                    input_tokens: 3,
                    output_tokens: 1,
                    cached_input_tokens: None,
                    cache_write_tokens: None,
                    reasoning_tokens: None,
                    web_search_requests: None,
                    provider_reported_cost: None,
                }),
            );
            cancelled.finish_reason = FinishReason::Cancelled;
            cancelled.provider_response_id = Some("gen-cancelled-memory".into());
            let expected = if response {
                lettuce_usage::JobInferenceUsageResult::Response {
                    snapshot: Some(Box::new(lettuce_conversations::UsageRecordSnapshot {
                        model_name: Some(profile().chat_profile.model_display_name),
                        provider_kind: Some(profile().chat_profile.provider_kind),
                        provider_label: profile().chat_profile.provider_label,
                        finish_reason: Some("stop".into()),
                        provider_response_id: cancelled.provider_response_id.clone(),
                        ..Default::default()
                    })),
                    usage: cancelled.usage.clone(),
                    provider_response_id: cancelled.provider_response_id.clone(),
                }
            } else {
                lettuce_usage::JobInferenceUsageResult::Failure {
                    cancelled: true,
                    snapshot: Box::new(lettuce_conversations::UsageRecordSnapshot {
                        model_name: Some(profile().chat_profile.model_display_name),
                        provider_kind: Some(profile().chat_profile.provider_kind),
                        provider_label: profile().chat_profile.provider_label,
                        finish_reason: Some("aborted".into()),
                        error_message: Some("conversation operation was cancelled".into()),
                        ..Default::default()
                    }),
                }
            };
            let scripted = ScriptedInference {
                outcomes: Mutex::new(VecDeque::from([if response {
                    Ok(cancelled)
                } else {
                    Err(PortError::Cancelled)
                }])),
                requests: Mutex::new(Vec::new()),
            };
            assert!(matches!(
                run_memory_request_with_fallback(
                    &database,
                    &scripted,
                    &JobHandle::new(job_id),
                    fallback_request(),
                    DynamicMemoryStructuredFallbackFormat::Xml,
                    MemoryFallbackKind::Operations,
                    TimestampMillis::new(1)
                )
                .await,
                Err(CompanionMemoryInferenceError::Cancelled)
            ));
            assert_eq!(scripted.requests.lock().expect("requests").len(), 1);
            let evidence = database.job_usage(job_id).expect("cancelled evidence");
            assert_eq!(evidence.len(), 1);
            assert_eq!(evidence[0].result, Some(expected));
        }
    }

    #[tokio::test]
    async fn cancellation_during_tool_less_response_preserves_usage_without_fallback() {
        struct CancelDuringResponse<'a>(&'a JobHandle);
        #[async_trait::async_trait]
        impl InferencePort for CancelDuringResponse<'_> {
            async fn run(&self, _: InferenceRequest) -> Result<InferenceOutcome, PortError> {
                assert!(
                    !self.0.cancellation_token().is_cancelled(),
                    "fallback must not run"
                );
                self.0.request_cancel();
                let mut outcome = text_outcome("unfinished", None);
                outcome.provider_response_id = Some("gen-before-cancel".into());
                Ok(outcome)
            }
        }
        let (database, job_id) = usage_fixture();
        let handle = JobHandle::new(job_id);
        let result = run_memory_request_with_fallback(
            &database,
            &CancelDuringResponse(&handle),
            &handle,
            fallback_request(),
            DynamicMemoryStructuredFallbackFormat::Xml,
            MemoryFallbackKind::Operations,
            TimestampMillis::new(1),
        )
        .await;
        assert!(matches!(
            result,
            Err(CompanionMemoryInferenceError::Cancelled)
        ));
        let evidence = database.job_usage(job_id).expect("response evidence");
        assert_eq!(evidence.len(), 1);
        assert!(matches!(&evidence[0].result,
            Some(lettuce_usage::JobInferenceUsageResult::Response { provider_response_id: Some(id), .. }) if id == "gen-before-cancel"));
    }

    fn run_and_attempt(job_id: JobId) -> (DynamicMemoryRun, DynamicMemoryAttempt) {
        let run_id = DynamicMemoryRunId::new();
        let attempt_id = DynamicMemoryAttemptId::new();
        let space_id = MemorySpaceId::new();
        let now = TimestampMillis::new(1);
        (
            DynamicMemoryRun {
                id: run_id,
                conversation_id: lettuce_types::ConversationId::new(),
                branch_id: lettuce_types::ConversationBranchId::new(),
                space_id,
                starting_memory: MemorySpaceSnapshot {
                    id: space_id,
                    revision: lettuce_types::Revision::INITIAL,
                    items: Vec::new(),
                },
                source_messages: vec![
                    lettuce_memory::DynamicMemorySourceMessage {
                        message_id: MessageId::new(),
                        role: MessageRole::User,
                        render_source: MessageRenderSource::Revision(MessageRevisionId::new()),
                        effective_time: now,
                    },
                    lettuce_memory::DynamicMemorySourceMessage {
                        message_id: MessageId::new(),
                        role: MessageRole::Assistant,
                        render_source: MessageRenderSource::Candidate(MessageCandidateId::new()),
                        effective_time: now,
                    },
                ],
                profile: profile(),
                time_awareness_enabled: false,
                supersession_enabled: false,
                group_companion_members: Vec::new(),
                structured_fallback_format:
                    lettuce_memory::DynamicMemoryStructuredFallbackFormat::Xml,
                summary_window: lettuce_memory::DynamicMemorySummaryWindow {
                    message_interval: 2,
                    start: 0,
                    end: 2,
                },
                tool_request: dynamic_memory_tool_request(),
                created_at: now,
            },
            DynamicMemoryAttempt {
                id: attempt_id,
                run_id,
                ordinal: 0,
                retry_parent_id: None,
                job_id,
                job_attempt: None,
                status: DynamicMemoryAttemptStatus::Processing,
                failure: None,
                revision: Revision::new(2),
                created_at: now,
                started_at: Some(now),
                finished_at: None,
                updated_at: now,
            },
        )
    }

    #[test]
    fn request_copies_legacy_companion_prompt_and_runtime_input() {
        let backend = AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let prompt = PromptRepository::get(
            backend.database(),
            backend
                .built_in_prompt_ids()
                .get(BuiltInPromptId::DynamicMemory),
        )
        .expect("prompt read")
        .expect("prompt");
        let handle = JobHandle::new(JobId::new());
        let (run, attempt) = run_and_attempt(handle.id());
        let memory_id = MemoryId::new();
        let memory = MemorySpaceSnapshot {
            id: run.space_id,
            revision: Revision::INITIAL,
            items: vec![MemoryItem {
                id: memory_id,
                short_id: lettuce_memory::MemoryShortId::derived(memory_id),
                text: "The user prefers tea.".into(),
                origin: lettuce_memory::MemoryOrigin::Model,
                category: Some(MemoryCategory::Preference),
                source_message_id: Some(run.source_messages[0].message_id),
                source_role: None,
                observed_at: None,
                observed_time_precision: None,
                superseded_by: None,
                superseded_at: None,
                supersedes: Vec::new(),
                token_count: Some(7),
                is_cold: false,
                is_pinned: false,
                importance: Score::FULL,
                persistence_importance: Score::FULL,
                prompt_importance: Score::FULL,
                volatility: Score::LEGACY_VOLATILITY,
                access_count: 0,
                created_at: TimestampMillis::new(1),
                last_accessed_at: TimestampMillis::new(1),
            }],
        };
        let policy = MemoryPolicy {
            max_entries: 100,
            hot_token_budget: 128,
            cold_threshold: Score::ZERO,
            delete_confidence_default: Score::HARD_DELETE_THRESHOLD,
            max_hard_delete_ratio_per_cycle: Score::FULL,
            decay_rate: Score::ZERO,
            model_pinning_enabled: true,
        };
        let sources = [
            MaterializedSource {
                message_id: run.source_messages[0].message_id,
                role: MessageRole::User,
                effective_time: run.source_messages[0].effective_time,
                author: None,
                names_speaker: false,
                text: "Hello".into(),
            },
            MaterializedSource {
                message_id: run.source_messages[1].message_id,
                role: MessageRole::Assistant,
                effective_time: run.source_messages[1].effective_time,
                author: None,
                names_speaker: false,
                text: "Hi".into(),
            },
        ];
        let request = build_first_request(
            &run,
            &attempt,
            &prompt,
            &crate::generation::runtime_text::RuntimeText::from_seed(
                crate::BuiltInPromptId::MemoryRuntime,
            ),
            "Prior summary.",
            &policy,
            &memory,
            &sources,
            &crate::MemoryCast::default(),
            &BTreeMap::new(),
            &[],
            false,
            2,
            &handle,
            None,
            TimestampMillis::new(1),
        )
        .expect("request");
        let text_messages = request
            .context
            .messages
            .iter()
            .map(|message| match &message.parts[..] {
                [ProviderContextPart::Text { text }] => (message.role, text.as_str()),
                _ => panic!("text-only memory prompt"),
            })
            .collect::<Vec<_>>();
        let system_messages = text_messages
            .iter()
            .filter(|(role, _)| *role == MessageRole::System)
            .collect::<Vec<_>>();
        assert_eq!(system_messages.len(), 1, "the built-in prompt condenses");
        assert!(system_messages[0].1.starts_with(
            "You maintain a long-term memory index for a conversation transcript. Extract durable facts, reconcile them against existing memories, and update the list without commentary.\n\n"
        ));
        assert!(
            text_messages
                .iter()
                .any(|(_, text)| { text.contains("Current hot memory usage: 7/128 tokens") })
        );
        assert!(
            !text_messages
                .iter()
                .any(|(_, text)| text.contains("Companion memory supersession:"))
        );
        assert!(
            !text_messages
                .iter()
                .any(|(_, text)| { text.contains("Companion memory rules:\n") })
        );
        assert!(
            !text_messages
                .iter()
                .any(|(_, text)| { text.contains("Temporal memory rules:\n") })
        );
        let (last_role, last_text) = text_messages.last().expect("runtime input");
        assert_eq!(*last_role, MessageRole::User);
        assert_eq!(
            *last_text,
            format!(
                "Conversation transcript summary:\nPrior summary.\n\nRecent transcript lines:\nuser: Hello\nassistant: Hi\n\nCurrent memories (with IDs):\n[{}] The user prefers tea.",
                lettuce_memory::MemoryShortId::derived(memory_id)
            )
        );
        assert_eq!(request.tools, Some(dynamic_memory_tool_request()));
        assert_eq!(request.cancellation, Some(handle.id()));

        let group_request = build_first_request(
            &run,
            &attempt,
            &prompt,
            &crate::generation::runtime_text::RuntimeText::from_seed(
                crate::BuiltInPromptId::MemoryRuntime,
            ),
            "Prior summary.",
            &policy,
            &memory,
            &sources,
            &crate::MemoryCast::default(),
            &BTreeMap::new(),
            &[],
            true,
            2,
            &handle,
            None,
            TimestampMillis::new(1),
        )
        .expect("group request");
        let group_runtime = match &group_request
            .context
            .messages
            .last()
            .expect("group runtime input")
            .parts[..]
        {
            [ProviderContextPart::Text { text }] => text,
            _ => panic!("text-only group runtime input"),
        };
        assert!(group_runtime.contains("Recent transcript lines:\nuser: Hello\nassistant: Hi"));
        assert!(!group_runtime.contains("[message:"));

        let persona_request = build_first_request(
            &run,
            &attempt,
            &prompt,
            &crate::generation::runtime_text::RuntimeText::from_seed(
                crate::BuiltInPromptId::MemoryRuntime,
            ),
            "Prior summary.",
            &policy,
            &memory,
            &sources,
            &crate::MemoryCast::for_test(&[], ("Jake", "")),
            &BTreeMap::new(),
            &[],
            false,
            2,
            &handle,
            None,
            TimestampMillis::new(1),
        )
        .expect("persona request");
        let persona_runtime = match &persona_request
            .context
            .messages
            .last()
            .expect("persona runtime input")
            .parts[..]
        {
            [ProviderContextPart::Text { text }] => text,
            _ => panic!("text-only persona runtime input"),
        };
        assert!(
            persona_runtime.contains("Recent transcript lines:\nuser: Jake: Hello\nassistant: Hi")
        );

        let group_persona_request = build_first_request(
            &run,
            &attempt,
            &prompt,
            &crate::generation::runtime_text::RuntimeText::from_seed(
                crate::BuiltInPromptId::MemoryRuntime,
            ),
            "Prior summary.",
            &policy,
            &memory,
            &sources,
            &crate::MemoryCast::for_test(&[], ("Jake", "")),
            &BTreeMap::new(),
            &[],
            true,
            2,
            &handle,
            None,
            TimestampMillis::new(1),
        )
        .expect("group persona request");
        let group_persona_runtime = match &group_persona_request
            .context
            .messages
            .last()
            .expect("group persona runtime input")
            .parts[..]
        {
            [ProviderContextPart::Text { text }] => text,
            _ => panic!("text-only group persona runtime input"),
        };
        assert!(
            group_persona_runtime
                .contains("Recent transcript lines:\nuser: Jake: Hello\nassistant: Hi")
        );

        // Group companion branch: the [message:…] prefix and heard labels still
        // carry the persona name on the user line.
        let companion = lettuce_types::CharacterId::new();
        let mut companion_audiences = BTreeMap::new();
        companion_audiences.insert(sources[0].message_id, BTreeSet::from([companion]));
        let companion_request = build_first_request(
            &run,
            &attempt,
            &prompt,
            &crate::generation::runtime_text::RuntimeText::from_seed(
                crate::BuiltInPromptId::MemoryRuntime,
            ),
            "Prior summary.",
            &policy,
            &memory,
            &sources,
            &crate::MemoryCast::for_test(&[], ("Jake", "")),
            &companion_audiences,
            &[("m1".to_owned(), companion, "Mia".to_owned())],
            true,
            2,
            &handle,
            None,
            TimestampMillis::new(1),
        )
        .expect("group companion request");
        let companion_runtime = match &companion_request
            .context
            .messages
            .last()
            .expect("group companion runtime input")
            .parts[..]
        {
            [ProviderContextPart::Text { text }] => text,
            _ => panic!("text-only group companion runtime input"),
        };
        assert!(companion_runtime.contains(&format!("[message:{}]", sources[0].message_id)));
        assert!(companion_runtime.contains("user: Jake: Hello"));

        let cast =
            crate::MemoryCast::for_test(&[(None, "Mia", "Runs a bakery.")], ("Jake", "A courier."));
        let mut custom_prompt = prompt.clone();
        custom_prompt.entries.retain(|entry| {
            !entry.content.contains("{{char.name}}") && !entry.content.contains("{{persona.name}}")
        });
        assert!(custom_prompt.entries.len() < prompt.entries.len());
        for document in [&prompt, &custom_prompt] {
            let request = build_first_request(
                &run,
                &attempt,
                document,
                &crate::generation::runtime_text::RuntimeText::from_seed(
                    crate::BuiltInPromptId::MemoryRuntime,
                ),
                "Prior summary.",
                &policy,
                &memory,
                &sources,
                &cast,
                &BTreeMap::new(),
                &[],
                false,
                2,
                &handle,
                None,
                TimestampMillis::new(1),
            )
            .expect("request with people");
            let texts = request
                .context
                .messages
                .iter()
                .map(|message| match &message.parts[..] {
                    [ProviderContextPart::Text { text }] => text.as_str(),
                    _ => panic!("text-only memory prompt"),
                })
                .collect::<Vec<_>>();
            assert_eq!(
                texts
                    .iter()
                    .filter(|text| text.contains("Character: Mia\nRuns a bakery.")
                        && text.contains("the user: Jake\nA courier."))
                    .count(),
                1
            );
            assert!(
                texts
                    .last()
                    .expect("runtime input")
                    .contains("user: Jake: Hello\nassistant: Mia: Hi")
            );
        }

        let mut time_aware_run = run.clone();
        time_aware_run.time_awareness_enabled = true;
        time_aware_run.supersession_enabled = true;
        time_aware_run.tool_request =
            crate::companion::companion_memory_run::test_memory_tool_request(true, true);
        let sources = [
            MaterializedSource {
                message_id: time_aware_run.source_messages[0].message_id,
                role: MessageRole::User,
                effective_time: time_aware_run.source_messages[0].effective_time,
                author: None,
                names_speaker: false,
                text: "Hello".into(),
            },
            MaterializedSource {
                message_id: time_aware_run.source_messages[1].message_id,
                role: MessageRole::Assistant,
                effective_time: time_aware_run.source_messages[1].effective_time,
                author: None,
                names_speaker: false,
                text: String::new(),
            },
        ];
        let request = build_first_request(
            &time_aware_run,
            &attempt,
            &prompt,
            &crate::generation::runtime_text::RuntimeText::from_seed(
                crate::BuiltInPromptId::MemoryRuntime,
            ),
            "Prior summary.",
            &policy,
            &memory,
            &sources,
            &crate::MemoryCast::default(),
            &BTreeMap::new(),
            &[],
            false,
            2,
            &handle,
            None,
            TimestampMillis::new(1),
        )
        .expect("time-aware request");
        let runtime_input = match &request
            .context
            .messages
            .last()
            .expect("runtime input")
            .parts[..]
        {
            [ProviderContextPart::Text { text }] => text,
            _ => panic!("text-only runtime input"),
        };
        for source in &sources {
            let prefix = format!(
                "[message:{}] {}: {}",
                source.message_id,
                match source.role {
                    MessageRole::User => "user",
                    MessageRole::Assistant => "assistant",
                    _ => unreachable!(),
                },
                format_message_timestamp(source.effective_time)
            );
            let expected = if source.text.is_empty() {
                prefix
            } else {
                format!("{prefix} {}", source.text)
            };
            assert!(runtime_input.contains(&expected));
        }
        let system_text = request
            .context
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match part {
                ProviderContextPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .find(|text| text.contains("Current local time context:"))
            .expect("companion time awareness entry");
        assert!(!system_text.contains("Current local time context: , , ."));
        assert!(
            request
                .context
                .messages
                .iter()
                .flat_map(|message| &message.parts)
                .any(|part| matches!(
                    part,
                    ProviderContextPart::Text { text } if text.contains("Companion memory supersession:")
                ))
        );
        assert_eq!(
            request.tools,
            Some(crate::companion::companion_memory_run::test_memory_tool_request(true, true))
        );

        // Companion single chat (time awareness, direct) keeps the persona name.
        let persona_time_request = build_first_request(
            &time_aware_run,
            &attempt,
            &prompt,
            &crate::generation::runtime_text::RuntimeText::from_seed(
                crate::BuiltInPromptId::MemoryRuntime,
            ),
            "Prior summary.",
            &policy,
            &memory,
            &sources,
            &crate::MemoryCast::for_test(&[], ("Jake", "")),
            &BTreeMap::new(),
            &[],
            false,
            2,
            &handle,
            None,
            TimestampMillis::new(1),
        )
        .expect("persona time-aware request");
        let persona_time_runtime = match &persona_time_request
            .context
            .messages
            .last()
            .expect("persona time-aware runtime input")
            .parts[..]
        {
            [ProviderContextPart::Text { text }] => text,
            _ => panic!("text-only persona time-aware runtime input"),
        };
        assert!(persona_time_runtime.contains(&format!(
            "[message:{}] user: Jake: {}",
            sources[0].message_id,
            format_message_timestamp(sources[0].effective_time)
        )));

        let mut plain_run = time_aware_run.clone();
        plain_run.supersession_enabled = false;
        let temporal_rules = |run: &DynamicMemoryRun, group: bool| {
            build_first_request(
                run,
                &attempt,
                &prompt,
                &crate::generation::runtime_text::RuntimeText::from_seed(
                    crate::BuiltInPromptId::MemoryRuntime,
                ),
                "Prior summary.",
                &policy,
                &memory,
                &sources,
                &crate::MemoryCast::default(),
                &BTreeMap::new(),
                &[],
                group,
                2,
                &handle,
                None,
                TimestampMillis::new(1),
            )
            .expect("request")
            .context
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .any(|part| {
                matches!(part, ProviderContextPart::Text { text }
                    if text.contains("Temporal memory rules:\n"))
            })
        };
        assert!(temporal_rules(&plain_run, false));
        assert!(temporal_rules(&plain_run, true));
        plain_run.time_awareness_enabled = false;
        assert!(!temporal_rules(&plain_run, false));
        assert!(!temporal_rules(&plain_run, true));
    }

    #[test]
    fn first_round_requires_one_tool_candidate_and_preserves_calls() {
        let (run, _) = run_and_attempt(JobId::new());
        let request_context = ProviderNeutralContext {
            messages: Vec::new(),
            attributions: Default::default(),
            budget: Default::default(),
        };
        let empty = InferenceOutcome {
            provider_response_id: None,
            candidates: Vec::new(),
            usage: None,
            finish_reason: FinishReason::Stop,
            provider_finish_reason: None,
            provider_request_id: None,
            warning_codes: Vec::new(),
        };
        assert!(matches!(
            plan_memory_round(
                &run,
                0,
                DynamicMemoryRoundKind::Manager,
                request_context.clone(),
                &empty,
                TimestampMillis::new(2)
            ),
            Err(CompanionMemoryInferenceError::InvalidResponse { .. })
        ));

        let outcome = InferenceOutcome {
            provider_response_id: None,
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts: Vec::new(),
                tool_calls: vec![ProposedToolCall {
                    provider_call_id: Some("call-1".into()),
                    name: "done".into(),
                    arguments: serde_json::json!({}),
                    raw_arguments: Some("{}".into()),
                    provider_replay: None,
                }],
                provider_replay: None,
                media: Vec::new(),
            }],
            usage: Some(lettuce_conversations::InferenceUsage {
                image_tokens: None,
                audio_tokens: None,
                total_tokens: None,
                provider_reported_cost: None,
                cache_write_tokens: None,
                web_search_requests: None,
                cached_input_tokens: None,
                reasoning_tokens: None,
                input_tokens: 10,
                output_tokens: 2,
            }),
            finish_reason: FinishReason::Stop,
            provider_finish_reason: Some("stop".into()),
            provider_request_id: Some("request-1".into()),
            warning_codes: Vec::<InferenceWarningCode>::new(),
        };
        let round = plan_memory_round(
            &run,
            0,
            DynamicMemoryRoundKind::Manager,
            request_context,
            &outcome,
            TimestampMillis::new(2),
        )
        .expect("round");
        assert_eq!(round.calls.len(), 1);
        assert_eq!(round.calls[0].call, outcome.candidates[0].tool_calls[0]);
        assert_eq!(round.provider_request_id.as_deref(), Some("request-1"));
    }

    #[test]
    fn memory_round_accepts_tool_calls_with_text_reasoning_and_whitespace() {
        let (run, _) = run_and_attempt(JobId::new());
        for parts in [
            vec![],
            vec![MessagePart::ReasoningSummary {
                text: "Reviewing memories.".into(),
            }],
            vec![MessagePart::Text {
                text: "I will save this.".into(),
            }],
            vec![MessagePart::Text { text: "\n ".into() }],
            vec![
                MessagePart::ReasoningSummary {
                    text: "Reviewing memories.".into(),
                },
                MessagePart::Text {
                    text: "I will save this.".into(),
                },
            ],
        ] {
            let mut outcome = text_outcome("", None);
            outcome.candidates[0].parts = parts.clone();
            outcome.candidates[0].tool_calls.push(ProposedToolCall {
                provider_call_id: Some("call-memory".into()),
                name: "create_memory".into(),
                arguments: serde_json::json!({"text":"Prefers tea.","category":"preference"}),
                raw_arguments: None,
                provider_replay: None,
            });
            for ordinal in [0, 1] {
                let round = plan_memory_round(
                    &run,
                    ordinal,
                    DynamicMemoryRoundKind::Manager,
                    fallback_request().context,
                    &outcome,
                    TimestampMillis::new(2),
                )
                .expect("text and reasoning do not invalidate native tool calls");
                assert_eq!(round.parts, parts);
                assert_eq!(round.calls[0].call, outcome.candidates[0].tool_calls[0]);
            }
        }
    }

    #[tokio::test]
    async fn malformed_fallback_is_an_invalid_response_not_an_empty_response() {
        for (format, text) in [
            (
                DynamicMemoryStructuredFallbackFormat::Json,
                r#"{"operations":[null]}"#,
            ),
            (
                DynamicMemoryStructuredFallbackFormat::Xml,
                "<memory_ops><done />",
            ),
        ] {
            let scripted = ScriptedInference {
                outcomes: Mutex::new(VecDeque::from([
                    Ok(text_outcome("plain prose", None)),
                    Ok(text_outcome(text, None)),
                ])),
                requests: Mutex::new(Vec::new()),
            };
            let (database, job_id) = usage_fixture();
            let error = run_memory_request_with_fallback(
                &database,
                &scripted,
                &JobHandle::new(job_id),
                fallback_request(),
                format,
                MemoryFallbackKind::Operations,
                TimestampMillis::new(1),
            )
            .await
            .expect_err("malformed output must not settle as done");
            assert!(matches!(
                error,
                CompanionMemoryInferenceError::InvalidResponse { .. }
            ));
            assert_eq!(
                crate::CompanionMemoryTerminalFailure::from_inference_error(&error),
                crate::CompanionMemoryTerminalFailure::InvalidResponse
            );
        }
    }

    #[test]
    fn cancelled_fallback_cannot_be_converted_to_a_successful_done() {
        let mut outcome = text_outcome("<memory_ops />", None);
        outcome.finish_reason = FinishReason::Cancelled;
        assert!(matches!(
            parse_fallback_outcome(
                &mut outcome,
                DynamicMemoryStructuredFallbackFormat::Xml,
                MemoryFallbackKind::Operations,
            ),
            Err(CompanionMemoryInferenceError::Cancelled)
        ));
        assert!(outcome.candidates[0].tool_calls.is_empty());
    }

    #[test]
    fn mixed_content_cannot_bypass_protected_replay_consistency() {
        let (run, _) = run_and_attempt(JobId::new());
        let replay = lettuce_conversations::ReplayArtifactRef {
            artifact_id: lettuce_types::ReplayArtifactId::new(),
            digest: lettuce_types::ContentHash::parse("ab".repeat(32)).expect("digest"),
            schema_version: 1,
            byte_size: 10,
            retention: lettuce_conversations::ReplayRetention::Conversation,
            codec: lettuce_conversations::ReplayCodec::Json,
        };
        let mut outcome = text_outcome("Saving this.", None);
        outcome.candidates[0].provider_replay = Some(replay.clone());
        outcome.candidates[0].tool_calls.push(ProposedToolCall {
            provider_call_id: Some("call-signed".into()),
            name: "done".into(),
            arguments: serde_json::json!({}),
            raw_arguments: None,
            provider_replay: Some(replay),
        });
        let plan = |outcome: &InferenceOutcome| {
            plan_memory_round(
                &run,
                0,
                DynamicMemoryRoundKind::Manager,
                fallback_request().context,
                outcome,
                TimestampMillis::new(2),
            )
        };
        assert!(plan(&outcome).is_ok(), "consistent signed replay with text");
        outcome.candidates[0].tool_calls[0].provider_replay = None;
        assert!(matches!(
            plan(&outcome),
            Err(CompanionMemoryInferenceError::InvalidSignedReplay { .. })
        ));
    }
}
