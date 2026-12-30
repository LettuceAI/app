use lettuce_companions::{
    CompanionGrowthProposalCheckpoint, CompanionGrowthRun, CompanionGrowthRunRepository,
    CompanionGrowthRunRepositoryError, SoulApplyReceipt, SoulPolicyError, SoulRepository,
    SoulRepositoryError, growth_prompt_facts, growth_tool_request, parse_growth_proposals,
    prepare_growth_change_set,
};
use lettuce_context::{
    LifecycleStatus, PromptDocument, PromptEntryChatMode, PromptEntryInfoSource, PromptPurpose,
    PromptRenderContext, PromptRenderError, PromptRenderValues, PromptVariable, render_prompt,
};
use lettuce_conversations::{
    ContextAttributions, ContextBudgetReport, FinishReason, GenerationOperation, InferencePort,
    InferenceRequest, MessagePart, OutputPolicy, PortError, PromptAttribution,
    ProviderNeutralContext, ProviderReplayArtifactPort, ToolPolicy,
};
use lettuce_jobs::handle::JobHandle;
use lettuce_types::{GenerationAttemptId, GenerationTurnId, JobId, RequestId, TimestampMillis};
use uuid::Uuid;

use crate::{cleanup_outcome_replays, insert_in_chat_messages, rendered_message};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionGrowthExecutionResult {
    pub receipt: Option<SoulApplyReceipt>,
    pub applied_facts: usize,
    pub proposal_replayed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum CompanionGrowthExecutionError {
    #[error("companion growth execution ownership is invalid: {reason}")]
    InvalidOwnership { reason: &'static str },
    #[error("companion growth prompt is invalid: {reason}")]
    InvalidPrompt { reason: String },
    #[error("companion growth inference was cancelled")]
    Cancelled,
    #[error("companion growth inference returned an invalid response: {reason}")]
    InvalidResponse { reason: String },
    #[error("companion growth request is too large: {reason}")]
    ContextTooLarge { reason: &'static str },
    #[error("companion growth prompt rendering failed: {0}")]
    Prompt(#[from] PromptRenderError),
    #[error("companion growth provider failed: {0}")]
    Inference(PortError),
    #[error("companion growth replay cleanup failed: {reason}")]
    ReplayCleanup { reason: String },
    #[error("companion growth run persistence failed: {0}")]
    Run(CompanionGrowthRunRepositoryError),
    #[error("companion growth policy rejected proposals: {0:?}")]
    Policy(SoulPolicyError),
    #[error("companion growth Soul persistence failed: {0:?}")]
    Soul(SoulRepositoryError),
}

#[derive(Debug)]
pub struct CompanionGrowthExecutionCoordinator<'a, R: ?Sized, I: ?Sized> {
    repository: &'a R,
    inference: &'a I,
}

impl<'a, R: ?Sized, I: ?Sized> CompanionGrowthExecutionCoordinator<'a, R, I> {
    #[must_use]
    pub const fn new(repository: &'a R, inference: &'a I) -> Self {
        Self {
            repository,
            inference,
        }
    }
}

impl<
    R: CompanionGrowthRunRepository
        + SoulRepository
        + ProviderReplayArtifactPort
        + lettuce_usage::JobUsageLedger
        + crate::generation::runtime_text::RuntimeTextSource
        + ?Sized,
    I: InferencePort + ?Sized,
> CompanionGrowthExecutionCoordinator<'_, R, I>
{
    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn run(
        &self,
        job_id: JobId,
        prompt: &PromptDocument,
        handle: &JobHandle,
        stream_sink: Option<RequestId>,
        now: TimestampMillis,
    ) -> Result<CompanionGrowthExecutionResult, CompanionGrowthExecutionError> {
        if handle.id() != job_id {
            return Err(CompanionGrowthExecutionError::InvalidOwnership {
                reason: "handle belongs to another job",
            });
        }
        let mut run = self
            .repository
            .load_companion_growth_run(job_id)
            .map_err(CompanionGrowthExecutionError::Run)?;
        let proposal_replayed = run.proposal_checkpoint.is_some();
        if run.proposal_checkpoint.is_none() {
            if handle.cancellation_token().is_cancelled() {
                return Err(CompanionGrowthExecutionError::Cancelled);
            }
            let text = crate::generation::runtime_text::RuntimeText::load(
                self.repository,
                crate::BuiltInPromptId::CompanionRuntime,
            )
            .map_err(|error| CompanionGrowthExecutionError::InvalidPrompt {
                reason: error.to_string(),
            })?;
            let request = build_request(&run, prompt, &text, handle, stream_sink)?;
            let outcome = crate::jobs::job_inference_usage::run_job_inference(
                self.repository,
                self.inference,
                job_id,
                request,
                now,
            )
            .await
            .map_err(PortError::from)
            .map_err(|error| match error {
                PortError::Cancelled => CompanionGrowthExecutionError::Cancelled,
                other => CompanionGrowthExecutionError::Inference(other),
            })?;
            if handle.cancellation_token().is_cancelled() {
                cleanup(self.repository, &outcome)?;
                return Err(CompanionGrowthExecutionError::Cancelled);
            }
            if let Err(error) = outcome.validate() {
                cleanup(self.repository, &outcome)?;
                return Err(CompanionGrowthExecutionError::InvalidResponse {
                    reason: format!("outcome failed validation: {error}"),
                });
            }
            if outcome.candidates.len() != 1 {
                cleanup(self.repository, &outcome)?;
                return Err(CompanionGrowthExecutionError::InvalidResponse {
                    reason: "outcome has more or fewer than one candidate".to_owned(),
                });
            }
            if matches!(outcome.finish_reason, FinishReason::Cancelled) {
                cleanup(self.repository, &outcome)?;
                return Err(CompanionGrowthExecutionError::Cancelled);
            }
            if matches!(outcome.finish_reason, FinishReason::Error) {
                cleanup(self.repository, &outcome)?;
                return Err(CompanionGrowthExecutionError::InvalidResponse {
                    reason: "provider finished with an error".to_owned(),
                });
            }
            let candidate = &outcome.candidates[0];
            let fallback = candidate
                .parts
                .iter()
                .filter_map(|part| match part {
                    MessagePart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>();
            let memory_ids = run
                .fresh_memories
                .iter()
                .map(|memory| memory.id.clone())
                .collect::<Vec<_>>();
            let proposals = parse_growth_proposals(
                &candidate.tool_calls,
                (!fallback.is_empty()).then_some(fallback.as_str()),
                &memory_ids,
            );
            let checkpoint = CompanionGrowthProposalCheckpoint {
                usage: outcome.usage.clone(),
                proposals,
                reduced_at: run.created_at,
            };
            run = match self
                .repository
                .commit_companion_growth_proposals(job_id, checkpoint)
            {
                Ok(run) => run,
                Err(error) => {
                    cleanup(self.repository, &outcome)?;
                    return Err(CompanionGrowthExecutionError::Run(error));
                }
            };
            cleanup(self.repository, &outcome)?;
        }
        let checkpoint = run.proposal_checkpoint.as_ref().ok_or(
            CompanionGrowthExecutionError::InvalidOwnership {
                reason: "run has no proposal checkpoint",
            },
        )?;
        if checkpoint.proposals.is_empty() {
            return Ok(CompanionGrowthExecutionResult {
                receipt: None,
                applied_facts: 0,
                proposal_replayed,
            });
        }
        let (receipt, change_set) = crate::companion::soul_growth_edit::apply_on_latest_soul(
            self.repository,
            run.soul_owner(),
            run.operation_id,
            &run.soul,
            |soul| {
                prepare_growth_change_set(
                    soul,
                    soul.revision,
                    checkpoint.proposals.clone(),
                    checkpoint.reduced_at,
                )
                .map(|change_set| lettuce_companions::SoulChangeSet {
                    recorded_at: now,
                    ..change_set
                })
            },
        )
        .map_err(|error| match error {
            crate::companion::soul_growth_edit::SoulApplyError::Prepare(error) => {
                CompanionGrowthExecutionError::Policy(error)
            }
            crate::companion::soul_growth_edit::SoulApplyError::Soul(error) => {
                CompanionGrowthExecutionError::Soul(error)
            }
        })?;
        let applied_facts = match change_set {
            Some(change_set) => change_set.additions.len(),
            None => crate::companion::soul_growth_edit::stored_growth_count(
                &self
                    .repository
                    .get(run.soul_owner())
                    .map_err(CompanionGrowthExecutionError::Soul)?
                    .ok_or(CompanionGrowthExecutionError::Soul(
                        lettuce_companions::SoulRepositoryError::NotFound,
                    ))?
                    .facts,
                &checkpoint
                    .proposals
                    .iter()
                    .map(|proposal| proposal.id.clone())
                    .collect::<Vec<_>>(),
            ),
        };
        Ok(CompanionGrowthExecutionResult {
            receipt: Some(receipt),
            applied_facts,
            proposal_replayed,
        })
    }
}

fn build_request(
    run: &CompanionGrowthRun,
    prompt: &PromptDocument,
    text: &crate::generation::runtime_text::RuntimeText,
    handle: &JobHandle,
    stream_sink: Option<RequestId>,
) -> Result<InferenceRequest, CompanionGrowthExecutionError> {
    if prompt.status != LifecycleStatus::Active
        || prompt.purpose != PromptPurpose::CompanionGrowthcycle
    {
        return Err(CompanionGrowthExecutionError::InvalidPrompt {
            reason: "prompt is inactive or has the wrong purpose".to_owned(),
        });
    }
    let growth = crate::companion::companion_prompt_text::render_growth_values(
        text,
        &growth_prompt_facts(
            &run.authored_soul,
            &run.soul,
            &run.fresh_memories,
            run.created_at,
        ),
    )
    .map_err(|error| CompanionGrowthExecutionError::InvalidPrompt {
        reason: error.to_string(),
    })?;
    let mut values = PromptRenderValues {
        character_name: run.companion_name.clone(),
        ..PromptRenderValues::default()
    };
    values
        .purpose_values
        .insert(PromptVariable::CompanionName, run.companion_name.clone());
    values.purpose_values.insert(
        PromptVariable::ChangeableCategories,
        growth.changeable_categories,
    );
    values
        .purpose_values
        .insert(PromptVariable::CurrentGrowth, growth.current_growth);
    values
        .purpose_values
        .insert(PromptVariable::NewMemories, growth.new_memories);
    let rendered = render_prompt(
        prompt,
        &PromptRenderContext {
            conditions: lettuce_context::PromptConditionContext {
                chat_mode: PromptEntryChatMode::Direct,
                info_source: PromptEntryInfoSource::Memory,
                message_count: run.fresh_memories.len(),
                participant_count: 2,
                recent_text: run
                    .fresh_memories
                    .iter()
                    .map(|memory| memory.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                dynamic_memory_enabled: true,
                companion_mode_enabled: true,
                provider_id: Some(run.profile.chat_profile.provider_kind.clone()),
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
        .map_err(|error| CompanionGrowthExecutionError::InvalidPrompt {
            reason: error.to_string(),
        })?;
    let in_chat = rendered
        .in_chat
        .iter()
        .map(|entry| {
            rendered_message(entry)
                .map(|message| (entry.depth, message))
                .map_err(|error| CompanionGrowthExecutionError::InvalidPrompt {
                    reason: error.to_string(),
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    insert_in_chat_messages(&mut messages, in_chat);
    if messages.is_empty() {
        return Err(CompanionGrowthExecutionError::InvalidPrompt {
            reason: "rendered prompt has no messages".to_owned(),
        });
    }
    let input_bytes = messages
        .iter()
        .flat_map(|message| &message.parts)
        .try_fold(0usize, |total, part| match part {
            lettuce_conversations::ProviderContextPart::Text { text } => {
                total.checked_add(text.len())
            }
            _ => None,
        })
        .and_then(|value| u32::try_from(value).ok())
        .ok_or(CompanionGrowthExecutionError::ContextTooLarge {
            reason: "prompt text exceeds the byte limit",
        })?;
    let mut profile = run.profile.clone();
    profile.tool_policy = ToolPolicy::Required;
    profile.output_policy = OutputPolicy::Plain;
    let request = InferenceRequest {
        turn_id: GenerationTurnId::from_uuid(Uuid::new_v5(&run.job_id.as_uuid(), b"growth")),
        attempt_id: GenerationAttemptId::from_uuid(Uuid::new_v5(
            &run.job_id.as_uuid(),
            b"growth-attempt",
        )),
        operation: GenerationOperation::Send,
        profile,
        context: ProviderNeutralContext {
            messages,
            attributions: ContextAttributions {
                usage_snapshot: Some(lettuce_conversations::UsageRecordSnapshot {
                    character_id: Some(run.character_id),
                    character_name: Some(run.companion_name.clone()),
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
                selected_messages: u32::try_from(run.fresh_memories.len()).map_err(|_| {
                    CompanionGrowthExecutionError::ContextTooLarge {
                        reason: "selected message count does not fit in u32",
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
        tools: Some(growth_tool_request(&|key| {
            text.render_with(key, []).unwrap_or_default()
        })),
        prompt_cache_key: None,
    };
    request
        .validate()
        .map_err(|error| CompanionGrowthExecutionError::InvalidPrompt {
            reason: error.to_string(),
        })?;
    Ok(request)
}

fn cleanup<R: ProviderReplayArtifactPort + ?Sized>(
    repository: &R,
    outcome: &lettuce_conversations::InferenceOutcome,
) -> Result<(), CompanionGrowthExecutionError> {
    cleanup_outcome_replays(repository, outcome).map_err(|error| {
        CompanionGrowthExecutionError::ReplayCleanup {
            reason: error.to_string(),
        }
    })
}
