use lettuce_conversations::{
    ConversationReader, ConversationRepositoryError, GenerationAttemptStatus, GenerationTurnStatus,
    InferenceOutcome, InferencePort, InferenceRequest, InitialInferenceBinding,
    InitialInferenceRepository, InitialInferenceResult, PortError, ProviderReplayArtifactPort,
    ValidationError,
};
use lettuce_jobs::handle::JobHandle;
use lettuce_types::{ConversationId, TimestampMillis};
use lettuce_usage::JobUsageLedger;

use crate::jobs::job_inference_usage::JobInferenceError;

#[derive(Debug)]
pub struct ConversationInitialInferenceCoordinator<'a, R: ?Sized, I: ?Sized> {
    repository: &'a R,
    inference: &'a I,
}

impl<
    'a,
    R: ConversationReader
        + JobUsageLedger
        + ProviderReplayArtifactPort
        + InitialInferenceRepository
        + ?Sized,
    I: InferencePort + ?Sized,
> ConversationInitialInferenceCoordinator<'a, R, I>
{
    #[must_use]
    pub const fn new(repository: &'a R, inference: &'a I) -> Self {
        Self {
            repository,
            inference,
        }
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn run(
        &self,
        conversation_id: ConversationId,
        handle: &JobHandle,
        request: InferenceRequest,
        now: TimestampMillis,
    ) -> Result<InferenceOutcome, ConversationInitialInferenceError> {
        request.validate()?;
        let turn = self.repository.get_turn(request.turn_id)?;
        let attempt = turn
            .attempts
            .iter()
            .find(|attempt| attempt.id == request.attempt_id)
            .ok_or(ConversationInitialInferenceError::InvalidOwnership {
                reason: "the turn has no such attempt",
            })?;
        if turn.conversation_id != conversation_id
            || turn.operation != request.operation
            || attempt.job_id != Some(handle.id())
            || request.cancellation != Some(handle.id())
        {
            return Err(ConversationInitialInferenceError::InvalidOwnership {
                reason: "turn, operation, attempt job or request cancellation differs from the handle",
            });
        }
        {
            let model = turn.resolved_model.as_ref().ok_or(
                ConversationInitialInferenceError::InvalidModel {
                    reason: "the turn has no resolved model",
                },
            )?;
            let profile = &request.profile.chat_profile;
            if model.source_id != profile.model_profile_id
                || model.source_revision != profile.model_revision
                || model.provider_account_id != profile.provider_account_id
                || model.provider_account_revision != profile.provider_account_revision
                || model.provider_protocol != profile.provider_protocol
                || model.external_model_id != profile.external_model_id
            {
                return Err(ConversationInitialInferenceError::InvalidModel {
                    reason: "the resolved model differs from the request profile",
                });
            }
        }
        if turn.prompt != request.context.attributions.prompt
            || turn.lorebooks != request.context.attributions.lorebooks
            || turn.memory != request.context.attributions.memory
        {
            return Err(ConversationInitialInferenceError::InvalidOwnership {
                reason: "the request attributions differ from the turn",
            });
        }
        let binding = InitialInferenceBinding::from_request(conversation_id, &request)?;
        if let Some(record) = self.repository.initial_inference(&binding)? {
            return replay(record.result);
        }
        if turn.status != GenerationTurnStatus::Running
            || attempt.status != GenerationAttemptStatus::Running
        {
            return Err(ConversationInitialInferenceError::InvalidOwnership {
                reason: "the turn or attempt is not running",
            });
        }
        if handle.cancellation_token().is_cancelled() {
            return Err(ConversationInitialInferenceError::Cancelled);
        }
        let admission = self
            .repository
            .admit_initial_inference(conversation_id, &request, now)?;
        if !admission.created {
            return replay(admission.record.result);
        }
        if handle.cancellation_token().is_cancelled() {
            return Err(ConversationInitialInferenceError::Cancelled);
        }
        let streamed = request.stream_sink.is_some();
        let outcome = crate::jobs::job_inference_usage::run_job_inference_with_id(
            self.repository,
            self.inference,
            handle.id(),
            request,
            now,
            admission.record.usage_event_id,
        )
        .await;
        let result = match outcome {
            Ok(mut outcome) => {
                if handle.cancellation_token().is_cancelled() {
                    cleanup_provider_replays(self.repository, &outcome)?;
                    if streamed && has_visible_output(&outcome) {
                        outcome.finish_reason = lettuce_conversations::FinishReason::Cancelled;
                        for candidate in &mut outcome.candidates {
                            candidate.provider_replay = None;
                            candidate.tool_calls.clear();
                        }
                        InitialInferenceResult::Response(outcome)
                    } else {
                        InitialInferenceResult::Failed(PortError::Cancelled)
                    }
                } else {
                    let result = InitialInferenceResult::Response(outcome);
                    if result.validate().is_err() {
                        if let InitialInferenceResult::Response(outcome) = &result {
                            cleanup_provider_replays(self.repository, outcome)?;
                        }
                        InitialInferenceResult::Failed(PortError::Rejected)
                    } else {
                        result
                    }
                }
            }
            Err(JobInferenceError::Provider(error)) => InitialInferenceResult::Failed(error),
            Err(JobInferenceError::Evidence { reason }) => {
                return Err(ConversationInitialInferenceError::Repository(
                    ConversationRepositoryError::Storage { reason },
                ));
            }
        };
        let saved = self
            .repository
            .settle_initial_inference(&binding, &result, now);
        if saved.is_err()
            && let InitialInferenceResult::Response(outcome) = &result
        {
            cleanup_provider_replays(self.repository, outcome)?;
        }
        replay(saved?.result)
    }
}

fn replay(
    result: Option<InitialInferenceResult>,
) -> Result<InferenceOutcome, ConversationInitialInferenceError> {
    match result {
        Some(InitialInferenceResult::Response(outcome)) => Ok(outcome),
        Some(InitialInferenceResult::Failed(PortError::Cancelled)) => {
            Err(ConversationInitialInferenceError::Cancelled)
        }
        Some(InitialInferenceResult::Failed(error)) => {
            Err(ConversationInitialInferenceError::Inference(error))
        }
        None => Err(ConversationInitialInferenceError::Pending),
    }
}

/// Whether a reply has visible text or a whole image worth keeping when the
/// user stops it; only a streamed reply has shown its text to the user.
pub(crate) fn has_visible_output(outcome: &InferenceOutcome) -> bool {
    outcome
        .candidates
        .iter()
        .any(lettuce_conversations::InferenceCandidate::has_visible_output)
}

fn cleanup_provider_replays<R: ProviderReplayArtifactPort + ?Sized>(
    repository: &R,
    outcome: &InferenceOutcome,
) -> Result<(), lettuce_conversations::ArtifactError> {
    let mut ids = std::collections::BTreeSet::new();
    for candidate in &outcome.candidates {
        if let Some(replay) = &candidate.provider_replay {
            ids.insert(replay.artifact_id);
        }
        for call in &candidate.tool_calls {
            if let Some(replay) = &call.provider_replay {
                ids.insert(replay.artifact_id);
            }
        }
    }
    for id in ids {
        repository.cleanup_orphan_provider_replay(id)?;
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum ConversationInitialInferenceError {
    #[error("initial inference is pending and requires attempt recovery")]
    Pending,
    #[error("conversation inference ownership is invalid: {reason}")]
    InvalidOwnership { reason: &'static str },
    #[error("conversation inference model identity is invalid: {reason}")]
    InvalidModel { reason: &'static str },
    #[error("conversation inference was cancelled")]
    Cancelled,
    #[error("conversation inference request is invalid: {0}")]
    Validation(#[from] ValidationError),
    #[error("conversation inference repository failed: {0}")]
    Repository(#[from] ConversationRepositoryError),
    #[error("conversation inference replay cleanup failed: {0}")]
    Artifact(#[from] lettuce_conversations::ArtifactError),
    #[error("conversation inference provider failed: {0}")]
    Inference(PortError),
}
