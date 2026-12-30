use crate::creation::creation_prompt::CreationPromptMedia;
use crate::jobs::job_inference_usage::{JobInferenceError, run_job_inference};
use lettuce_conversations::{
    ContextAttributions, ContextBudgetReport, FinishReason, GenerationOperation, InferenceOutcome,
    InferencePort, InferenceRequest, MessagePart, MessageRole, PortError, ProviderContextPart,
    ProviderNeutralContext, ProviderNeutralMessage, ProviderReplayArtifactPort,
    ResolvedInferenceProfile, ToolPolicy, TranscriptToolCall, TranscriptToolResult, UsageCounters,
    UsageUnavailableReason,
};
use lettuce_creation::{
    AdmittedCreationToolCall, CreationAttemptFailureCode, CreationAttemptOwner,
    CreationAttemptRecovery, CreationAttemptRepository, CreationAttemptStatus,
    CreationAttemptSuccessSettlement, CreationInferenceAttempt, CreationInferenceRound,
    CreationProposal, CreationRepositoryError, CreationRoundFinishReason,
    CreationTurnAttemptAdmission, CreationWorkflow, CreationWorkflowRepository,
    MAX_CREATION_INFERENCE_ROUNDS, NewCreationAttemptRecovery, NewCreationInferenceRound,
    NewCreationToolCall, NewCreationTurnAttempt, creation_inference_profile_fingerprint,
    reduce_creation_tool_calls,
};
use lettuce_jobs::handle::JobHandle;
use lettuce_types::{
    CreationProposalId, CreationTurnId, CreationWorkflowId, GenerationAttemptId, GenerationTurnId,
    RequestId, Revision, TimestampMillis,
};
use lettuce_usage::JobUsageLedger;

#[derive(Debug, Clone, PartialEq)]
pub struct CreationTurnDispatchRequest {
    pub workflow_id: CreationWorkflowId,
    pub expected_workflow_revision: Revision,
    pub base_proposal_id: CreationProposalId,
    pub turn_id: CreationTurnId,
    pub attempt_id: GenerationAttemptId,
    pub planned_proposal_id: CreationProposalId,
    pub user_message: String,
    pub profile: ResolvedInferenceProfile,
    pub now: TimestampMillis,
}

pub fn admit_creation_turn_dispatch<R: CreationAttemptRepository + ?Sized>(
    repository: &R,
    request: CreationTurnDispatchRequest,
    handle: &JobHandle,
) -> Result<CreationTurnAttemptAdmission, CreationContinuationError> {
    let profile_fingerprint =
        creation_inference_profile_fingerprint(&request.profile).map_err(|error| {
            CreationContinuationError::InvalidProfile {
                reason: error.to_string(),
            }
        })?;
    repository
        .admit_creation_turn_attempt(NewCreationTurnAttempt {
            workflow_id: request.workflow_id,
            expected_workflow_revision: request.expected_workflow_revision,
            base_proposal_id: request.base_proposal_id,
            turn_id: request.turn_id,
            attempt_id: request.attempt_id,
            planned_proposal_id: request.planned_proposal_id,
            user_message: request.user_message,
            inputs: lettuce_creation::CreationTurnInputs::default(),
            job_id: handle.id(),
            profile_fingerprint,
            now: request.now,
        })
        .map_err(Into::into)
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreationRegenerationDispatchRequest {
    pub workflow_id: CreationWorkflowId,
    pub expected_workflow_revision: Revision,
    pub regenerated_turn_id: CreationTurnId,
    pub turn_id: CreationTurnId,
    pub attempt_id: GenerationAttemptId,
    pub planned_proposal_id: CreationProposalId,
    pub profile: ResolvedInferenceProfile,
    pub now: TimestampMillis,
}

/// Discards the latest answered turn's reply and draft changes and admits a
/// new turn that resends its message with the current profile.
pub fn admit_creation_regeneration_dispatch<R: CreationAttemptRepository + ?Sized>(
    repository: &R,
    request: CreationRegenerationDispatchRequest,
    handle: &JobHandle,
) -> Result<CreationTurnAttemptAdmission, CreationContinuationError> {
    let profile_fingerprint =
        creation_inference_profile_fingerprint(&request.profile).map_err(|error| {
            CreationContinuationError::InvalidProfile {
                reason: error.to_string(),
            }
        })?;
    repository
        .admit_creation_regeneration(lettuce_creation::NewCreationRegeneration {
            workflow_id: request.workflow_id,
            expected_workflow_revision: request.expected_workflow_revision,
            regenerated_turn_id: request.regenerated_turn_id,
            turn_id: request.turn_id,
            attempt_id: request.attempt_id,
            planned_proposal_id: request.planned_proposal_id,
            job_id: handle.id(),
            profile_fingerprint,
            now: request.now,
        })
        .map_err(Into::into)
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreationRecoveryDispatchRequest {
    pub workflow_id: CreationWorkflowId,
    pub turn_id: CreationTurnId,
    pub parent_attempt_id: GenerationAttemptId,
    pub child_attempt_id: GenerationAttemptId,
    pub planned_proposal_id: CreationProposalId,
    pub profile: ResolvedInferenceProfile,
    pub now: TimestampMillis,
}

pub fn recover_creation_dispatch<R: CreationAttemptRepository + ?Sized>(
    repository: &R,
    request: CreationRecoveryDispatchRequest,
    child_handle: &JobHandle,
) -> Result<CreationAttemptRecovery, CreationContinuationError> {
    let profile_fingerprint =
        creation_inference_profile_fingerprint(&request.profile).map_err(|error| {
            CreationContinuationError::InvalidProfile {
                reason: error.to_string(),
            }
        })?;
    repository
        .recover_creation_attempt(NewCreationAttemptRecovery {
            owner: CreationAttemptOwner {
                workflow_id: request.workflow_id,
                turn_id: request.turn_id,
            },
            parent_attempt_id: request.parent_attempt_id,
            child_attempt_id: request.child_attempt_id,
            planned_proposal_id: request.planned_proposal_id,
            job_id: child_handle.id(),
            profile_fingerprint,
            now: request.now,
        })
        .map_err(Into::into)
}

pub trait CreationRoundObserver: std::fmt::Debug + Send + Sync {
    fn committed(&self);
}

/// An image a creator tool call asks for, with the subject the avatar prompt describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CreationImageRequest {
    pub workflow_id: lettuce_types::CreationWorkflowId,
    pub attempt_id: GenerationAttemptId,
    pub call_ordinal: u16,
    pub prompt: String,
    pub source: Option<lettuce_types::AssetId>,
    pub subject_name: String,
    pub subject_description: String,
}

/// The session's images and references, read when an attempt runs, and the image jobs its tool calls start.
#[async_trait::async_trait]
pub(crate) trait CreationSessionMedia: std::fmt::Debug + Send + Sync {
    fn images(
        &self,
        workflow_id: lettuce_types::CreationWorkflowId,
    ) -> Result<CreationSessionImages, CreationRepositoryError>;
    fn reference(
        &self,
        reference: &lettuce_creation::CreationReference,
    ) -> Option<crate::creation::creation_prompt::CreationReferenceText>;
    fn image_input(&self) -> bool;
    /// The images the attempt's calls produced so far, by call ordinal.
    fn made_images(
        &self,
        attempt_id: GenerationAttemptId,
    ) -> Result<std::collections::HashMap<u16, lettuce_types::AssetId>, CreationRepositoryError>;
    /// Makes the image and records it, or records that it failed; returns once it settled. Cancelling `cancellation`
    /// cancels the image job.
    async fn make_image(
        &self,
        request: CreationImageRequest,
        cancellation: &lettuce_jobs::handle::CancellationToken,
    ) -> Result<(), CreationRepositoryError>;
}

/// `known` are the images tool calls may name; `gallery` is what the creator sees listed.
#[derive(Debug, Clone, Default)]
pub(crate) struct CreationSessionImages {
    pub known: Vec<lettuce_types::AssetId>,
    pub gallery: Vec<crate::creation::creation_prompt::CreationPromptImage>,
}

#[derive(Debug)]
pub struct CreationContinuationCoordinator<'a, R: ?Sized, I: ?Sized> {
    repository: &'a R,
    inference: &'a I,
    tool_fallback: Option<lettuce_creation::CreationFallbackFormat>,
    prompt_documents: Option<(
        lettuce_context::PromptDocument,
        lettuce_context::PromptDocument,
    )>,
    round_observer: Option<&'a dyn CreationRoundObserver>,
    session_media: Option<&'a dyn CreationSessionMedia>,
}

impl<
    'a,
    R: CreationWorkflowRepository
        + CreationAttemptRepository
        + ProviderReplayArtifactPort
        + JobUsageLedger
        + crate::generation::runtime_text::RuntimeTextSource,
    I: InferencePort + ?Sized,
