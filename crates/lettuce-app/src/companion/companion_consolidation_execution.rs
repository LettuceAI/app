use lettuce_companions::{
    CompanionConsolidationProposalCheckpoint, CompanionConsolidationRun,
    CompanionConsolidationRunRepository, CompanionConsolidationRunRepositoryError,
    SoulApplyReceipt, SoulPolicyError, SoulRepository, SoulRepositoryError,
    consolidation_prompt_facts, consolidation_tool_request, parse_consolidation_proposal,
    prepare_consolidation_change_set,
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
pub struct CompanionConsolidationExecutionResult {
    pub receipt: Option<SoulApplyReceipt>,
    pub applied_changes: usize,
    pub proposal_replayed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum CompanionConsolidationExecutionError {
    #[error("companion consolidation execution ownership is invalid: {reason}")]
    InvalidOwnership { reason: &'static str },
    #[error("companion consolidation prompt is invalid: {reason}")]
    InvalidPrompt { reason: String },
    #[error("companion consolidation inference was cancelled")]
    Cancelled,
    #[error("companion consolidation inference returned an invalid response: {reason}")]
    InvalidResponse { reason: String },
    #[error("companion consolidation request is too large: {reason}")]
    ContextTooLarge { reason: &'static str },
    #[error("companion consolidation prompt rendering failed: {0}")]
    Prompt(#[from] PromptRenderError),
    #[error("companion consolidation provider failed: {0}")]
    Inference(PortError),
    #[error("companion consolidation replay cleanup failed: {reason}")]
    ReplayCleanup { reason: String },
    #[error("companion consolidation run persistence failed: {0}")]
    Run(CompanionConsolidationRunRepositoryError),
    #[error("companion consolidation policy rejected proposals: {0:?}")]
    Policy(SoulPolicyError),
    #[error("companion consolidation Soul persistence failed: {0:?}")]
    Soul(SoulRepositoryError),
}

#[derive(Debug)]
pub struct CompanionConsolidationExecutionCoordinator<'a, R: ?Sized, I: ?Sized> {
    repository: &'a R,
    inference: &'a I,
}

impl<'a, R: ?Sized, I: ?Sized> CompanionConsolidationExecutionCoordinator<'a, R, I> {
    #[must_use]
    pub const fn new(repository: &'a R, inference: &'a I) -> Self {
        Self {
            repository,
            inference,
        }
    }
}

impl<
    R: CompanionConsolidationRunRepository
        + SoulRepository
        + ProviderReplayArtifactPort
        + lettuce_usage::JobUsageLedger
        + crate::generation::runtime_text::RuntimeTextSource
        + ?Sized,
    I: InferencePort + ?Sized,
> CompanionConsolidationExecutionCoordinator<'_, R, I>
{
    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn run(
        &self,
        job_id: JobId,
        prompt: &PromptDocument,
        handle: &JobHandle,
        stream_sink: Option<RequestId>,
        now: TimestampMillis,
    ) -> Result<CompanionConsolidationExecutionResult, CompanionConsolidationExecutionError> {
        if handle.id() != job_id {
            return Err(CompanionConsolidationExecutionError::InvalidOwnership {
                reason: "handle belongs to another job",
            });
        }
        let mut run = self
            .repository
            .load_companion_consolidation_run(job_id)
            .map_err(CompanionConsolidationExecutionError::Run)?;
        let proposal_replayed = run.proposal_checkpoint.is_some();
        if run.proposal_checkpoint.is_none() {
            if handle.cancellation_token().is_cancelled() {
                return Err(CompanionConsolidationExecutionError::Cancelled);
            }
            let outcome = crate::jobs::job_inference_usage::run_job_inference(
                self.repository,
                self.inference,
                job_id,
                build_request(
                    &run,
                    prompt,
                    &crate::generation::runtime_text::RuntimeText::load(
                        self.repository,
                        crate::BuiltInPromptId::CompanionRuntime,
                    )
                    .map_err(|error| {
                        CompanionConsolidationExecutionError::InvalidPrompt {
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
            .map_err(|error| match error {
                PortError::Cancelled => CompanionConsolidationExecutionError::Cancelled,
                other => CompanionConsolidationExecutionError::Inference(other),
            })?;
            if handle.cancellation_token().is_cancelled()
                || matches!(outcome.finish_reason, FinishReason::Cancelled)
            {
                cleanup(self.repository, &outcome)?;
                return Err(CompanionConsolidationExecutionError::Cancelled);
            }
            if let Err(error) = outcome.validate() {
                cleanup(self.repository, &outcome)?;
                return Err(CompanionConsolidationExecutionError::InvalidResponse {
                    reason: format!("outcome failed validation: {error}"),
                });
            }
            if outcome.candidates.len() != 1 {
                cleanup(self.repository, &outcome)?;
                return Err(CompanionConsolidationExecutionError::InvalidResponse {
                    reason: "outcome has more or fewer than one candidate".to_owned(),
                });
            }
            if matches!(outcome.finish_reason, FinishReason::Error) {
                cleanup(self.repository, &outcome)?;
                return Err(CompanionConsolidationExecutionError::InvalidResponse {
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
            let checkpoint = CompanionConsolidationProposalCheckpoint {
                usage: outcome.usage.clone(),
                proposal: parse_consolidation_proposal(
                    &candidate.tool_calls,
                    (!fallback.is_empty()).then_some(fallback.as_str()),
                ),
                reduced_at: run.created_at,
            };
            run = match self
                .repository
                .commit_companion_consolidation_proposal(job_id, checkpoint)
            {
                Ok(run) => run,
                Err(error) => {
                    cleanup(self.repository, &outcome)?;
                    return Err(CompanionConsolidationExecutionError::Run(error));
                }
            };
            cleanup(self.repository, &outcome)?;
        }
        let checkpoint = run.proposal_checkpoint.as_ref().ok_or(
            CompanionConsolidationExecutionError::InvalidOwnership {
                reason: "run has no proposal checkpoint",
            },
        )?;
        if checkpoint.proposal.core_adjustments.is_empty()
            && checkpoint.proposal.retire_ids.is_empty()
        {
            return Ok(CompanionConsolidationExecutionResult {
                receipt: None,
                applied_changes: 0,
                proposal_replayed,
            });
        }
        let (receipt, change_set) = crate::companion::soul_growth_edit::apply_on_latest_soul(
            self.repository,
            run.soul_owner(),
            run.operation_id,
            &run.soul,
            |soul| {
                prepare_consolidation_change_set(
                    soul,
                    soul.revision,
                    checkpoint.proposal.core_adjustments.clone(),
                    checkpoint.proposal.retire_ids.clone(),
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
                CompanionConsolidationExecutionError::Policy(error)
            }
            crate::companion::soul_growth_edit::SoulApplyError::Soul(error) => {
                CompanionConsolidationExecutionError::Soul(error)
            }
        })?;
        let applied_changes = match change_set {
            Some(change_set) => change_set.additions.len() + change_set.supersessions.len(),
            None => {
                let facts = self
                    .repository
                    .get(run.soul_owner())
                    .map_err(CompanionConsolidationExecutionError::Soul)?
                    .ok_or(CompanionConsolidationExecutionError::Soul(
                        SoulRepositoryError::NotFound,
                    ))?
                    .facts;
                let added = crate::companion::soul_growth_edit::stored_growth_count(
                    &facts,
                    &checkpoint
                        .proposal
                        .core_adjustments
                        .iter()
                        .map(|proposal| proposal.id.clone())
                        .collect::<Vec<_>>(),
                );
                let superseded = facts
                    .iter()
                    .filter(|fact| {
                        fact.superseded_by.as_ref().is_some_and(|replacement| {
                            checkpoint
                                .proposal
                                .core_adjustments
                                .iter()
                                .any(|proposal| &proposal.id == replacement)
                        }) || (fact.superseded_at.is_some()
                            && checkpoint.proposal.retire_ids.contains(&fact.id))
                    })
                    .count();
                added + superseded
            }
        };
        Ok(CompanionConsolidationExecutionResult {
            receipt: Some(receipt),
            applied_changes,
            proposal_replayed,
        })
    }
}

fn build_request(
    run: &CompanionConsolidationRun,
    prompt: &PromptDocument,
    text: &crate::generation::runtime_text::RuntimeText,
    handle: &JobHandle,
    stream_sink: Option<RequestId>,
) -> Result<InferenceRequest, CompanionConsolidationExecutionError> {
    if prompt.status != LifecycleStatus::Active
        || prompt.purpose != PromptPurpose::CompanionConsolidation
    {
        return Err(CompanionConsolidationExecutionError::InvalidPrompt {
            reason: "prompt is inactive or has the wrong purpose".to_owned(),
        });
    }
    let consolidation = crate::companion::companion_prompt_text::render_consolidation_values(
        text,
        &consolidation_prompt_facts(&run.authored_soul, &run.soul, run.created_at),
    )
    .map_err(
        |error| CompanionConsolidationExecutionError::InvalidPrompt {
            reason: error.to_string(),
        },
    )?;
    let mut values = PromptRenderValues {
        character_name: run.companion_name.clone(),
        ..PromptRenderValues::default()
    };
    values
        .purpose_values
        .insert(PromptVariable::CompanionName, run.companion_name.clone());
    values
        .purpose_values
        .insert(PromptVariable::AuthoredCore, consolidation.authored_core);
    values
        .purpose_values
        .insert(PromptVariable::CurrentCore, consolidation.current_core);
    values.purpose_values.insert(
        PromptVariable::AccumulatedGrowth,
        consolidation.accumulated_growth,
    );
    let rendered = render_prompt(
        prompt,
        &PromptRenderContext {
            conditions: lettuce_context::PromptConditionContext {
                chat_mode: PromptEntryChatMode::Direct,
                info_source: PromptEntryInfoSource::Memory,
                message_count: run.soul.facts.len(),
                participant_count: 2,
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
        .map_err(
            |error| CompanionConsolidationExecutionError::InvalidPrompt {
                reason: error.to_string(),
            },
        )?;
    let in_chat = rendered
        .in_chat
        .iter()
        .map(|entry| {
            rendered_message(entry)
                .map(|message| (entry.depth, message))
                .map_err(
                    |error| CompanionConsolidationExecutionError::InvalidPrompt {
                        reason: error.to_string(),
                    },
                )
        })
        .collect::<Result<Vec<_>, _>>()?;
    insert_in_chat_messages(&mut messages, in_chat);
    if messages.is_empty() {
        return Err(CompanionConsolidationExecutionError::InvalidPrompt {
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
        .ok_or(CompanionConsolidationExecutionError::ContextTooLarge {
            reason: "prompt text exceeds the byte limit",
        })?;
    let mut profile = run.profile.clone();
    profile.tool_policy = ToolPolicy::Required;
    profile.output_policy = OutputPolicy::Plain;
    let request = InferenceRequest {
        turn_id: GenerationTurnId::from_uuid(Uuid::new_v5(&run.job_id.as_uuid(), b"consolidation")),
        attempt_id: GenerationAttemptId::from_uuid(Uuid::new_v5(
            &run.job_id.as_uuid(),
            b"consolidation-attempt",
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
                selected_messages: u32::try_from(run.soul.facts.len()).map_err(|_| {
                    CompanionConsolidationExecutionError::ContextTooLarge {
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
        tools: Some(consolidation_tool_request(&|key| {
            text.render_with(key, []).unwrap_or_default()
        })),
        prompt_cache_key: None,
    };
    request.validate().map_err(
        |error| CompanionConsolidationExecutionError::InvalidPrompt {
            reason: error.to_string(),
        },
    )?;
    Ok(request)
}

fn cleanup<R: ProviderReplayArtifactPort + ?Sized>(
    repository: &R,
    outcome: &lettuce_conversations::InferenceOutcome,
) -> Result<(), CompanionConsolidationExecutionError> {
    cleanup_outcome_replays(repository, outcome).map_err(|error| {
        CompanionConsolidationExecutionError::ReplayCleanup {
            reason: error.to_string(),
        }
    })
}