> CreationContinuationCoordinator<'a, R, I>
{
    #[must_use]
    pub const fn new(repository: &'a R, inference: &'a I) -> Self {
        Self {
            repository,
            inference,
            tool_fallback: None,
            prompt_documents: None,
            round_observer: None,
            session_media: None,
        }
    }

    /// Uses the creation helper's tool-call setting: a JSON or XML fallback
    /// sends no native tools, adds the fallback protocol to the system prompt
    /// and reads calls from the reply text when it carries no native calls.
    #[must_use]
    pub const fn with_tool_fallback(
        mut self,
        setting: lettuce_settings::CreationHelperToolFallback,
    ) -> Self {
        self.tool_fallback = match setting {
            lettuce_settings::CreationHelperToolFallback::Native => None,
            lettuce_settings::CreationHelperToolFallback::Json => {
                Some(lettuce_creation::CreationFallbackFormat::Json)
            }
            lettuce_settings::CreationHelperToolFallback::Xml => {
                Some(lettuce_creation::CreationFallbackFormat::Xml)
            }
        };
        self
    }

    #[must_use]
    pub fn with_prompt_documents(
        mut self,
        helper: lettuce_context::PromptDocument,
        runtime: lettuce_context::PromptDocument,
    ) -> Self {
        self.prompt_documents = Some((helper, runtime));
        self
    }

    #[must_use]
    pub const fn with_round_observer(mut self, observer: &'a dyn CreationRoundObserver) -> Self {
        self.round_observer = Some(observer);
        self
    }

    #[must_use]
    pub(crate) const fn with_session_media(mut self, media: &'a dyn CreationSessionMedia) -> Self {
        self.session_media = Some(media);
        self
    }

    fn session(
        &self,
        attempt: &CreationInferenceAttempt,
        turn: &lettuce_creation::CreationTurn,
        text: &CreationPromptText,
    ) -> Result<(Vec<lettuce_types::AssetId>, CreationPromptMedia), CreationContinuationError> {
        let Some(source) = self.session_media else {
            return Ok((Vec::new(), CreationPromptMedia::default()));
        };
        let images = source.images(attempt.workflow_id)?;
        let references = text
            .dialogue
            .iter()
            .flat_map(|turn| &turn.inputs.references)
            .chain(&turn.inputs.references)
            .filter_map(|reference| Some((*reference, source.reference(reference)?)))
            .collect();
        Ok((
            images.known,
            CreationPromptMedia {
                gallery: images.gallery,
                references,
                image_input: source.image_input(),
            },
        ))
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn run(
        &self,
        attempt_id: GenerationAttemptId,
        profile: ResolvedInferenceProfile,
        handle: &JobHandle,
        stream_sink: Option<RequestId>,
        now: TimestampMillis,
    ) -> Result<CreationContinuationResult, CreationContinuationError> {
        let mut attempt = self.repository.load_creation_attempt(attempt_id)?;
        if attempt.job_id != handle.id() {
            return Err(CreationContinuationError::InvalidJobOwnership {
                reason: "attempt belongs to another job",
            });
        }
        if creation_inference_profile_fingerprint(&profile).map_err(|error| {
            CreationContinuationError::InvalidProfile {
                reason: error.to_string(),
            }
        })? != attempt.profile_fingerprint
        {
            return Err(CreationContinuationError::InvalidProfile {
                reason: "the profile fingerprint differs from the stored attempt".to_owned(),
            });
        }
        if attempt.status == CreationAttemptStatus::Created {
            attempt = self.repository.transition_creation_attempt(
                attempt.id,
                attempt.revision,
                CreationAttemptStatus::Running,
                None,
                now,
            )?;
        }
        if attempt.status == CreationAttemptStatus::Succeeded {
            return self.reconstruct_completed(attempt);
        }
        if attempt.status != CreationAttemptStatus::Running {
            return Err(CreationContinuationError::AttemptNotRunnable);
        }
        let owner = CreationAttemptOwner {
            workflow_id: attempt.workflow_id,
            turn_id: attempt.turn_id,
        };
        let workflow = self.repository.load_workflow(attempt.workflow_id)?;
        let turn = self.repository.load_turn(attempt.turn_id)?;
        let base = self.repository.load_proposal(attempt.base_proposal_id)?;
        if turn.workflow_id != attempt.workflow_id
            || turn.base_proposal_id != attempt.base_proposal_id
            || base.stage != attempt.stage
            || base.draft.kind() != attempt.target
            || (workflow.current_proposal_id != attempt.base_proposal_id
                && workflow.current_proposal_id != attempt.planned_proposal_id)
        {
            return Err(CreationContinuationError::InvalidOwnership {
                reason: "the workflow, base or attempt differ in stage, target or proposal",
            });
        }
        let prepared = self.prompt_text(&attempt).and_then(|text| {
            let (images, media) = self.session(&attempt, &turn, &text)?;
            build_creation_inference_request(
                &attempt,
                &turn,
                &base,
                &text,
                &media,
                profile,
                handle,
                stream_sink,
            )
            .map(|mut request| {
                if let lettuce_creation::CreationTarget::ExistingCharacter { id, .. } =
                    workflow.target
                    && let Some(snapshot) = request.context.attributions.usage_snapshot.as_mut()
                {
                    snapshot.character_id = Some(id);
                }
                (text, images, request)
            })
        });
        let (text, mut images, mut request) = self.fail_unless_storage(&attempt, now, prepared)?;
        let mut made = match self.session_media {
            Some(media) => media.made_images(attempt.id)?,
            None => std::collections::HashMap::new(),
        };
        let mut rounds = self
            .repository
            .list_creation_inference_rounds(owner, attempt.id)?;
        let mut calls = Vec::new();
        let mut visible_parts = Vec::new();
        let mut terminal = false;
        for (index, round) in rounds.iter().enumerate() {
            if terminal {
                return Err(CreationContinuationError::InvalidRoundHistory {
                    reason: "a round follows a terminal round".to_owned(),
                });
            }
            let replayed = self.fail_unless_storage(
                &attempt,
                now,
                replay_round(
                    &text.runtime,
                    &base,
                    &attempt,
                    &request.context,
                    &calls,
                    round,
                    ReplayImages {
                        known: &images,
                        made: &made,
                    },
                ),
            )?;
            request.context = replayed.context;
            calls = replayed.calls;
            visible_parts.extend(round.parts.clone());
            terminal = replayed.terminal;
            if terminal && index + 1 != rounds.len() {
                return Err(CreationContinuationError::InvalidRoundHistory {
                    reason: "a terminal round is not the last round".to_owned(),
                });
            }
        }
        if terminal || attempt_limit_reached(&rounds, &calls) {
            return self.commit_success(attempt, workflow, rounds, calls, visible_parts, &images);
        }

        loop {
            if handle.cancellation_token().is_cancelled() {
                self.cancel_attempt(&attempt, now)?;
                return Err(CreationContinuationError::Cancelled);
            }
            request.validate()?;
            let outcome = match run_job_inference(
                self.repository,
                self.inference,
                handle.id(),
                request.clone(),
                now,
            )
            .await
            {
                Ok(outcome) => outcome,
                Err(JobInferenceError::Provider(PortError::Cancelled)) => {
                    self.cancel_attempt(&attempt, now)?;
                    return Err(CreationContinuationError::Cancelled);
                }
                Err(JobInferenceError::Evidence { reason }) => {
                    tracing::warn!(%reason, "creation inference usage evidence failed");
                    return Err(CreationRepositoryError::Storage {
                        reason: "inference usage evidence could not be recorded",
                    }
                    .into());
                }
                Err(JobInferenceError::Provider(error)) => {
                    let code = match error {
                        PortError::Rejected => CreationAttemptFailureCode::ProviderRejected,
                        PortError::Empty => CreationAttemptFailureCode::EmptyResponse,
                        PortError::InvalidResponse => CreationAttemptFailureCode::Internal,
                        PortError::Unavailable | PortError::Provider(_) => {
                            CreationAttemptFailureCode::ProviderUnavailable
                        }
                        PortError::Cancelled => unreachable!(),
                    };
                    self.fail_attempt(&attempt, code, now)?;
                    return Err(CreationContinuationError::Inference(error));
                }
            };
            if handle.cancellation_token().is_cancelled() {
                cleanup_outcome_replays(self.repository, &outcome)?;
                self.cancel_attempt(&attempt, now)?;
                return Err(CreationContinuationError::Cancelled);
            }
            let candidate = match validate_outcome(&outcome) {
                Ok(candidate) => match self.tool_fallback {
                    Some(format) if candidate.tool_calls.is_empty() => {
                        structured_fallback_candidate(format, candidate, calls.len())
                    }
                    _ => candidate.clone(),
                },
                Err(CreationContinuationError::Cancelled) => {
                    cleanup_outcome_replays(self.repository, &outcome)?;
                    self.cancel_attempt(&attempt, now)?;
                    return Err(CreationContinuationError::Cancelled);
                }
                Err(error) => {
                    cleanup_outcome_replays(self.repository, &outcome)?;
                    self.fail_attempt(&attempt, error.failure_code(), now)?;
                    return Err(error);
                }
            };
            let round_ordinal =
                u8::try_from(rounds.len()).map_err(|_| CreationContinuationError::RoundLimit)?;
            let next_call_ordinal = u16::try_from(calls.len()).map_err(|error| {
                CreationContinuationError::InvalidRoundHistory {
                    reason: error.to_string(),
                }
            })?;
            let mut new_round = match plan_round(&attempt, round_ordinal, &candidate, &outcome, now)
            {
                Ok(round) => round,
                Err(CreationContinuationError::Cancelled) => {
                    cleanup_outcome_replays(self.repository, &outcome)?;
                    self.cancel_attempt(&attempt, now)?;
                    return Err(CreationContinuationError::Cancelled);
                }
                Err(error) => {
                    cleanup_outcome_replays(self.repository, &outcome)?;
                    self.fail_attempt(&attempt, error.failure_code(), now)?;
                    return Err(error);
                }
            };
            new_round
                .calls
                .truncate(lettuce_creation::MAX_CREATION_OPERATIONS.saturating_sub(calls.len()));
            let round = match self.repository.admit_creation_inference_round(
                owner,
                attempt.id,
                round_ordinal,
                next_call_ordinal,
                new_round,
            ) {
                Ok(round) => round,
                Err(error) => {
                    cleanup_outcome_replays(self.repository, &outcome)?;
                    return Err(error.into());
                }
            };
            if let Some(observer) = self.round_observer {
                observer.committed();
            }
            if let Some(media) = self.session_media
                && self
                    .make_images(
                        media, &attempt, &base, &calls, &round, &images, &made, handle,
                    )
                    .await?
            {
                made = media.made_images(attempt.id)?;
                images = media.images(attempt.workflow_id)?.known;
            }
            let replayed = self.fail_unless_storage(
                &attempt,
                now,
                replay_round(
                    &text.runtime,
                    &base,
                    &attempt,
                    &request.context,
                    &calls,
                    &round,
                    ReplayImages {
                        known: &images,
                        made: &made,
                    },
                ),
            )?;
            request.context = replayed.context;
            calls = replayed.calls;
            visible_parts.extend(round.parts.clone());
            terminal = replayed.terminal;
            rounds.push(round);
            if terminal || attempt_limit_reached(&rounds, &calls) {
                return self.commit_success(
                    attempt,
                    workflow,
                    rounds,
                    calls,
                    visible_parts,
                    &images,
                );
            }
        }
    }

    /// Runs the image calls of a newly admitted round that are valid and have no image yet, one after another.
    /// Returns whether any ran.
    #[allow(clippy::too_many_arguments)]
    async fn make_images(
        &self,
        media: &dyn CreationSessionMedia,
        attempt: &CreationInferenceAttempt,
        base: &CreationProposal,
        prior_calls: &[AdmittedCreationToolCall],
        round: &CreationInferenceRound,
        images: &[lettuce_types::AssetId],
        made: &std::collections::HashMap<u16, lettuce_types::AssetId>,
        handle: &JobHandle,
    ) -> Result<bool, CreationContinuationError> {
        let mut calls = prior_calls.to_vec();
        calls.extend(round.calls.iter().map(|evidence| AdmittedCreationToolCall {
            definition_version: evidence.definition_version,
            call: evidence.call.clone(),
        }));
        if calls.is_empty() {
            return Ok(false);
        }
        let first = usize::from(round.first_call_ordinal);
        let mut ran = false;
        for index in first..calls.len() {
            let ordinal = u16::try_from(index).map_err(|error| {
                CreationContinuationError::InvalidRoundHistory {
                    reason: error.to_string(),
                }
            })?;
            if made.contains_key(&ordinal) {
                continue;
            }
            let batch = reduce_creation_tool_calls(
                base,
                attempt.planned_proposal_id,
                attempt.turn_id,
                &calls[..=index],
                images,
                round.admitted_at,
            )?;
            let Some(outcome) = batch.proposal.outcomes.get(index) else {
                continue;
            };
            let lettuce_creation::CreationOperation::GenerateImage { prompt, source } =
                &outcome.operation
            else {
                continue;
            };
            if !outcome.succeeded() || handle.cancellation_token().is_cancelled() {
                continue;
            }
            let (subject_name, subject_description) = match &batch.proposal.draft {
                lettuce_creation::CreationDraft::Character {
                    name, definition, ..
                } => (name.clone(), definition.clone()),
                lettuce_creation::CreationDraft::Persona {
                    name, description, ..
                }
                | lettuce_creation::CreationDraft::Lorebook {
                    name, description, ..
                } => (name.clone(), description.clone()),
            };
            media
                .make_image(
                    CreationImageRequest {
                        workflow_id: attempt.workflow_id,
                        attempt_id: attempt.id,
                        call_ordinal: ordinal,
                        prompt: prompt.clone(),
                        source: *source,
                        subject_name: subject_name.unwrap_or_default(),
                        subject_description: subject_description.unwrap_or_default(),
                    },
                    &handle.cancellation_token(),
                )
                .await?;
            ran = true;
        }
        Ok(ran)
    }

    /// Fails the attempt on a non-storage error so it does not stay running;
    /// storage errors are left for a retry.
    fn fail_unless_storage<T>(
        &self,
        attempt: &CreationInferenceAttempt,
        now: TimestampMillis,
        result: Result<T, CreationContinuationError>,
    ) -> Result<T, CreationContinuationError> {
        match result {
            Ok(value) => Ok(value),
            Err(error @ CreationContinuationError::Repository(_)) => Err(error),
            Err(error) => {
                self.fail_attempt(attempt, CreationAttemptFailureCode::Internal, now)?;
                Err(error)
            }
        }
    }

    fn prompt_text(
        &self,
        attempt: &CreationInferenceAttempt,
    ) -> Result<CreationPromptText, CreationContinuationError> {
        Ok(CreationPromptText {
            tool_fallback: self.tool_fallback,
            helper: match &self.prompt_documents {
                Some((helper, _)) => crate::generation::runtime_text::RuntimeText::from_document(
                    crate::BuiltInPromptId::CreationHelper,
                    helper.clone(),
                ),
                None => crate::generation::runtime_text::RuntimeText::load(
                    self.repository,
                    crate::BuiltInPromptId::CreationHelper,
                )
                .map_err(|_| CreationContinuationError::RuntimeTextUnavailable)?,
            },
            runtime: match &self.prompt_documents {
                Some((_, runtime)) => crate::generation::runtime_text::RuntimeText::from_document(
                    crate::BuiltInPromptId::CreationRuntime,
                    runtime.clone(),
                ),
                None => crate::generation::runtime_text::RuntimeText::load(
                    self.repository,
                    crate::BuiltInPromptId::CreationRuntime,
                )
                .map_err(|_| CreationContinuationError::RuntimeTextUnavailable)?,
            }
            .with_literal_names(),
            dialogue: self
                .repository
                .list_creation_dialogue(attempt.workflow_id, attempt.turn_id)?,
        })
    }

    fn reconstruct_completed(
        &self,
        attempt: CreationInferenceAttempt,
    ) -> Result<CreationContinuationResult, CreationContinuationError> {
        let owner = CreationAttemptOwner {
            workflow_id: attempt.workflow_id,
            turn_id: attempt.turn_id,
        };
        let workflow = self.repository.load_workflow(attempt.workflow_id)?;
        let rounds = self
            .repository
            .list_creation_inference_rounds(owner, attempt.id)?;
        let calls = flatten_calls(&rounds);
        let proposal = if calls.is_empty() {
            None
        } else {
            Some(self.repository.load_proposal(attempt.planned_proposal_id)?)
        };
        Ok(CreationContinuationResult {
            attempt,
            workflow,
            proposal,
            visible_parts: rounds
                .iter()
                .flat_map(|round| round.parts.clone())
                .collect(),
            usage: aggregate_round_usage(&rounds)?,
            rounds,
        })
    }

    fn commit_success(
        &self,
        attempt: CreationInferenceAttempt,
        workflow: CreationWorkflow,
        rounds: Vec<CreationInferenceRound>,
        calls: Vec<AdmittedCreationToolCall>,
        visible_parts: Vec<MessagePart>,
        images: &[lettuce_types::AssetId],
    ) -> Result<CreationContinuationResult, CreationContinuationError> {
        let finished_at = rounds.last().map(|round| round.admitted_at).ok_or(
            CreationContinuationError::InvalidRoundHistory {
                reason: "the attempt has no rounds".to_owned(),
            },
        )?;
        let proposal = if calls.is_empty() {
            None
        } else {
            Some(
                reduce_creation_tool_calls(
                    &self.repository.load_proposal(attempt.base_proposal_id)?,
                    attempt.planned_proposal_id,
                    attempt.turn_id,
                    &calls,
                    images,
                    finished_at,
                )?
                .proposal,
            )
        };
        let settled =
            self.repository
                .settle_creation_attempt_success(CreationAttemptSuccessSettlement {
                    owner: CreationAttemptOwner {
                        workflow_id: attempt.workflow_id,
                        turn_id: attempt.turn_id,
                    },
                    attempt_id: attempt.id,
                    expected_attempt_revision: attempt.revision,
                    expected_workflow_revision: workflow.revision,
                    proposal,
                    now: finished_at,
                })?;
        Ok(CreationContinuationResult {
            attempt: settled.attempt,
            workflow: settled.workflow,
            proposal: settled.proposal,
            visible_parts,
            usage: aggregate_round_usage(&rounds)?,
            rounds,
        })
    }

    fn fail_attempt(
        &self,
        attempt: &CreationInferenceAttempt,
        code: CreationAttemptFailureCode,
        at: TimestampMillis,
    ) -> Result<(), CreationContinuationError> {
        self.repository.transition_creation_attempt(
            attempt.id,
            attempt.revision,
            CreationAttemptStatus::Failed,
            Some(code),
            at,
        )?;
        Ok(())
    }

    fn cancel_attempt(
        &self,
        attempt: &CreationInferenceAttempt,
        at: TimestampMillis,
    ) -> Result<(), CreationContinuationError> {
        self.repository.transition_creation_attempt(
            attempt.id,
            attempt.revision,
            CreationAttemptStatus::Cancelled,
            None,
            at,
        )?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreationContinuationResult {
    pub attempt: CreationInferenceAttempt,
    pub workflow: CreationWorkflow,
    pub proposal: Option<CreationProposal>,
    pub rounds: Vec<CreationInferenceRound>,
    pub visible_parts: Vec<MessagePart>,
    pub usage: UsageCounters,
}

/// The attempt stops after eight iterations and keeps the draft; it also
/// stops once it holds as many calls as one proposal may apply.
fn attempt_limit_reached(
    rounds: &[CreationInferenceRound],
    calls: &[AdmittedCreationToolCall],
) -> bool {
    rounds.len() >= usize::from(MAX_CREATION_INFERENCE_ROUNDS)
        || calls.len() >= lettuce_creation::MAX_CREATION_OPERATIONS
}

struct CreationPromptText {
    tool_fallback: Option<lettuce_creation::CreationFallbackFormat>,
    helper: crate::generation::runtime_text::RuntimeText,
    runtime: crate::generation::runtime_text::RuntimeText,
    dialogue: Vec<lettuce_creation::CreationDialogueTurn>,
}

fn media_grants(context: &ProviderNeutralContext) -> Vec<lettuce_types::AssetId> {
    let mut grants = Vec::new();
    for part in context.messages.iter().flat_map(|message| &message.parts) {
        if let ProviderContextPart::MediaAsset { asset_id, .. } = part
            && !grants.contains(asset_id)
        {
            grants.push(*asset_id);
        }
    }
    grants
}

#[allow(clippy::too_many_arguments)]
fn build_creation_inference_request(
    attempt: &CreationInferenceAttempt,
    turn: &lettuce_creation::CreationTurn,
    base: &CreationProposal,
    text: &CreationPromptText,
    media: &CreationPromptMedia,
    profile: ResolvedInferenceProfile,
    handle: &JobHandle,
    stream_sink: Option<RequestId>,
) -> Result<InferenceRequest, CreationContinuationError> {
    let tool_fallback = text.tool_fallback;
    let mut profile = profile;
    if (tool_fallback.is_none() && profile.tool_policy != ToolPolicy::Allowed)
        || base.id != attempt.base_proposal_id
    {
        return Err(CreationContinuationError::InvalidProfile { reason: "the profile has no tool fallback for a non-allowed tool policy, or the base proposal changed".to_owned() });
    }
    let tools = lettuce_creation::describe_creation_tools(&attempt.tool_request, &|key| {
        text.runtime.render_with(key, []).unwrap_or_default()
    });
    let fallback_protocol = tool_fallback
        .map(|format| {
            crate::creation::creation_prompt::fallback_protocol(&text.runtime, &tools, format)
        })
        .transpose()
        .map_err(|error| match error {
            crate::generation::runtime_text::RuntimeTextError::Unavailable => {
                CreationContinuationError::RuntimeTextUnavailable
            }
            crate::generation::runtime_text::RuntimeTextError::Render => {
                CreationContinuationError::PromptRender {
                    reason: "runtime prompt text failed to render".to_owned(),
                }
            }
        })?;
    if tool_fallback.is_some() {
        profile.tool_policy = ToolPolicy::Disabled;
    }
    let messages = crate::creation::creation_prompt::creation_context_messages(
        &text.helper,
        &text.runtime,
        &base.draft,
        media,
        &text.dialogue,
        &turn.user_message,
        &turn.inputs,
        profile.chat_profile.provider_protocol,
        fallback_protocol.as_deref(),
    )
    .map_err(|error| match error {
        crate::generation::runtime_text::RuntimeTextError::Unavailable => {
            CreationContinuationError::RuntimeTextUnavailable
        }
        crate::generation::runtime_text::RuntimeTextError::Render => {
            CreationContinuationError::PromptRender {
                reason: "runtime prompt text failed to render".to_owned(),
            }
        }
    })?;
    let input_bytes = messages
        .iter()
        .flat_map(|message| &message.parts)
        .map(|part| match part {
            ProviderContextPart::Text { text } => text.len(),
            _ => 0,
        })
        .try_fold(0_usize, usize::checked_add)
        .and_then(|size| u32::try_from(size).ok())
        .ok_or(CreationContinuationError::ContextTooLarge)?;
    let selected_messages =
        u32::try_from(messages.len()).map_err(|_| CreationContinuationError::ContextTooLarge)?;
    let context = ProviderNeutralContext {
        messages,
        attributions: ContextAttributions {
            usage_snapshot: Some(lettuce_conversations::UsageRecordSnapshot {
                character_name: match &base.draft {
                    lettuce_creation::CreationDraft::Character { name, .. }
                    | lettuce_creation::CreationDraft::Persona { name, .. }
                    | lettuce_creation::CreationDraft::Lorebook { name, .. } => name.clone(),
                },
                operation_kind: Some("ai_creator".into()),
                ..Default::default()
            }),
            ..Default::default()
        },
        budget: ContextBudgetReport {
            selected_messages,
            omitted_messages: 0,
            input_bytes,
            estimated_input_tokens: input_bytes.saturating_add(3) / 4,
            truncated: false,
        },
    };
    let grants = media_grants(&context);
    let request = InferenceRequest {
        turn_id: GenerationTurnId::from_uuid(turn.id.as_uuid()),
        attempt_id: attempt.id,
        operation: GenerationOperation::Send,
        profile,
        context,
        cancellation: Some(handle.id()),
        stream_sink,
        media_grants: grants,
        tools: tool_fallback.is_none().then_some(tools),
        prompt_cache_key: None,
    };
    request.validate()?;
    Ok(request)
}

fn plan_round(
    attempt: &CreationInferenceAttempt,
    ordinal: u8,
    candidate: &lettuce_conversations::InferenceCandidate,
    outcome: &InferenceOutcome,
    admitted_at: TimestampMillis,
) -> Result<NewCreationInferenceRound, CreationContinuationError> {
    let calls = candidate
        .tool_calls
        .iter()
        .enumerate()
        .map(|(position, call)| {
            let name = lettuce_creation::canonical_tool_name(&call.name);
            let definition_version = attempt
                .tool_request
                .definitions
                .iter()
                .find(|definition| definition.name == name)
                .map_or(lettuce_creation::CREATION_TOOL_VERSION, |definition| {
                    definition.version
                });
            let mut call = call.clone();
            // Local providers often omit tool-call ids or reuse a constant one, and the
            // creation adapter deduplicates provider call ids across the whole attempt,
            // so namespace the id with the round ordinal and position to keep it unique.
            // Faithful-replay calls already carry a unique provider id, so leave those
            // untouched.
            if call.provider_replay.is_none() {
                call.provider_call_id = Some(match call.provider_call_id.take() {
                    Some(id) => format!("r{ordinal}c{position}-{id}"),
                    None => format!("r{ordinal}c{position}"),
                });
            }
            Ok::<_, CreationContinuationError>(NewCreationToolCall {
                id: lettuce_types::ToolExecutionId::new(),
                definition_version,
                call,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let finish_reason = match outcome.finish_reason {
        FinishReason::Stop => CreationRoundFinishReason::Stop,
        FinishReason::Length => CreationRoundFinishReason::Length,
        FinishReason::Cancelled => return Err(CreationContinuationError::Cancelled),
        FinishReason::Error => return Err(CreationContinuationError::ProviderFailed),
    };
    let round = NewCreationInferenceRound {
        ordinal,
        parts: candidate.parts.clone(),
        provider_replay: candidate.provider_replay.clone(),
        usage: outcome.usage.clone(),
        finish_reason,
        provider_request_id: outcome.provider_request_id.clone(),
        calls,
        admitted_at,
    };
    round
        .validate()
        .map_err(|error| CreationContinuationError::InvalidCandidate {
            reason: error.to_string(),
        })?;
    Ok(round)
}

struct ReplayedRound {
    context: ProviderNeutralContext,
    calls: Vec<AdmittedCreationToolCall>,
    terminal: bool,
}

struct ReplayImages<'a> {
    known: &'a [lettuce_types::AssetId],
    made: &'a std::collections::HashMap<u16, lettuce_types::AssetId>,
}

fn replay_round(
    text: &crate::generation::runtime_text::RuntimeText,
    base: &CreationProposal,
    attempt: &CreationInferenceAttempt,
    context: &ProviderNeutralContext,
    prior_calls: &[AdmittedCreationToolCall],
    round: &CreationInferenceRound,
    images: ReplayImages<'_>,
) -> Result<ReplayedRound, CreationContinuationError> {
    round
        .validate()
        .map_err(|error| CreationContinuationError::InvalidRoundHistory {
            reason: error.to_string(),
        })?;
    let mut calls = prior_calls.to_vec();
    calls.extend(round.calls.iter().map(|evidence| AdmittedCreationToolCall {
        definition_version: evidence.definition_version,
        call: evidence.call.clone(),
    }));
    let outputs = if calls.is_empty() {
        Vec::new()
    } else {
        let batch = reduce_creation_tool_calls(
            base,
            attempt.planned_proposal_id,
            attempt.turn_id,
            &calls,
            images.known,
            round.admitted_at,
        )?;
        let first = usize::from(round.first_call_ordinal);
        let mut outputs = Vec::with_capacity(calls.len() - first);
        for (index, (call, outcome)) in calls
            .iter()
            .zip(&batch.proposal.outcomes)
            .enumerate()
            .skip(first)
        {
            let draft = if matches!(
                outcome.operation,
                lettuce_creation::CreationOperation::ShowPreview
                    | lettuce_creation::CreationOperation::RequestConfirmation
            ) && index + 1 < calls.len()
            {
                reduce_creation_tool_calls(
                    base,
                    attempt.planned_proposal_id,
                    attempt.turn_id,
                    &calls[..=index],
                    images.known,
                    round.admitted_at,
                )?
                .proposal
                .draft
            } else {
                batch.proposal.draft.clone()
            };
            outputs.push(
                crate::creation::creation_prompt::render_tool_output(
                    text,
                    &call.call,
                    outcome,
                    &draft,
                    u16::try_from(index)
                        .ok()
                        .and_then(|ordinal| images.made.get(&ordinal).copied()),
                )
                .map_err(|error| CreationContinuationError::PromptRender {
                    reason: error.to_string(),
                })?,
            );
        }
        outputs
    };
    let mut assistant_parts = round
        .parts
        .iter()
        .filter_map(|part| match part {
            MessagePart::Text { text } => Some(ProviderContextPart::Text { text: text.clone() }),
            _ => None,
        })
        .collect::<Vec<_>>();
    assistant_parts.extend(round.calls.iter().map(|evidence| {
        ProviderContextPart::ToolCall(TranscriptToolCall {
            execution_id: evidence.id,
            provider_call_id: evidence.call.provider_call_id.clone(),
            name: evidence.call.name.clone(),
            arguments: evidence.call.arguments.clone(),
            raw_arguments: evidence.call.raw_arguments.clone(),
            provider_replay: evidence.call.provider_replay.clone(),
        })
    }));
    let mut continued = context.clone();
    if !assistant_parts.is_empty() {
        continued.messages.push(ProviderNeutralMessage {
            role: MessageRole::Assistant,
            parts: assistant_parts,
        });
    }
    if !round.calls.is_empty() {
        continued.messages.push(ProviderNeutralMessage {
            role: MessageRole::User,
            parts: round
                .calls
                .iter()
                .zip(outputs)
                .map(|(evidence, output)| {
                    ProviderContextPart::ToolResult(TranscriptToolResult {
                        execution_id: evidence.id,
                        provider_call_id: evidence.call.provider_call_id.clone(),
                        name: evidence.call.name.clone(),
                        output,
                    })
                })
                .collect(),
        });
    }
    continued.validate()?;
    Ok(ReplayedRound {
        context: continued,
        calls,
        terminal: round.calls.is_empty(),
    })
}

/// Reads the calls of a reply without native calls from its text. The parsed
/// `reply` replaces the envelope as the visible text; a reply that does not
/// parse, or that yields neither calls nor text, stays as it is and ends the
/// turn.
fn structured_fallback_candidate(
    format: lettuce_creation::CreationFallbackFormat,
    candidate: &lettuce_conversations::InferenceCandidate,
    prior_calls: usize,
) -> lettuce_conversations::InferenceCandidate {
    let raw = candidate
        .parts
        .iter()
        .filter_map(|part| match part {
            MessagePart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    let parsed = match lettuce_creation::parse_creation_fallback(format, &raw) {
        Ok(parsed) => parsed,
        Err(error) => {
            tracing::warn!(?error, "creation fallback reply did not parse");
            return candidate.clone();
        }
    };
    let mut tool_calls = Vec::with_capacity(parsed.calls.len());
    for call in parsed.calls {
        let proposed = lettuce_conversations::ProposedToolCall {
            provider_call_id: Some(format!("fallback_{}", prior_calls + tool_calls.len() + 1)),
            name: call.name,
            arguments: if call.arguments.is_object() {
                call.arguments
            } else {
                serde_json::Value::Object(serde_json::Map::new())
            },
            raw_arguments: None,
            provider_replay: None,
        };
        match proposed.validate() {
            Ok(()) => tool_calls.push(proposed),
            Err(error) => {
                tracing::warn!(%error, "creation fallback call is not a valid tool call");
            }
        }
    }
    let mut parts = candidate
        .parts
        .iter()
        .filter(|part| !matches!(part, MessagePart::Text { .. }))
        .cloned()
        .collect::<Vec<_>>();
    let reply = parsed.reply.filter(|reply| !reply.trim().is_empty());
    if tool_calls.is_empty() && reply.is_none() {
        return candidate.clone();
    }
    if let Some(text) = reply {
        parts.push(MessagePart::Text { text });
    }
    lettuce_conversations::InferenceCandidate {
        ordinal: candidate.ordinal,
        parts,
        tool_calls,
        provider_replay: candidate.provider_replay.clone(),
        media: candidate.media.clone(),
    }
}

fn validate_outcome(
    outcome: &InferenceOutcome,
) -> Result<&lettuce_conversations::InferenceCandidate, CreationContinuationError> {
    outcome
        .validate()
        .map_err(|error| CreationContinuationError::InvalidCandidate {
            reason: error.to_string(),
        })?;
    if outcome.candidates.len() != 1 {
        return Err(CreationContinuationError::MultipleCandidates);
    }
    match outcome.finish_reason {
        FinishReason::Stop | FinishReason::Length => Ok(&outcome.candidates[0]),
        FinishReason::Cancelled => Err(CreationContinuationError::Cancelled),
        FinishReason::Error => Err(CreationContinuationError::ProviderFailed),
    }
}

fn cleanup_outcome_replays<R: ProviderReplayArtifactPort + ?Sized>(
    repository: &R,
    outcome: &InferenceOutcome,
) -> Result<(), CreationContinuationError> {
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
        repository.cleanup_orphan_provider_replay(id)?;
    }
    Ok(())
}

fn flatten_calls(rounds: &[CreationInferenceRound]) -> Vec<AdmittedCreationToolCall> {
    rounds
        .iter()
        .flat_map(|round| &round.calls)
        .map(|evidence| AdmittedCreationToolCall {
            definition_version: evidence.definition_version,
            call: evidence.call.clone(),
        })
        .collect()
}

fn aggregate_round_usage(
    rounds: &[CreationInferenceRound],
) -> Result<UsageCounters, CreationContinuationError> {
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut cached_input_tokens = Some(0u64);
    let mut reasoning_tokens = Some(0u64);
    let mut cache_write_tokens = Some(0u64);
    let mut web_search_requests = Some(0u64);
    let mut image_tokens = Some(0u64);
    let mut audio_tokens = Some(0u64);
    let mut total_tokens = 0u64;
    let mut total_reported = false;
    let mut provider_reported_cost = lettuce_conversations::ProviderReportedCost::new(0.0);
    for round in rounds {
        let Some(usage) = &round.usage else {
            return Ok(UsageCounters::Unavailable(
                UsageUnavailableReason::ProviderOmitted,
            ));
        };
        cached_input_tokens = cached_input_tokens
            .zip(usage.cached_input_tokens)
            .and_then(|(a, b)| a.checked_add(b));
        reasoning_tokens = reasoning_tokens
            .zip(usage.reasoning_tokens)
            .and_then(|(a, b)| a.checked_add(b));
        cache_write_tokens = cache_write_tokens
            .zip(usage.cache_write_tokens)
            .and_then(|(a, b)| a.checked_add(b));
        web_search_requests = web_search_requests
            .zip(usage.web_search_requests)
            .and_then(|(a, b)| a.checked_add(b));
        image_tokens = image_tokens
            .zip(usage.image_tokens)
            .and_then(|(a, b)| a.checked_add(b));
        audio_tokens = audio_tokens
            .zip(usage.audio_tokens)
            .and_then(|(a, b)| a.checked_add(b));
        total_tokens = total_tokens.saturating_add(usage.effective_total_tokens());
        total_reported |= usage.total_tokens.is_some();
        provider_reported_cost = provider_reported_cost
            .zip(usage.provider_reported_cost)
            .and_then(|(a, b)| a.checked_add(b));
        input_tokens = input_tokens
            .checked_add(usage.input_tokens)
            .ok_or(CreationContinuationError::UsageOverflow)?;
        output_tokens = output_tokens
            .checked_add(usage.output_tokens)
            .ok_or(CreationContinuationError::UsageOverflow)?;
    }
    Ok(UsageCounters::Known(
        lettuce_conversations::InferenceUsage {
            provider_reported_cost,
            cache_write_tokens,
            web_search_requests,
            cached_input_tokens,
            reasoning_tokens,
            image_tokens,
            audio_tokens,
            total_tokens: total_reported.then_some(total_tokens),
            input_tokens,
            output_tokens,
        },
    ))
}

impl CreationContinuationError {
    const fn failure_code(&self) -> CreationAttemptFailureCode {
        match self {
            Self::ProviderFailed => CreationAttemptFailureCode::ProviderRejected,
            Self::MultipleCandidates | Self::InvalidCandidate { .. } => {
                CreationAttemptFailureCode::ProviderRejected
            }
            _ => CreationAttemptFailureCode::Internal,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CreationContinuationError {
    #[error("creation repository failed: {0}")]
    Repository(#[from] CreationRepositoryError),
    #[error("creation tool reduction failed: {0}")]
    Tool(#[from] lettuce_creation::CreationToolContractError),
    #[error("provider inference failed: {0}")]
    Inference(PortError),
    #[error("provider replay storage failed: {0}")]
    Artifact(#[from] lettuce_conversations::ArtifactError),
    #[error("creation inference request is invalid: {0}")]
    Validation(#[from] lettuce_conversations::ValidationError),
    #[error("creation attempt is not runnable")]
    AttemptNotRunnable,
    #[error("creation attempt ownership is invalid: {reason}")]
    InvalidOwnership { reason: &'static str },
    #[error("creation attempt job ownership is invalid: {reason}")]
    InvalidJobOwnership { reason: &'static str },
    #[error("creation inference profile is invalid: {reason}")]
    InvalidProfile { reason: String },
    #[error("creation prompt context is too large")]
    ContextTooLarge,
    #[error("creation inference round history is invalid: {reason}")]
    InvalidRoundHistory { reason: String },
    #[error("provider returned multiple creation candidates")]
    MultipleCandidates,
    #[error("provider returned an invalid creation candidate: {reason}")]
    InvalidCandidate { reason: String },
    #[error("provider failed the creation request")]
    ProviderFailed,
    #[error("creation runtime text is unavailable")]
    RuntimeTextUnavailable,
    #[error("creation prompt could not be rendered: {reason}")]
    PromptRender { reason: String },
    #[error("creation request was cancelled")]
    Cancelled,
    #[error("creation inference reached its round limit")]
    RoundLimit,
    #[error("creation usage counters overflowed")]
    UsageOverflow,
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{Arc, Barrier, Mutex},
        thread,
    };

    use super::*;
    use async_trait::async_trait;
    use lettuce_conversations::{
        InferenceCandidate, InferenceUsage, InferenceWarningCode, ProposedToolCall,
    };
    use lettuce_creation::{
        CreationAttemptRepository, CreationDraft, CreationStage, CreationTarget,
        CreationWorkflowRepository, NewCreationAttempt, NewCreationTurn, NewCreationWorkflow,
    };
    use lettuce_database::Database;
    use lettuce_models::{
        CapabilityStatus, ChatParameterResolutionInput, ChatRequirements, ExpectedModelIdentity,
        ModelCapabilities, ModelKind, ModelProfile, ModelProfileConfig, ProviderAccount,
        ProviderConfig, ProviderProtocol,
    };
    use lettuce_settings::SecretOwnerId;

    fn with_built_ins(database: Database) -> Database {
        crate::BuiltInPromptService::new(&database)
            .expect("built-in prompt catalog")
            .bootstrap(TimestampMillis::new(1))
            .expect("bootstrap built-in prompts");
        database
    }
    use lettuce_types::{
        CreationProposalId, CreationTurnId, CreationWorkflowId, GenerationAttemptId, JobId,
        ModelProfileId, ProviderAccountId, Revision,
    };

    struct ScriptedInference {
        outcomes: Mutex<VecDeque<Result<InferenceOutcome, PortError>>>,
        requests: Mutex<Vec<InferenceRequest>>,
    }

    #[async_trait]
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

    fn profile() -> ResolvedInferenceProfile {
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
            external_model_id: "test-model".into(),
            display_name: "Test model".into(),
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
        let chat_profile = lettuce_models::resolve_chat_profile(
            &expected,
            &model,
            &account,
            &ChatParameterResolutionInput::default(),
            &ChatRequirements {
                require_tools: true,
                ..Default::default()
            },
        )
        .expect("resolved profile");
        ResolvedInferenceProfile {
            chat_profile,
            tool_policy: ToolPolicy::Allowed,
            output_policy: lettuce_conversations::OutputPolicy::Plain,
            safety_policy: lettuce_conversations::SafetyContext::Standard,
            correlation_id: None,
        }
    }

    fn tool_call(name: &str, arguments: serde_json::Value, id: &str) -> ProposedToolCall {
        ProposedToolCall {
            provider_call_id: Some(id.into()),
            name: name.into(),
            arguments,
            raw_arguments: None,
            provider_replay: None,
        }
    }

    fn outcome(
        parts: Vec<MessagePart>,
        calls: Vec<ProposedToolCall>,
        input: u64,
        output: u64,
    ) -> InferenceOutcome {
        InferenceOutcome {
            provider_response_id: Some(format!("gen-creation-{input}")),
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts,
                tool_calls: calls,
                provider_replay: None,
                media: Vec::new(),
            }],
            usage: Some(InferenceUsage {
                image_tokens: None,
                audio_tokens: None,
                total_tokens: None,
                provider_reported_cost: None,
                cache_write_tokens: None,
                web_search_requests: None,
                cached_input_tokens: None,
                reasoning_tokens: None,
                input_tokens: input,
                output_tokens: output,
            }),
            finish_reason: FinishReason::Stop,
            provider_finish_reason: Some("stop".into()),
            provider_request_id: Some(format!("request-{input}")),
            warning_codes: Vec::<InferenceWarningCode>::new(),
        }
    }

    fn job_handle(database: &Database) -> JobHandle {
        use lettuce_jobs::{
            JobKind, JobSpec, JobStore, JobSubject, OutcomeRef, ResourceClass, SubjectKind,
        };
        let job = database
            .create_or_get(
                JobSpec::new(
                    JobKind::CreationRun,
                    JobSubject::new(
                        SubjectKind::CreationProject,
                        GenerationAttemptId::new().to_string(),
                    )
                    .expect("job subject"),
                    OutcomeRef::Request(RequestId::new()),
                )
                .with_resources(vec![ResourceClass::Network]),
            )
            .expect("durable creation job")
            .job;
        JobHandle::new(job.id)
    }

    fn setup(
        database: &Database,
        handle: &JobHandle,
        profile: &ResolvedInferenceProfile,
    ) -> GenerationAttemptId {
        let workflow_id = CreationWorkflowId::new();
        let base_id = CreationProposalId::new();
        database
            .create_workflow(NewCreationWorkflow {
                id: workflow_id,
                initial_proposal_id: base_id,
                target: CreationTarget::NewPersona,
                initial_draft: CreationDraft::Persona {
                    name: None,
                    description: None,
                    avatar: None,
                },
                now: TimestampMillis::new(1),
            })
            .expect("workflow");
        let turn = database
            .record_user_turn(NewCreationTurn {
                id: CreationTurnId::new(),
                workflow_id,
                base_proposal_id: base_id,
                user_message: "Create a patient navigator".into(),
                now: TimestampMillis::new(2),
            })
            .expect("turn");
        let attempt_id = GenerationAttemptId::new();
        database
            .create_creation_attempt(NewCreationAttempt {
                id: attempt_id,
                owner: CreationAttemptOwner {
                    workflow_id,
                    turn_id: turn.id,
                },
                base_proposal_id: base_id,
                planned_proposal_id: CreationProposalId::new(),
                retry_parent_id: None,
                job_id: handle.id(),
                profile_fingerprint: creation_inference_profile_fingerprint(profile)
                    .expect("profile fingerprint"),
                now: TimestampMillis::new(3),
            })
            .expect("attempt");
        attempt_id
    }

    #[tokio::test]
    async fn runs_two_native_rounds_and_replays_the_committed_result_exactly() {
        let database = with_built_ins(Database::open_in_memory().expect("database"));
        let handle = job_handle(&database);
        let profile = profile();
        let attempt_id = setup(&database, &handle, &profile);
        let inference = ScriptedInference {
            outcomes: Mutex::new(VecDeque::from([
                Ok(outcome(
                    vec![MessagePart::Text {
                        text: "I have a direction.".into(),
                    }],
                    vec![
                        tool_call(
                            "set_name",
                            serde_json::json!({"name": "Navigator"}),
                            "call-name",
                        ),
                        tool_call(
                            "write_definition",
                            serde_json::json!({"definition": "Maps careful routes."}),
                            "call-description",
                        ),
                    ],
                    10,
                    4,
                )),
                Ok(outcome(
                    vec![MessagePart::Text {
                        text: "The draft is ready.".into(),
                    }],
                    vec![tool_call(
                        "show_preview",
                        serde_json::json!({}),
                        "call-preview",
                    )],
                    12,
                    3,
                )),
                Ok(outcome(
                    vec![MessagePart::Text {
                        text: "Take a look.".into(),
                    }],
                    Vec::new(),
                    5,
                    2,
                )),
            ])),
            requests: Mutex::new(Vec::new()),
        };
        let result = CreationContinuationCoordinator::new(&database, &inference)
            .run(
                attempt_id,
                profile.clone(),
                &handle,
                None,
                TimestampMillis::new(4),
            )
            .await
            .expect("continuation");
        assert_eq!(result.attempt.status, CreationAttemptStatus::Succeeded);
        assert_eq!(result.workflow.stage, CreationStage::AwaitingReview);
        assert_eq!(result.rounds.len(), 3);
        let evidence = database.job_usage(handle.id()).expect("dispatches");
        assert_eq!(evidence.len(), 3);
        for event in &evidence {
            assert_eq!(
                event
                    .snapshot
                    .as_ref()
                    .expect("admission snapshot")
                    .operation_kind
                    .as_deref(),
                Some("ai_creator")
            );
        }
        for (input, output) in [(10, 4), (12, 3), (5, 2)] {
            assert!(evidence.iter().any(|event| matches!(&event.result,
                Some(lettuce_usage::JobInferenceUsageResult::Response { usage: Some(usage), provider_response_id: Some(id) , ..})
                    if id == &format!("gen-creation-{input}") && usage.input_tokens == input && usage.output_tokens == output)));
        }

        assert_eq!(
            result.usage,
            UsageCounters::Known(InferenceUsage {
                image_tokens: None,
                audio_tokens: None,
                total_tokens: None,
                provider_reported_cost: None,
                cache_write_tokens: None,
                web_search_requests: None,
                cached_input_tokens: None,
                reasoning_tokens: None,
                input_tokens: 27,
                output_tokens: 9,
            })
        );
        let proposal = result.proposal.as_ref().expect("proposal");
        assert!(matches!(
            &proposal.draft,
            CreationDraft::Persona { name, description, .. }
                if name.as_deref() == Some("Navigator")
                    && description.as_deref() == Some("Maps careful routes.")
        ));
        {
            let requests = inference.requests.lock().expect("requests");
            assert_eq!(requests.len(), 3);
            let tools = requests[0].tools.as_ref().expect("tools");
            let runtime_text = crate::generation::runtime_text::RuntimeText::from_seed(
                crate::BuiltInPromptId::CreationRuntime,
            );
            let definition_description = runtime_text
                .render_with("creation_write_definition_tool", [])
                .expect("definition");
            let generate_description = runtime_text
                .render_with("creation_generate_image_tool", [])
                .expect("generate image");
            let edit_description = runtime_text
                .render_with("creation_edit_avatar_image_tool", [])
                .expect("edit avatar");
            let uploaded_description = runtime_text
                .render_with("creation_use_uploaded_image_tool", [])
                .expect("use image");
            assert_eq!(
                tools
                    .definitions
                    .iter()
                    .map(|definition| (definition.name.as_str(), definition.description.as_deref()))
                    .collect::<Vec<_>>(),
                [
                    ("write_definition", Some(definition_description.as_str())),
                    ("set_name", Some("Set the character/persona/lorebook name.")),
                    ("generate_image", Some(generate_description.as_str())),
                    ("edit_avatar_image", Some(edit_description.as_str())),
                    ("use_uploaded_image", Some(uploaded_description.as_str())),
                    (
                        "show_preview",
                        Some("Render a preview of the current draft to the user.")
                    ),
                    (
                        "request_confirmation",
                        Some("Ask the user to confirm saving the draft.")
                    ),
                ]
            );
            let preview = tools
                .definitions
                .iter()
                .find(|tool| tool.name == "show_preview")
                .expect("preview tool");
            assert_eq!(
                preview.parameters["properties"]["message"]["description"],
                serde_json::json!("Optional remark shown alongside the preview.")
            );
            assert!(
                requests[1]
                    .context
                    .messages
                    .iter()
                    .flat_map(|message| &message.parts)
                    .any(|part| matches!(part, ProviderContextPart::ToolResult(_)))
            );
        }

        let settlement = CreationAttemptSuccessSettlement {
            owner: CreationAttemptOwner {
                workflow_id: result.attempt.workflow_id,
                turn_id: result.attempt.turn_id,
            },
            attempt_id: result.attempt.id,
            expected_attempt_revision: Revision::new(
                result
                    .attempt
                    .revision
                    .get()
                    .checked_sub(1)
                    .expect("pre-settlement revision"),
            ),
            expected_workflow_revision: Revision::INITIAL,
            proposal: result.proposal.clone(),
            now: result.attempt.finished_at.expect("finished"),
        };
        let settlement_replay = database
            .settle_creation_attempt_success(settlement.clone())
            .expect("exact atomic settlement replay");
        assert_eq!(settlement_replay.attempt, result.attempt);
        assert_eq!(settlement_replay.workflow, result.workflow);
        assert_eq!(settlement_replay.proposal, result.proposal);
        let mut changed_settlement = settlement;
        changed_settlement.expected_workflow_revision = result.workflow.revision;
        assert_eq!(
            database.settle_creation_attempt_success(changed_settlement),
            Err(CreationRepositoryError::Conflict)
        );

        let replay = CreationContinuationCoordinator::new(&database, &inference)
            .run(
                attempt_id,
                profile.clone(),
                &handle,
                None,
                TimestampMillis::new(20),
            )
            .await
            .expect("exact completed replay");
        assert_eq!(replay.proposal, result.proposal);
        assert_eq!(replay.rounds, result.rounds);
        assert_eq!(
            database
                .job_usage(handle.id())
                .expect("replayed dispatches"),
            evidence
        );
        assert_eq!(inference.requests.lock().expect("requests").len(), 3);

        let next_turn = database
            .record_user_turn(NewCreationTurn {
                id: CreationTurnId::new(),
                workflow_id: result.attempt.workflow_id,
                base_proposal_id: result.workflow.current_proposal_id,
                user_message: "Make it warmer".into(),
                now: TimestampMillis::new(30),
            })
            .expect("next turn");
        let dialogue = database
            .list_creation_dialogue(result.attempt.workflow_id, next_turn.id)
            .expect("dialogue");
        assert_eq!(dialogue.len(), 1);
        assert_eq!(dialogue[0].turn_id, result.attempt.turn_id);
        assert_eq!(dialogue[0].user_message, "Create a patient navigator");
        assert_eq!(
            dialogue[0].assistant_parts,
            result
                .rounds
                .iter()
                .flat_map(|round| round.parts.clone())
                .collect::<Vec<_>>()
        );
        assert!(
            database
                .list_creation_dialogue(result.attempt.workflow_id, result.attempt.turn_id)
                .expect("first turn dialogue")
                .is_empty()
        );
    }

    #[test]
    fn turn_and_first_attempt_admit_atomically_and_replay_exactly() {
        let database = with_built_ins(Database::open_in_memory().expect("database"));
        let workflow_id = CreationWorkflowId::new();
        let base_proposal_id = CreationProposalId::new();
        let workflow = database
            .create_workflow(NewCreationWorkflow {
                id: workflow_id,
                initial_proposal_id: base_proposal_id,
                target: CreationTarget::NewPersona,
                initial_draft: CreationDraft::Persona {
                    name: None,
                    description: None,
                    avatar: None,
                },
                now: TimestampMillis::new(1),
            })
            .expect("workflow");
        let handle = job_handle(&database);
        let request = CreationTurnDispatchRequest {
            workflow_id,
            expected_workflow_revision: workflow.revision,
            base_proposal_id,
            turn_id: CreationTurnId::new(),
            attempt_id: GenerationAttemptId::new(),
            planned_proposal_id: CreationProposalId::new(),
            user_message: "Create a navigator".into(),
            profile: profile(),
            now: TimestampMillis::new(2),
        };
        let admitted = admit_creation_turn_dispatch(&database, request.clone(), &handle)
            .expect("atomic admission");
        assert_eq!(
            admit_creation_turn_dispatch(&database, request.clone(), &handle)
                .expect("exact replay"),
            admitted
        );
        let mut changed = request.clone();
        changed.user_message = "Changed retry".into();
        assert!(matches!(
            admit_creation_turn_dispatch(&database, changed, &handle),
            Err(CreationContinuationError::Repository(
                CreationRepositoryError::Conflict
            ))
        ));
        let mut changed_revision = request.clone();
        changed_revision.expected_workflow_revision = Revision::new(
            request
                .expected_workflow_revision
                .get()
                .checked_add(1)
                .expect("revision"),
        );
        assert!(matches!(
            admit_creation_turn_dispatch(&database, changed_revision, &handle),
            Err(CreationContinuationError::Repository(
                CreationRepositoryError::Conflict
            ))
        ));

        let rolled_back_turn_id = CreationTurnId::new();
        let mut reused_job = request;
        reused_job.turn_id = rolled_back_turn_id;
        reused_job.attempt_id = GenerationAttemptId::new();
        reused_job.planned_proposal_id = CreationProposalId::new();
        assert!(matches!(
            admit_creation_turn_dispatch(&database, reused_job, &handle),
            Err(CreationContinuationError::Repository(
                CreationRepositoryError::Conflict
            ))
        ));
        assert_eq!(
            database.load_turn(rolled_back_turn_id),
            Err(CreationRepositoryError::NotFound)
        );
    }

    #[test]
    fn interrupted_attempt_recovers_into_an_empty_bound_child() {
        let database = with_built_ins(Database::open_in_memory().expect("database"));
        let workflow_id = CreationWorkflowId::new();
        let base_proposal_id = CreationProposalId::new();
        let workflow = database
            .create_workflow(NewCreationWorkflow {
                id: workflow_id,
                initial_proposal_id: base_proposal_id,
                target: CreationTarget::NewPersona,
                initial_draft: CreationDraft::Persona {
                    name: None,
                    description: None,
                    avatar: None,
                },
                now: TimestampMillis::new(1),
            })
            .expect("workflow");
        let parent_handle = JobHandle::new(JobId::new());
        let profile = profile();
        let admitted = admit_creation_turn_dispatch(
            &database,
            CreationTurnDispatchRequest {
                workflow_id,
                expected_workflow_revision: workflow.revision,
                base_proposal_id,
                turn_id: CreationTurnId::new(),
                attempt_id: GenerationAttemptId::new(),
                planned_proposal_id: CreationProposalId::new(),
                user_message: "Create a navigator".into(),
                profile: profile.clone(),
                now: TimestampMillis::new(2),
            },
            &parent_handle,
        )
        .expect("admission");
        let parent = database
            .transition_creation_attempt(
                admitted.attempt.id,
                admitted.attempt.revision,
                CreationAttemptStatus::Running,
                None,
                TimestampMillis::new(3),
            )
            .expect("running");
        let owner = CreationAttemptOwner {
            workflow_id,
            turn_id: admitted.turn.id,
        };
        database
            .admit_creation_inference_round(
                owner,
                parent.id,
                0,
                0,
                NewCreationInferenceRound {
                    ordinal: 0,
                    parts: Vec::new(),
                    provider_replay: None,
                    usage: Some(InferenceUsage {
                        image_tokens: None,
                        audio_tokens: None,
                        total_tokens: None,
                        provider_reported_cost: None,
                        cache_write_tokens: None,
                        web_search_requests: None,
                        cached_input_tokens: None,
                        reasoning_tokens: None,
                        input_tokens: 4,
                        output_tokens: 1,
                    }),
                    finish_reason: CreationRoundFinishReason::Stop,
                    provider_request_id: Some("partial-request".into()),
                    calls: vec![NewCreationToolCall {
                        id: lettuce_types::ToolExecutionId::new(),
                        definition_version: 1,
                        call: tool_call(
                            "set_name",
                            serde_json::json!({"name": "Navigator"}),
                            "partial-call",
                        ),
                    }],
                    admitted_at: TimestampMillis::new(4),
                },
            )
            .expect("partial round");
        let child_handle = JobHandle::new(JobId::new());
        let recovery_request = CreationRecoveryDispatchRequest {
            workflow_id,
            turn_id: admitted.turn.id,
            parent_attempt_id: parent.id,
            child_attempt_id: GenerationAttemptId::new(),
            planned_proposal_id: CreationProposalId::new(),
            profile,
            now: TimestampMillis::new(5),
        };
        assert!(matches!(
            recover_creation_dispatch(&database, recovery_request.clone(), &parent_handle),
            Err(CreationContinuationError::Repository(
                CreationRepositoryError::Conflict
            ))
        ));
        let mut changed_profile = recovery_request.clone();
        changed_profile.profile = self::profile();
        assert!(matches!(
            recover_creation_dispatch(&database, changed_profile, &child_handle),
            Err(CreationContinuationError::Repository(
                CreationRepositoryError::Conflict
            ))
        ));
        assert_eq!(
            database
                .load_creation_attempt(parent.id)
                .expect("parent remains running")
                .status,
            CreationAttemptStatus::Running
        );
        let recovered =
            recover_creation_dispatch(&database, recovery_request.clone(), &child_handle)
                .expect("recovery");
        assert_eq!(recovered.parent.status, CreationAttemptStatus::Interrupted);
        assert_eq!(recovered.child.status, CreationAttemptStatus::Created);
        assert_eq!(recovered.child.retry_parent_id, Some(parent.id));
        assert_eq!(
            database
                .list_creation_inference_rounds(owner, parent.id)
                .expect("parent rounds")
                .len(),
            1
        );
        assert!(
            database
                .list_creation_inference_rounds(owner, recovered.child.id)
                .expect("child rounds")
                .is_empty()
        );
        assert_eq!(
            recover_creation_dispatch(&database, recovery_request, &child_handle)
                .expect("exact recovery replay"),
            recovered
        );
    }

    #[test]
    fn concurrent_interrupted_recovery_converges_on_one_child() {
        let path = std::env::temp_dir().join(format!(
            "lettuce-creation-recovery-{}.db",
            GenerationAttemptId::new()
        ));
        let setup_database = with_built_ins(Database::open(&path).expect("setup database"));
        let parent_handle = JobHandle::new(JobId::new());
        let profile = profile();
        let parent_id = setup(&setup_database, &parent_handle, &profile);
        let parent = setup_database
            .load_creation_attempt(parent_id)
            .expect("parent");
        let parent = setup_database
            .transition_creation_attempt(
                parent.id,
                parent.revision,
                CreationAttemptStatus::Running,
                None,
                TimestampMillis::new(4),
            )
            .expect("running parent");
        drop(setup_database);

        let recovery = NewCreationAttemptRecovery {
            owner: CreationAttemptOwner {
                workflow_id: parent.workflow_id,
                turn_id: parent.turn_id,
            },
            parent_attempt_id: parent.id,
            child_attempt_id: GenerationAttemptId::new(),
            planned_proposal_id: CreationProposalId::new(),
            job_id: JobId::new(),
            profile_fingerprint: parent.profile_fingerprint,
            now: TimestampMillis::new(5),
        };
        let first = Database::open(&path).expect("first database");
        let second = Database::open(&path).expect("second database");
        let barrier = Arc::new(Barrier::new(2));
        let first_barrier = Arc::clone(&barrier);
        let first_recovery = recovery.clone();
        let first_thread = thread::spawn(move || {
            first_barrier.wait();
            first.recover_creation_attempt(first_recovery)
        });
        let second_barrier = Arc::clone(&barrier);
        let second_thread = thread::spawn(move || {
            second_barrier.wait();
            second.recover_creation_attempt(recovery)
        });
        let first_result = first_thread
            .join()
            .expect("first thread")
            .expect("first recovery");
        let second_result = second_thread
            .join()
            .expect("second thread")
            .expect("second recovery");
        assert_eq!(first_result, second_result);
        assert_eq!(
            first_result.parent.status,
            CreationAttemptStatus::Interrupted
        );
        assert_eq!(first_result.child.status, CreationAttemptStatus::Created);
        let _ = std::fs::remove_file(path);
    }

    /// A JSON fallback sends no tools, adds the protocol to the system prompt
    /// and reads calls from the reply text; a reply that does not parse ends
    /// the turn. The continuation assistant message carries only the visible
    /// reply.
    #[tokio::test]
    async fn json_fallback_reads_calls_from_the_reply_text_without_native_tools() {
        let database = with_built_ins(Database::open_in_memory().expect("database"));
        let handle = job_handle(&database);
        let profile = profile();
        let attempt_id = setup(&database, &handle, &profile);
        let inference = ScriptedInference {
            outcomes: Mutex::new(VecDeque::from([
                Ok(outcome(
                    vec![
                        MessagePart::ReasoningSummary {
                            text: "private plan".into(),
                        },
                        MessagePart::Text {
                            text: "{\"calls\":[{\"name\":\"set_name\",\"arguments\":{\"name\":\"Ada\"}},\
                                   {\"name\":\"reply\",\"arguments\":{\"message\":\"Named her Ada.\"}}]}"
                                .into(),
                        },
                    ],
                    Vec::new(),
                    5,
                    2,
                )),
                Ok(outcome(
                    vec![MessagePart::Text {
                        text: "All set!".into(),
                    }],
                    Vec::new(),
                    6,
                    2,
                )),
            ])),
            requests: Mutex::new(Vec::new()),
        };
        let result = CreationContinuationCoordinator::new(&database, &inference)
            .with_tool_fallback(lettuce_settings::CreationHelperToolFallback::Json)
            .run(
                attempt_id,
                profile.clone(),
                &handle,
                None,
                TimestampMillis::new(4),
            )
            .await
            .expect("fallback completion");
        let proposal = result.proposal.expect("fallback calls change the draft");
        assert!(matches!(
            proposal.draft,
            CreationDraft::Persona { name: Some(ref name), .. } if name == "Ada"
        ));
        assert!(result.visible_parts.contains(&MessagePart::Text {
            text: "Named her Ada.".into()
        }));
        assert!(result.visible_parts.contains(&MessagePart::Text {
            text: "All set!".into()
        }));
        let requests = inference.requests.lock().expect("requests");
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            assert!(request.tools.is_none());
            assert_eq!(request.profile.tool_policy, ToolPolicy::Disabled);
        }
        let texts = |request: &InferenceRequest| {
            request
                .context
                .messages
                .iter()
                .flat_map(|message| &message.parts)
                .filter_map(|part| match part {
                    ProviderContextPart::Text { text } => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let protocol = texts(&requests[0])
            .into_iter()
            .find(|text| text.starts_with("Your model does not support native tool calling"))
            .expect("fallback protocol message");
        assert!(protocol.contains(
            "Available tools (call each by its exact name):\n  write_definition \u{2014} "
        ));
        assert!(protocol.contains(
            "  set_name \u{2014} Set the character/persona/lorebook name.\n    args: name"
        ));
        assert!(
            texts(&requests[1])
                .iter()
                .all(|text| !text.contains("private plan"))
        );
        assert!(texts(&requests[1]).contains(&"Named her Ada.".to_owned()));
    }

    #[tokio::test]
    async fn text_only_completion_succeeds_without_fabricating_a_proposal() {
        let database = with_built_ins(Database::open_in_memory().expect("database"));
        let handle = job_handle(&database);
        let profile = profile();
        let attempt_id = setup(&database, &handle, &profile);
        let inference = ScriptedInference {
            outcomes: Mutex::new(VecDeque::from([Ok(outcome(
                vec![MessagePart::Text {
                    text: "What setting should this persona inhabit?".into(),
                }],
                Vec::new(),
                5,
                2,
            ))])),
            requests: Mutex::new(Vec::new()),
        };
        let result = CreationContinuationCoordinator::new(&database, &inference)
            .run(
                attempt_id,
                profile.clone(),
                &handle,
                None,
                TimestampMillis::new(4),
            )
            .await
            .expect("text completion");
        assert!(result.proposal.is_none());
        assert_eq!(result.workflow.stage, CreationStage::Drafting);
        assert_eq!(result.visible_parts.len(), 1);
        assert_eq!(result.attempt.status, CreationAttemptStatus::Succeeded);
    }

    #[tokio::test]
    async fn cancellation_settles_the_attempt_before_provider_dispatch() {
        let database = with_built_ins(Database::open_in_memory().expect("database"));
        let handle = job_handle(&database);
        let profile = profile();
        let attempt_id = setup(&database, &handle, &profile);
        let inference = ScriptedInference {
            outcomes: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
        };
        handle.request_cancel();
        assert!(matches!(
            CreationContinuationCoordinator::new(&database, &inference)
                .run(
                    attempt_id,
                    profile.clone(),
                    &handle,
                    None,
                    TimestampMillis::new(4),
                )
                .await,
            Err(CreationContinuationError::Cancelled)
        ));
        assert_eq!(
            database
                .load_creation_attempt(attempt_id)
                .expect("attempt")
                .status,
            CreationAttemptStatus::Cancelled
        );
        assert!(inference.requests.lock().expect("requests").is_empty());
    }

    #[tokio::test]
    async fn provider_unavailability_fails_the_attempt_without_a_round() {
        let database = with_built_ins(Database::open_in_memory().expect("database"));
        let handle = job_handle(&database);
        let profile = profile();
        let attempt_id = setup(&database, &handle, &profile);
        let inference = ScriptedInference {
            outcomes: Mutex::new(VecDeque::from([Err(PortError::Unavailable)])),
            requests: Mutex::new(Vec::new()),
        };
        assert!(matches!(
            CreationContinuationCoordinator::new(&database, &inference)
                .run(
                    attempt_id,
                    profile.clone(),
                    &handle,
                    None,
                    TimestampMillis::new(4),
                )
                .await,
            Err(CreationContinuationError::Inference(PortError::Unavailable))
        ));
        let attempt = database.load_creation_attempt(attempt_id).expect("attempt");
        assert_eq!(attempt.status, CreationAttemptStatus::Failed);
        let evidence = database.job_usage(handle.id()).expect("failed dispatch");
        assert_eq!(evidence.len(), 1);
        assert!(
            matches!(&evidence[0].result, Some(lettuce_usage::JobInferenceUsageResult::Failure { cancelled: false, snapshot }) if snapshot.operation_kind.as_deref() == Some("ai_creator") && snapshot.finish_reason.as_deref() == Some("error") && snapshot.error_message.as_deref() == Some("conversation dependency is unavailable"))
        );

        assert_eq!(
            attempt.failure,
            Some(CreationAttemptFailureCode::ProviderUnavailable)
        );
        assert!(
            database
                .list_creation_inference_rounds(
                    CreationAttemptOwner {
                        workflow_id: attempt.workflow_id,
                        turn_id: attempt.turn_id,
                    },
                    attempt.id,
                )
                .expect("rounds")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn rejected_and_cancelled_responses_keep_usage_without_checkpointing() {
        for finish in [FinishReason::Error, FinishReason::Cancelled] {
            let database = with_built_ins(Database::open_in_memory().expect("database"));
            let handle = job_handle(&database);
            let profile = profile();
            let attempt_id = setup(&database, &handle, &profile);
            let mut response = outcome(
                vec![MessagePart::Text {
                    text: "partial".into(),
                }],
                Vec::new(),
                9,
                2,
            );
            response.finish_reason = finish;
            let expected = lettuce_usage::JobInferenceUsageResult::Response {
                snapshot: Some(Box::new(lettuce_conversations::UsageRecordSnapshot {
                    operation_kind: Some("ai_creator".into()),
                    model_name: Some(profile.chat_profile.model_display_name.clone()),
                    provider_kind: Some(profile.chat_profile.provider_kind.clone()),
                    provider_label: profile.chat_profile.provider_label.clone(),
                    finish_reason: Some("stop".into()),
                    provider_response_id: response.provider_response_id.clone(),
                    ..Default::default()
                })),
                usage: response.usage.clone(),
                provider_response_id: response.provider_response_id.clone(),
            };
            let inference = ScriptedInference {
                outcomes: Mutex::new(VecDeque::from([Ok(response)])),
                requests: Mutex::new(Vec::new()),
            };
            let result = CreationContinuationCoordinator::new(&database, &inference)
                .run(attempt_id, profile, &handle, None, TimestampMillis::new(4))
                .await;
            if finish == FinishReason::Cancelled {
                assert!(matches!(result, Err(CreationContinuationError::Cancelled)));
            } else {
                assert!(matches!(
                    result,
                    Err(CreationContinuationError::ProviderFailed)
                ));
            }
            let evidence = database.job_usage(handle.id()).expect("response evidence");
            assert_eq!(evidence.len(), 1);
            assert_eq!(evidence[0].result, Some(expected));
            let attempt = database.load_creation_attempt(attempt_id).expect("attempt");
            assert!(
                database
                    .list_creation_inference_rounds(
                        CreationAttemptOwner {
                            workflow_id: attempt.workflow_id,
                            turn_id: attempt.turn_id,
                        },
                        attempt_id
                    )
                    .expect("rounds")
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn missing_durable_job_stops_dispatch_without_provider_failure() {
        let database = with_built_ins(Database::open_in_memory().expect("database"));
        let handle = JobHandle::new(JobId::new());
        let profile = profile();
        let attempt_id = setup(&database, &handle, &profile);
        let inference = ScriptedInference {
            outcomes: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
        };
        assert!(matches!(
            CreationContinuationCoordinator::new(&database, &inference)
                .run(attempt_id, profile, &handle, None, TimestampMillis::new(4))
                .await,
            Err(CreationContinuationError::Repository(
                CreationRepositoryError::Storage { .. }
            ))
        ));
        assert!(inference.requests.lock().expect("requests").is_empty());
        let attempt = database.load_creation_attempt(attempt_id).expect("attempt");
        assert_eq!(attempt.status, CreationAttemptStatus::Running);
        assert!(attempt.failure.is_none());
        assert!(
            database
                .job_usage(handle.id())
                .expect("no dispatch")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn dispatch_rejects_the_wrong_job_or_resolved_profile_before_starting() {
        let database = with_built_ins(Database::open_in_memory().expect("database"));
        let handle = job_handle(&database);
        let profile = profile();
        let attempt_id = setup(&database, &handle, &profile);
        let inference = ScriptedInference {
            outcomes: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
        };
        assert!(matches!(
            CreationContinuationCoordinator::new(&database, &inference)
                .run(
                    attempt_id,
                    profile.clone(),
                    &JobHandle::new(JobId::new()),
                    None,
                    TimestampMillis::new(4),
                )
                .await,
            Err(CreationContinuationError::InvalidJobOwnership { .. })
        ));
        assert!(matches!(
            CreationContinuationCoordinator::new(&database, &inference)
                .run(
                    attempt_id,
                    self::profile(),
                    &handle,
                    None,
                    TimestampMillis::new(4),
                )
                .await,
            Err(CreationContinuationError::InvalidProfile { .. })
        ));
        assert_eq!(
            database
                .load_creation_attempt(attempt_id)
                .expect("attempt")
                .status,
            CreationAttemptStatus::Created
        );
        assert!(inference.requests.lock().expect("requests").is_empty());
    }

    #[tokio::test]
    async fn eight_tool_rounds_settle_with_the_accumulated_proposal() {
        let database = with_built_ins(Database::open_in_memory().expect("database"));
        let handle = job_handle(&database);
        let profile = profile();
        let attempt_id = setup(&database, &handle, &profile);
        let outcomes = (0..MAX_CREATION_INFERENCE_ROUNDS)
            .map(|ordinal| {
                Ok(outcome(
                    Vec::new(),
                    vec![tool_call(
                        "set_name",
                        serde_json::json!({"name": format!("Navigator {ordinal}")}),
                        &format!("call-{ordinal}"),
                    )],
                    1,
                    1,
                ))
            })
            .collect();
        let inference = ScriptedInference {
            outcomes: Mutex::new(outcomes),
            requests: Mutex::new(Vec::new()),
        };
        let result = CreationContinuationCoordinator::new(&database, &inference)
            .run(
                attempt_id,
                profile.clone(),
                &handle,
                None,
                TimestampMillis::new(4),
            )
            .await
            .expect("legacy keeps the draft at the iteration limit");
        assert!(matches!(
            result.proposal.as_ref().map(|proposal| &proposal.draft),
            Some(CreationDraft::Persona { name, .. }) if name.as_deref() == Some("Navigator 7")
        ));
        let attempt = database.load_creation_attempt(attempt_id).expect("attempt");
        assert_eq!(attempt.status, CreationAttemptStatus::Succeeded);
        assert_eq!(attempt.failure, None);
        assert_eq!(
            database
                .list_creation_inference_rounds(
                    CreationAttemptOwner {
                        workflow_id: attempt.workflow_id,
                        turn_id: attempt.turn_id,
                    },
                    attempt.id,
                )
                .expect("rounds")
                .len(),
            usize::from(MAX_CREATION_INFERENCE_ROUNDS)
        );
        assert_eq!(
            inference.requests.lock().expect("requests").len(),
            usize::from(MAX_CREATION_INFERENCE_ROUNDS)
        );
    }

    #[tokio::test]
    async fn the_attempt_call_cap_settles_the_accumulated_proposal() {
        let database = with_built_ins(Database::open_in_memory().expect("database"));
        let handle = job_handle(&database);
        let profile = profile();
        let attempt_id = setup(&database, &handle, &profile);
        let per_round = lettuce_creation::MAX_CREATION_OPERATIONS / 4 + 1;
        let last_round = lettuce_creation::MAX_CREATION_OPERATIONS - 3 * per_round;
        let outcomes = (0..4)
            .map(|round| {
                Ok(outcome(
                    Vec::new(),
                    (0..per_round)
                        .map(|index| {
                            tool_call(
                                "set_name",
                                serde_json::json!({"name": format!("Navigator {round}-{index}")}),
                                &format!("call-{round}-{index}"),
                            )
                        })
                        .collect(),
                    1,
                    1,
                ))
            })
            .collect();
        let inference = ScriptedInference {
            outcomes: Mutex::new(outcomes),
            requests: Mutex::new(Vec::new()),
        };
        let result = CreationContinuationCoordinator::new(&database, &inference)
            .run(
                attempt_id,
                profile.clone(),
                &handle,
                None,
                TimestampMillis::new(4),
            )
            .await
            .expect("settled at the call cap");
        assert_eq!(result.attempt.status, CreationAttemptStatus::Succeeded);
        assert_eq!(result.rounds.len(), 4);
        assert_eq!(
            result
                .rounds
                .iter()
                .map(|round| round.calls.len())
                .collect::<Vec<_>>(),
            [per_round, per_round, per_round, last_round]
        );
        assert!(matches!(
            result.proposal.as_ref().map(|proposal| &proposal.draft),
            Some(CreationDraft::Persona { name, .. }) if name.as_deref() == Some(format!("Navigator 3-{}", last_round - 1).as_str())
        ));
    }

    #[tokio::test]
    async fn confirmation_stays_editable_until_apply_closes_the_workflow() {
        use lettuce_creation::{ConfirmedPersonaApply, CreationApplyRepository};
        let database = with_built_ins(Database::open_in_memory().expect("database"));
        let profile = profile();
        let first_handle = job_handle(&database);
        let attempt_id = setup(&database, &first_handle, &profile);
        let run = |outcomes: Vec<Result<InferenceOutcome, PortError>>, attempt_id, handle, now| {
            let inference = ScriptedInference {
                outcomes: Mutex::new(outcomes.into_iter().collect()),
                requests: Mutex::new(Vec::new()),
            };
            let database = &database;
            let profile = profile.clone();
            async move {
                let result = CreationContinuationCoordinator::new(database, &inference)
                    .run(
                        attempt_id,
                        profile,
                        &handle,
                        None,
                        TimestampMillis::new(now),
                    )
                    .await
                    .expect("continuation");
                (result, inference.requests.into_inner().expect("requests"))
            }
        };
        let (first, requests) = run(
            vec![
                Ok(outcome(
                    Vec::new(),
                    vec![
                        tool_call("set_name", serde_json::json!({"name": "Navigator"}), "a"),
                        tool_call(
                            "write_definition",
                            serde_json::json!({"definition": "Charts careful routes."}),
                            "a2",
                        ),
                        tool_call("show_preview", serde_json::json!({}), "b"),
                        tool_call("request_confirmation", serde_json::json!({}), "c"),
                        tool_call("unsupported_tool", serde_json::json!({}), "d"),
                    ],
                    1,
                    1,
                )),
                Ok(outcome(
                    vec![MessagePart::Text {
                        text: "Ready to save?".into(),
                    }],
                    Vec::new(),
                    1,
                    1,
                )),
            ],
            attempt_id,
            first_handle,
            4,
        )
        .await;
        assert_eq!(first.workflow.stage, CreationStage::AwaitingConfirmation);
        assert!(
            requests[1]
                .context
                .messages
                .iter()
                .flat_map(|message| &message.parts)
                .any(
                    |part| matches!(part, ProviderContextPart::ToolResult(result)
                if result.name == "unsupported_tool"
                    && result.output.value["error"] == "unknown tool: unsupported_tool")
                )
        );

        let admit = |workflow: &CreationWorkflow, handle: &JobHandle, now| {
            admit_creation_turn_dispatch(
                &database,
                CreationTurnDispatchRequest {
                    workflow_id: workflow.id,
                    expected_workflow_revision: workflow.revision,
                    base_proposal_id: workflow.current_proposal_id,
                    turn_id: CreationTurnId::new(),
                    attempt_id: GenerationAttemptId::new(),
                    planned_proposal_id: CreationProposalId::new(),
                    user_message: "One more change".into(),
                    profile: profile.clone(),
                    now: TimestampMillis::new(now),
                },
                handle,
            )
        };
        let second_handle = job_handle(&database);
        let second_attempt = admit(&first.workflow, &second_handle, 10)
            .expect("turn while awaiting confirmation")
            .attempt
            .id;
        let (second, _) = run(
            vec![
                Ok(outcome(
                    Vec::new(),
                    vec![tool_call(
                        "set_name",
                        serde_json::json!({"name": "Warm Navigator"}),
                        "e",
                    )],
                    1,
                    1,
                )),
                Ok(outcome(
                    vec![MessagePart::Text {
                        text: "Done.".into(),
                    }],
                    Vec::new(),
                    1,
                    1,
                )),
            ],
            second_attempt,
            second_handle,
            11,
        )
        .await;
        assert_eq!(second.workflow.stage, CreationStage::Drafting);

        let third_handle = job_handle(&database);
        let third_attempt = admit(&second.workflow, &third_handle, 20)
            .expect("third turn")
            .attempt
            .id;
        let stale_handle = job_handle(&database);
        admit(&second.workflow, &stale_handle, 20).expect("concurrent turn on the same base");
        let (third, _) = run(
            vec![
                Ok(outcome(
                    Vec::new(),
                    vec![tool_call(
                        "request_confirmation",
                        serde_json::json!({}),
                        "f",
                    )],
                    1,
                    1,
                )),
                Ok(outcome(
                    vec![MessagePart::Text {
                        text: "Done.".into(),
                    }],
                    Vec::new(),
                    1,
                    1,
                )),
            ],
            third_attempt,
            third_handle,
            21,
        )
        .await;
        assert_eq!(third.workflow.stage, CreationStage::AwaitingConfirmation);

        let apply = |now| {
            database.apply_new_persona(ConfirmedPersonaApply {
                workflow_id: third.workflow.id,
                expected_workflow_revision: third.workflow.revision,
                proposal_id: third.workflow.current_proposal_id,
                destination_persona_id: lettuce_types::PersonaId::from_uuid(uuid::Uuid::from_u128(
                    7,
                )),
                now: TimestampMillis::new(now),
            })
        };
        let pending_handle = job_handle(&database);
        let pending = admit(&third.workflow, &pending_handle, 30)
            .expect("pending turn")
            .attempt;
        assert_eq!(apply(31), Err(CreationRepositoryError::Conflict));
        database
            .transition_creation_attempt(
                pending.id,
                pending.revision,
                CreationAttemptStatus::Cancelled,
                None,
                TimestampMillis::new(32),
            )
            .expect("cancel pending attempt");
        apply(33).expect("apply after the attempt settled");
        let closed_handle = job_handle(&database);
        assert!(matches!(
            admit(&third.workflow, &closed_handle, 40),
            Err(CreationContinuationError::Repository(
                CreationRepositoryError::Conflict
            ))
        ));
    }
}
