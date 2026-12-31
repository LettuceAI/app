use std::time::Duration;

use lettuce_conversations::{
    ArtifactError, AttachAttemptJob, BeginGeneration, CancelGeneration, ContextAttributions,
    ConversationManager, ConversationReader, ConversationRepository, ConversationRepositoryError,
    ConversationServiceError, FinalizationDraft, GenerationAttempt, GenerationAttemptStatus,
    GenerationCheckpointEnvelope, GenerationCheckpointEvent, GenerationFailureCode,
    GenerationFinalizationResult, GenerationTarget, GenerationTurn, GenerationTurnStatus,
    InferenceOutcome, InferencePort, InferenceRequest, InitialInferenceBinding,
    InitialInferenceRepository, MessageCandidate, MessagePart, ModelSelectionSnapshot,
    OperationKind, OperationToken, PortError, ProviderFailureKind, ProviderNeutralContext,
    ProviderReplayArtifactPort, ResolvedInferenceProfile, SettleCancellation,
    ToolExecutionRepository, ToolExecutionStatus, ToolExecutionTransition, UsageCounters,
    UsageOutcome, UsagePort, UsageRecord, UsageUnavailableReason, ValidationError,
    attempt_job_idempotency_key,
};
use lettuce_inference::{InferenceRuntime, InferenceRuntimeError};
use lettuce_jobs::{
    CancellationPolicy, CancellationReason, ChildLink, Claim, FiniteFraction, IdempotencyKey,
    JobError, JobErrorCode, JobKind, JobMutation, JobOutcome, JobPriority, JobSnapshot, JobSpec,
    JobState, JobStore, JobSubject, OutcomeRef, ProgressSnapshot, RecoveryPolicy,
    ResourceAvailability, ResourceClass, StageSnapshot, StoreError, SubjectKind, WorkerId,
    events::JobEvent,
    handle::{CancellationToken, JobHandle},
};
use lettuce_types::{
    AssetId, ContentHash, ConversationId, GenerationAttemptId, GenerationTurnId, JobId, RequestId,
    TimestampMillis, UsageEventId,
};
use lettuce_usage::{JobInferenceUsageResult, JobUsageLedger, UsageLedger, UsageLedgerError};

use lettuce_characters::{CharacterRepository, GroupRepository};
use lettuce_companions::{
    CompanionConversationFinalizer, CompanionStateRepository, CompanionTurnEffectRepository,
    GroupCompanionTurnWriter, PreparedCompanionReply,
};
use lettuce_settings::GlobalSettingsStore;

use crate::companion::companion_turn::{CompanionLogWrite, prepare_reply_log};
use crate::{
    CompanionEmotionEngine, ConversationInitialInferenceCoordinator,
    ConversationInitialInferenceError,
};

const STAGE_LABEL: &str = "conversation-generation";
/// A cancelled reply is logged for the companion only when its partial text is longer than this.
const MIN_PARTIAL_REPLY_LOG_CHARS: usize = 50;

fn companion_reply_is_logged(cancelled: bool, text: &str) -> bool {
    !cancelled || text.chars().count() > MIN_PARTIAL_REPLY_LOG_CHARS
}

#[cfg(test)]
mod partial_reply_tests {
    use super::companion_reply_is_logged;

    #[test]
    fn a_cancelled_reply_is_logged_only_above_fifty_characters() {
        assert!(companion_reply_is_logged(false, ""));
        assert!(!companion_reply_is_logged(true, &"a".repeat(50)));
        assert!(companion_reply_is_logged(true, &"a".repeat(51)));
        assert!(!companion_reply_is_logged(true, &"ä".repeat(50)));
    }
}
const UNRESOLVABLE_JOB_LEASE: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConversationGenerationOperation {
    AttachJob,
    StagePreparing,
    StageSelectingSpeaker,
    StageRunning,
    ResolveSpeaker,
    Prepare,
    Finalize,
    Fail,
    RequestCancellation,
    SettleCancellation,
    Interrupt,
    Recover,
}

impl ConversationGenerationOperation {
    const fn label(self) -> &'static str {
        match self {
            Self::AttachJob => "attach-job",
            Self::StagePreparing => "stage-preparing",
            Self::StageSelectingSpeaker => "stage-selecting-speaker",
            Self::StageRunning => "stage-running",
            Self::ResolveSpeaker => "resolve-speaker",
            Self::Prepare => "prepare",
            Self::Finalize => "finalize",
            Self::Fail => "fail",
            Self::RequestCancellation => "request-cancellation",
            Self::SettleCancellation => "settle-cancellation",
            Self::Interrupt => "interrupt",
            Self::Recover => "recover",
        }
    }
}

pub(crate) fn operation_token(
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    attempt_id: GenerationAttemptId,
    job_id: JobId,
    operation: ConversationGenerationOperation,
) -> OperationToken {
    let label = operation.label();
    let key = IdempotencyKey::new(format!("generation.{turn_id}.{attempt_id}.{label}"))
        .expect("generated generation operation key is valid");
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"lettuce-conversation-generation-operation-v1\0");
    for part in [
        conversation_id.to_string(),
        turn_id.to_string(),
        attempt_id.to_string(),
        job_id.to_string(),
        label.to_owned(),
    ] {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    OperationToken {
        key,
        request_digest: ContentHash::parse(hasher.finalize().to_hex().as_str())
            .expect("blake3 hex digest is a valid content hash"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenerationUsageEvidence {
    None,
    Dispatch(UsageEventId),
    Event(UsageEventId),
}

impl GenerationUsageEvidence {
    fn event(id: Option<UsageEventId>) -> Self {
        id.map_or(Self::None, Self::Event)
    }
}

#[derive(Debug, Clone)]
pub struct ConversationGenerationAdmission {
    pub job: JobSnapshot,
    pub attempt: GenerationAttempt,
    pub created: bool,
}

#[derive(Debug, Clone)]
pub struct ConversationGenerationClaimedWork {
    pub conversation_id: ConversationId,
    pub turn_id: GenerationTurnId,
    pub attempt_id: GenerationAttemptId,
    pub claim: Claim,
    pub handle: JobHandle,
    pub job: JobSnapshot,
}

#[derive(Debug, Clone, Copy)]
struct GenerationWorkTarget {
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    attempt_id: GenerationAttemptId,
    job_id: JobId,
    job_created_at: TimestampMillis,
    bound: bool,
}

impl ConversationGenerationClaimedWork {
    fn target(&self) -> GenerationWorkTarget {
        GenerationWorkTarget {
            conversation_id: self.conversation_id,
            turn_id: self.turn_id,
            attempt_id: self.attempt_id,
            job_id: self.handle.id(),
            job_created_at: self.job.created_at,
            bound: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConversationGenerationClaimContext {
    pub worker_id: WorkerId,
    pub cancellation: CancellationToken,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversationGenerationCancellationOutcome {
    Requested {
        job: JobSnapshot,
        live_execution_signalled: bool,
    },
    QueuedCancelled(JobSnapshot),
    AlreadyTerminal(JobSnapshot),
    NotFound,
}

#[derive(Debug, thiserror::Error)]
pub enum ConversationGenerationCancellationError {
    #[error("job storage failed: {0}")]
    Store(#[from] StoreError),
    #[error("conversation storage failed: {0}")]
    Conversation(#[from] ConversationRepositoryError),
    #[error("usage storage failed: {0}")]
    Usage(#[from] UsageLedgerError),
    #[error("inference runtime failed: {0}")]
    Runtime(#[from] InferenceRuntimeError),
    #[error("job is not a conversation generation")]
    WrongJobKind,
    #[error("job does not own a valid conversation generation attempt: {reason}")]
    InvalidWork { reason: &'static str },
}

impl<C: ConversationRepository + UsageLedger + ?Sized, J: JobStore + ?Sized>
    ConversationGenerationCancellationCoordinator<'_, C, J>
{
    pub fn cancel(
        &self,
        job_id: JobId,
        reason: CancellationReason,
        at: TimestampMillis,
    ) -> Result<ConversationGenerationCancellationOutcome, ConversationGenerationCancellationError>
    {
        let Some(job) = self.jobs.get(job_id)? else {
            return Ok(ConversationGenerationCancellationOutcome::NotFound);
        };
        if job.kind != JobKind::ConversationGeneration {
            return Err(ConversationGenerationCancellationError::WrongJobKind);
        }
        let events = self.jobs.events_since(job_id, None, 1)?;
        let Some(JobEvent::Created {
            input_ref: OutcomeRef::GenerationTurn(turn_id),
            ..
        }) = events.first().map(|event| &event.event)
        else {
            return Err(ConversationGenerationCancellationError::InvalidWork {
                reason: "job has no generation turn input",
            });
        };
        let turn = ConversationReader::get_turn(self.conversations, *turn_id)?;
        let attempt = turn
            .attempts
            .iter()
            .find(|attempt| attempt.job_id == Some(job_id))
            .cloned()
            .ok_or(ConversationGenerationCancellationError::InvalidWork {
                reason: "the turn has no attempt of this job",
            })?;
        if job.state.is_terminal() {
            return Ok(ConversationGenerationCancellationOutcome::AlreadyTerminal(
                job,
            ));
        }
        let at = at.max(job.updated_at);
        let requested = match self
            .jobs
            .append_and_transition(JobMutation::RequestCancellation {
                id: job_id,
                reason,
                at,
            }) {
            Ok(requested) => requested,
            Err(StoreError::AlreadyTerminal) => {
                let job = self.jobs.get(job_id)?.ok_or(
                    ConversationGenerationCancellationError::InvalidWork {
                        reason: "the terminal job is missing from the store",
                    },
                )?;
                return Ok(ConversationGenerationCancellationOutcome::AlreadyTerminal(
                    job,
                ));
            }
            Err(error) => return Err(error.into()),
        };
        let live_execution_signalled = self.runtime.request_cancel(job_id)?;
        if requested.claim.is_some() {
            return Ok(ConversationGenerationCancellationOutcome::Requested {
                job: requested,
                live_execution_signalled,
            });
        }
        self.settle_unclaimed_turn(&turn, &attempt, &requested, at)?;
        let job = self
            .jobs
            .append_and_transition(JobMutation::FinishQueuedCancellation {
                id: job_id,
                at: at.max(requested.updated_at),
            })?;
        Ok(ConversationGenerationCancellationOutcome::QueuedCancelled(
            job,
        ))
    }

    fn settle_unclaimed_turn(
        &self,
        turn: &GenerationTurn,
        attempt: &GenerationAttempt,
        job: &JobSnapshot,
        at: TimestampMillis,
    ) -> Result<(), ConversationGenerationCancellationError> {
        if is_terminal_attempt(attempt.status) {
            return Ok(());
        }
        let aggregate = ConversationReader::get(self.conversations, turn.conversation_id)?;
        let usage_event_id =
            match UsageLedger::get_for_attempt(self.conversations, turn.id, attempt.id)? {
                Some(event) => event.id,
                None => {
                    let provenance = turn.resolved_model.as_ref();
                    UsageLedger::record(
                        self.conversations,
                        UsageRecord {
                            snapshot: Some(super::terminal_usage_snapshot::terminal_snapshot(
                                turn,
                                &aggregate.conversation,
                                &[],
                                UsageOutcome::Cancelled,
                                Some(
                                    ConversationGenerationRunError::Cancelled {
                                        evidence: GenerationUsageEvidence::None,
                                    }
                                    .to_string(),
                                ),
                            )),
                            turn_id: turn.id,
                            attempt_id: attempt.id,
                            outcome: UsageOutcome::Cancelled,
                            usage: UsageCounters::Unavailable(
                                UsageUnavailableReason::CancelledBeforeResponse,
                            ),
                            model_profile_id: provenance.map(|model| model.source_id),
                            model_revision: provenance.map(|model| model.source_revision),
                            provider_account_id: provenance.map(|model| model.provider_account_id),
                            provider_account_revision: provenance
                                .map(|model| model.provider_account_revision),
                            recorded_at: job.created_at,
                        },
                    )?
                    .id
                }
            };
        let token = |operation| {
            operation_token(turn.conversation_id, turn.id, attempt.id, job.id, operation)
        };
        let (conversation_revision, turn_revision) =
            if turn.status == GenerationTurnStatus::CancellationRequested {
                (aggregate.conversation.revision, turn.revision)
            } else {
                let requested = self.conversations.request_cancellation(
                    &CancelGeneration {
                        conversation_id: turn.conversation_id,
                        turn_id: turn.id,
                        attempt_id: attempt.id,
                        expected_revision: aggregate.conversation.revision,
                        expected_turn_revision: turn.revision,
                        operation: token(ConversationGenerationOperation::RequestCancellation),
                    },
                    at,
                )?;
                let aggregate = ConversationReader::get(self.conversations, turn.conversation_id)?;
                (aggregate.conversation.revision, requested.value.revision)
            };
        self.conversations.settle_cancellation(
            &SettleCancellation {
                conversation_id: turn.conversation_id,
                turn_id: turn.id,
                attempt_id: attempt.id,
                expected_revision: conversation_revision,
                expected_turn_revision: turn_revision,
                operation: token(ConversationGenerationOperation::SettleCancellation),
                usage_event_id,
            },
            at,
        )?;
        Ok(())
    }
}

#[derive(Debug)]
pub struct ConversationGenerationCancellationCoordinator<'a, C: ?Sized, J: ?Sized> {
    conversations: &'a C,
    jobs: &'a J,
    runtime: &'a InferenceRuntime,
}

impl<'a, C: ?Sized, J: ?Sized> ConversationGenerationCancellationCoordinator<'a, C, J> {
    pub const fn new(conversations: &'a C, jobs: &'a J, runtime: &'a InferenceRuntime) -> Self {
        Self {
            conversations,
            jobs,
            runtime,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConversationGenerationInput {
    pub model: ModelSelectionSnapshot,
    pub attributions: ContextAttributions,
    pub profile: ResolvedInferenceProfile,
    pub context: ProviderNeutralContext,
    pub media_grants: Vec<AssetId>,
    pub stream_sink: Option<RequestId>,
    pub strip_time_stamps: bool,
    /// Set for direct chats, whose replies may carry a scene tag.
    pub reply_images: Option<crate::ReplyImageFacts>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationGenerationRunResult {
    pub turn: GenerationTurn,
    pub candidate: MessageCandidate,
    pub usage_event_id: UsageEventId,
    pub outcomes: Vec<InferenceOutcome>,
    pub replayed: bool,
    /// The scene image the reply asks for; none for a replayed turn.
    pub scene_image: Option<crate::SceneImageFollowUp>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationGenerationRestartSettlement {
    Cancelled,
    Failed,
    Interrupted,
    Unsettled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationGenerationTerminalFailure {
    Cancelled,
    Interrupted,
    Failed(GenerationFailureCode),
    Invalid,
}

#[derive(Debug, thiserror::Error)]
pub enum ConversationGenerationRunError {
    #[error("conversation generation claimed work is inconsistent: {reason}")]
    InvalidWork { reason: &'static str },
    #[error("conversation generation input is invalid: {reason}")]
    InvalidInput { reason: &'static str },
    #[error("conversation generation input preparation failed: {code:?}")]
    PreparationFailed { code: GenerationFailureCode },
    #[error("conversation generation was cancelled")]
    Cancelled { evidence: GenerationUsageEvidence },
    #[error("conversation generation dispatch is pending and requires attempt recovery")]
    Pending { evidence: GenerationUsageEvidence },
    #[error("conversation generation attempt already failed")]
    AlreadyFailed {
        code: GenerationFailureCode,
        evidence: GenerationUsageEvidence,
    },
    #[error("conversation generation provider failed: {error}")]
    Provider {
        error: PortError,
        evidence: GenerationUsageEvidence,
    },
    #[error("conversation generation usage settlement failed: {error}")]
    Usage {
        error: PortError,
        evidence: GenerationUsageEvidence,
    },
    #[error("conversation generation usage counters overflowed")]
    UsageOverflow,
    #[error("conversation generation repository failed: {0}")]
    Repository(#[from] ConversationRepositoryError),
    #[error("conversation generation persistence failed: {0}")]
    Conversation(#[from] ConversationServiceError),
    #[error("conversation generation replay cleanup failed: {0}")]
    Artifact(#[from] ArtifactError),
    #[error("conversation generation contract is invalid: {0}")]
    Validation(#[from] ValidationError),
    #[error("conversation generation reply media failed: {0}")]
    ReplyMedia(#[from] super::reply_media::ReplyMediaError),
}

impl ConversationGenerationRunError {
    /// What the usage record of a failed reply says: the provider's own
    /// message when it sent one.
    fn usage_message(&self) -> String {
        match self {
            Self::Provider {
                error: PortError::Provider(failure),
                ..
            } => match &failure.message {
                Some(message) => format!("{message} ({failure})"),
                None => self.to_string(),
            },
            _ => self.to_string(),
        }
    }

    #[must_use]
    pub fn evidence(&self) -> GenerationUsageEvidence {
        match self {
            Self::Cancelled { evidence }
            | Self::Pending { evidence }
            | Self::AlreadyFailed { evidence, .. }
            | Self::Provider { evidence, .. }
            | Self::Usage { evidence, .. } => *evidence,
            _ => GenerationUsageEvidence::None,
        }
    }

    #[must_use]
    pub fn terminal_failure(&self) -> Option<ConversationGenerationTerminalFailure> {
        use ConversationGenerationTerminalFailure as Terminal;
        match self {
            Self::InvalidWork { .. } | Self::InvalidInput { .. } | Self::Validation(_) => {
                Some(Terminal::Invalid)
            }
            Self::PreparationFailed { code } => Some(Terminal::Failed(*code)),
            Self::Cancelled { .. } => Some(Terminal::Cancelled),
            Self::Pending { .. } => Some(Terminal::Interrupted),
            Self::AlreadyFailed { code, .. } => Some(Terminal::Failed(*code)),
            Self::Provider { error, .. } => Some(provider_terminal(error)),
            Self::Usage { error, .. } => match error {
                PortError::Cancelled => Some(Terminal::Cancelled),
                PortError::Rejected => Some(Terminal::Invalid),
                _ => None,
            },
            Self::UsageOverflow => Some(Terminal::Failed(GenerationFailureCode::Internal)),
            Self::Repository(error) => repository_terminal(error),
            Self::Conversation(error) => service_terminal(error),
            Self::Artifact(_) => None,
            Self::ReplyMedia(super::reply_media::ReplyMediaError::NoStore) => {
                Some(Terminal::Failed(GenerationFailureCode::Internal))
            }
            Self::ReplyMedia(super::reply_media::ReplyMediaError::Store(_)) => None,
        }
    }
}

fn repository_terminal(
    error: &ConversationRepositoryError,
) -> Option<ConversationGenerationTerminalFailure> {
    match error {
        ConversationRepositoryError::StaleRevision { .. }
        | ConversationRepositoryError::Storage { .. }
        | ConversationRepositoryError::ArtifactReference(_) => None,
        ConversationRepositoryError::NotFound
        | ConversationRepositoryError::Conflict
        | ConversationRepositoryError::JobAlreadyAttached
        | ConversationRepositoryError::JobInUse
        | ConversationRepositoryError::Busy
        | ConversationRepositoryError::Dependency
        | ConversationRepositoryError::Invalid(_)
        | ConversationRepositoryError::Unsupported { .. } => {
            Some(ConversationGenerationTerminalFailure::Invalid)
        }
    }
}

fn service_terminal(
    error: &ConversationServiceError,
) -> Option<ConversationGenerationTerminalFailure> {
    match error {
        ConversationServiceError::Repository(error) => repository_terminal(error),
        ConversationServiceError::Invalid(_)
        | ConversationServiceError::Dependency
        | ConversationServiceError::Unsupported => {
            Some(ConversationGenerationTerminalFailure::Invalid)
        }
    }
}

fn provider_terminal(error: &PortError) -> ConversationGenerationTerminalFailure {
    use ConversationGenerationTerminalFailure as Terminal;
    match error {
        PortError::Cancelled => Terminal::Cancelled,
        PortError::Unavailable => Terminal::Failed(GenerationFailureCode::ProviderUnavailable),
        PortError::Provider(failure) if failure.kind == ProviderFailureKind::Unavailable => {
            Terminal::Failed(GenerationFailureCode::ProviderUnavailable)
        }
        PortError::Provider(_) | PortError::Rejected => {
            Terminal::Failed(GenerationFailureCode::ProviderRejected)
        }
        PortError::Empty => Terminal::Failed(GenerationFailureCode::EmptyOutput),
        PortError::InvalidResponse => Terminal::Failed(GenerationFailureCode::Internal),
    }
}

pub struct ConversationGenerationJobRunner<'a, R: ?Sized, I: ?Sized> {
    repository: &'a R,
    inference: &'a I,
    reply_media: Option<&'a dyn super::reply_media::ReplyMediaStore>,
    emotion: Option<&'a dyn CompanionEmotionEngine>,
}

impl<R: ?Sized, I: ?Sized> std::fmt::Debug for ConversationGenerationJobRunner<'_, R, I> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConversationGenerationJobRunner")
            .finish_non_exhaustive()
    }
}

impl<'a, R: ?Sized, I: ?Sized> ConversationGenerationJobRunner<'a, R, I> {
    #[must_use]
    pub const fn new(repository: &'a R, inference: &'a I) -> Self {
        Self {
            repository,
            inference,
            reply_media: None,
            emotion: None,
        }
    }

    /// Stores the images a model returns with its reply.
    #[must_use]
    pub const fn with_reply_media(
        mut self,
        reply_media: Option<&'a dyn super::reply_media::ReplyMediaStore>,
    ) -> Self {
        self.reply_media = reply_media;
        self
    }

    /// The engine that classifies the companion's own reply so its effect is
    /// committed with the reply. Without it a reply commits with no companion
    /// effect (the plain finalize path).
    #[must_use]
    pub const fn with_emotion(mut self, emotion: Option<&'a dyn CompanionEmotionEngine>) -> Self {
        self.emotion = emotion;
        self
    }
}

impl<
    R: ConversationRepository
        + InitialInferenceRepository
        + ProviderReplayArtifactPort
        + JobUsageLedger
        + UsagePort
        + CompanionConversationFinalizer
        + lettuce_companions::CompanionEffectForgetter
        + GroupCompanionTurnWriter
        + CompanionStateRepository
        + CompanionTurnEffectRepository
        + CharacterRepository
        + GroupRepository
        + lettuce_characters::PersonaRepository
        + GlobalSettingsStore
        + ?Sized,
    I: InferencePort + ?Sized,
> ConversationGenerationJobRunner<'_, R, I>
{
    pub(crate) fn replay_terminal(
        &self,
        work: &ConversationGenerationClaimedWork,
    ) -> Result<Option<ConversationGenerationRunResult>, ConversationGenerationRunError> {
        let job_id = work.handle.id();
        if work.claim.claim.job_id != job_id || work.job.id != job_id {
            return Err(ConversationGenerationRunError::InvalidWork {
                reason: "claim or job id differs from the handle job",
            });
        }
        let turn = self.repository.get_turn(work.turn_id)?;
        let attempt = attempt_of(&turn, work.attempt_id)?;
        if turn.conversation_id != work.conversation_id || attempt.job_id != Some(job_id) {
            return Err(ConversationGenerationRunError::InvalidWork {
                reason: "turn belongs to another conversation or the attempt belongs to another job",
            });
        }
        match attempt.status {
            GenerationAttemptStatus::Succeeded => self.replay_succeeded(turn, attempt).map(Some),
            GenerationAttemptStatus::Failed => Err(ConversationGenerationRunError::AlreadyFailed {
                code: attempt.failure.unwrap_or(GenerationFailureCode::Internal),
                evidence: GenerationUsageEvidence::event(attempt.usage_event_id),
            }),
            GenerationAttemptStatus::Cancelled => Err(ConversationGenerationRunError::Cancelled {
                evidence: GenerationUsageEvidence::event(attempt.usage_event_id),
            }),
            GenerationAttemptStatus::Interrupted => Err(ConversationGenerationRunError::Pending {
                evidence: GenerationUsageEvidence::event(attempt.usage_event_id),
            }),
            GenerationAttemptStatus::Created
            | GenerationAttemptStatus::Preparing
            | GenerationAttemptStatus::Running => Ok(None),
        }
    }

    pub(crate) fn replay_succeeded_attempt(
        &self,
        conversation_id: ConversationId,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        job_id: JobId,
    ) -> Result<ConversationGenerationRunResult, ConversationGenerationRunError> {
        let turn = self.repository.get_turn(turn_id)?;
        let attempt = attempt_of(&turn, attempt_id)?;
        if turn.conversation_id != conversation_id
            || attempt.job_id != Some(job_id)
            || attempt.status != GenerationAttemptStatus::Succeeded
        {
            return Err(ConversationGenerationRunError::InvalidWork {
                reason: "turn conversation, attempt job or attempt status does not allow a replay",
            });
        }
        self.replay_succeeded(turn, attempt)
    }

    pub async fn run(
        &self,
        work: &ConversationGenerationClaimedWork,
        input: ConversationGenerationInput,
        now: TimestampMillis,
    ) -> Result<ConversationGenerationRunResult, ConversationGenerationRunError> {
        let job_id = work.handle.id();
        if work.claim.claim.job_id != job_id || work.job.id != job_id {
            return Err(ConversationGenerationRunError::InvalidWork {
                reason: "claim or job id differs from the handle job",
            });
        }
        let conversation_id = work.conversation_id;
        let mut turn = self.repository.get_turn(work.turn_id)?;
        let attempt = attempt_of(&turn, work.attempt_id)?;
        if turn.conversation_id != conversation_id || attempt.job_id != Some(job_id) {
            return Err(ConversationGenerationRunError::InvalidWork {
                reason: "turn belongs to another conversation or the attempt belongs to another job",
            });
        }
        match attempt.status {
            GenerationAttemptStatus::Succeeded => return self.replay_succeeded(turn, attempt),
            GenerationAttemptStatus::Failed => {
                return Err(ConversationGenerationRunError::AlreadyFailed {
                    code: attempt.failure.unwrap_or(GenerationFailureCode::Internal),
                    evidence: GenerationUsageEvidence::event(attempt.usage_event_id),
                });
            }
            GenerationAttemptStatus::Cancelled => {
                return Err(ConversationGenerationRunError::Cancelled {
                    evidence: GenerationUsageEvidence::event(attempt.usage_event_id),
                });
            }
            GenerationAttemptStatus::Interrupted => {
                return Err(ConversationGenerationRunError::Pending {
                    evidence: GenerationUsageEvidence::event(attempt.usage_event_id),
                });
            }
            GenerationAttemptStatus::Created
            | GenerationAttemptStatus::Preparing
            | GenerationAttemptStatus::Running => {}
        }
        if work.handle.cancellation_token().is_cancelled() {
            return Err(ConversationGenerationRunError::Cancelled {
                evidence: GenerationUsageEvidence::None,
            });
        }
        let token = |operation| {
            operation_token(
                conversation_id,
                work.turn_id,
                work.attempt_id,
                job_id,
                operation,
            )
        };
        let recorded = turn.resolved_model.as_ref() == Some(&input.model)
            && turn.prompt == input.attributions.prompt
            && turn.lorebooks == input.attributions.lorebooks
            && turn.memory == input.attributions.memory;
        if matches!(
            turn.status,
            GenerationTurnStatus::ContextPrepared | GenerationTurnStatus::Running
        ) && turn.resolved_model.is_some()
            && !recorded
        {
            return Err(ConversationGenerationRunError::Pending {
                evidence: GenerationUsageEvidence::None,
            });
        }
        if turn.status == GenerationTurnStatus::Recovering
            && turn.resolved_model.is_some()
            && recorded
        {
            turn = self.stage(
                &turn,
                work,
                GenerationTurnStatus::Running,
                &token(ConversationGenerationOperation::StageRunning),
                now,
            )?;
        }
        if matches!(
            turn.status,
            GenerationTurnStatus::Created | GenerationTurnStatus::Recovering
        ) {
            turn = self.stage(
                &turn,
                work,
                GenerationTurnStatus::Preparing,
                &token(ConversationGenerationOperation::StagePreparing),
                now,
            )?;
        }
        if matches!(
            turn.status,
            GenerationTurnStatus::Preparing | GenerationTurnStatus::SelectingSpeaker
        ) {
            let aggregate = ConversationReader::get(self.repository, conversation_id)?;
            turn = self
                .repository
                .prepare_generation(
                    &lettuce_conversations::PrepareGeneration {
                        conversation_id,
                        turn_id: work.turn_id,
                        attempt_id: work.attempt_id,
                        job_id,
                        expected_revision: aggregate.conversation.revision,
                        expected_turn_revision: turn.revision,
                        operation: token(ConversationGenerationOperation::Prepare),
                        model: input.model.clone(),
                        attributions: input.attributions.clone(),
                    },
                    now,
                )?
                .value;
        }
        if turn.status == GenerationTurnStatus::ContextPrepared {
            if work.handle.cancellation_token().is_cancelled() {
                return Err(ConversationGenerationRunError::Cancelled {
                    evidence: GenerationUsageEvidence::None,
                });
            }
            turn = self.stage(
                &turn,
                work,
                GenerationTurnStatus::Running,
                &token(ConversationGenerationOperation::StageRunning),
                now,
            )?;
        }
        if !matches!(
            turn.status,
            GenerationTurnStatus::Running | GenerationTurnStatus::CancellationRequested
        ) {
            return Err(ConversationGenerationRunError::InvalidWork {
                reason: "turn is neither running nor cancellation requested",
            });
        }
        let attempt = attempt_of(&turn, work.attempt_id)?;
        let request = InferenceRequest {
            turn_id: work.turn_id,
            attempt_id: work.attempt_id,
            operation: turn.operation,
            profile: input.profile.clone(),
            context: input.context.clone(),
            cancellation: Some(job_id),
            stream_sink: input.stream_sink,
            media_grants: input.media_grants.clone(),
            tools: None,
            prompt_cache_key: Some(conversation_id.to_string()),
        };
        let binding = InitialInferenceBinding::from_request(conversation_id, &request)?;
        if turn.status == GenerationTurnStatus::CancellationRequested {
            return Err(ConversationGenerationRunError::Cancelled {
                evidence: self.dispatch_evidence(&binding)?,
            });
        }
        let initial = ConversationInitialInferenceCoordinator::new(self.repository, self.inference)
            .run(conversation_id, &work.handle, request, now)
            .await;
        let record = self.repository.initial_inference(&binding)?;
        let evidence = record
            .as_ref()
            .map_or(GenerationUsageEvidence::None, |record| {
                GenerationUsageEvidence::Dispatch(record.usage_event_id)
            });
        let outcome = match initial {
            Ok(outcome) => outcome,
            Err(error) => return Err(initial_error(error, evidence)),
        };
        let settled_at = record.and_then(|record| record.settled_at).ok_or_else(|| {
            ConversationRepositoryError::Storage {
                reason: "settled generation record has no settled time".to_owned(),
            }
        })?;
        if outcome.candidates.len() != 1 {
            return Err(ConversationGenerationRunError::Provider {
                error: PortError::Rejected,
                evidence,
            });
        }
        match outcome.finish_reason {
            lettuce_conversations::FinishReason::Cancelled
                if !super::conversation_inference::has_visible_output(&outcome) =>
            {
                return Err(ConversationGenerationRunError::Cancelled { evidence });
            }
            lettuce_conversations::FinishReason::Cancelled => {}
            lettuce_conversations::FinishReason::Error => {
                return Err(ConversationGenerationRunError::Provider {
                    error: PortError::Rejected,
                    evidence,
                });
            }
            lettuce_conversations::FinishReason::Stop
            | lettuce_conversations::FinishReason::Length => {}
        }
        let mut outcome = outcome;
        let media = std::mem::take(&mut outcome.candidates[0].media);
        let mut candidate = outcome.candidates[0].clone();
        candidate.media = media;
        if input.strip_time_stamps {
            for part in &mut candidate.parts {
                if let MessagePart::Text { text } = part {
                    *text = crate::companion::companion_clock::strip_echoed_time_stamps(text);
                }
            }
        }
        if !candidate.tool_calls.is_empty() {
            return Err(ConversationGenerationRunError::Provider {
                error: PortError::Rejected,
                evidence,
            });
        }
        let stored_media = super::reply_media::attach_reply_media(
            self.reply_media,
            work.attempt_id,
            super::reply_media::ReplyImageOrigin {
                job_id,
                model_profile_id: input.profile.chat_profile.model_profile_id,
            },
            &mut candidate,
            now,
        )?;
        outcome.candidates[0]
            .parts
            .extend(stored_media.iter().map(|asset_id| MessagePart::MediaAsset {
                asset_id: *asset_id,
                role: lettuce_conversations::MediaAssetRole::Attachment,
            }));
        let settled: Result<ConversationGenerationRunResult, ConversationGenerationRunError> =
            async {
                if !candidate.parts.iter().any(|part| match part {
                    MessagePart::Text { text } => !text.trim().is_empty(),
                    MessagePart::MediaAsset { .. } => true,
                    _ => false,
                }) {
                    return Err(ConversationGenerationRunError::Provider {
                        error: PortError::Empty,
                        evidence,
                    });
                }
                let scene_image = input.reply_images.as_ref().and_then(|facts| {
                    crate::image::reply_images::take_scene_image(&mut candidate.parts, facts)
                });
                let scene_image = scene_image.filter(|_| {
                    outcome.finish_reason != lettuce_conversations::FinishReason::Cancelled
                });
                let usage = self.attempt_job_usage(work, &attempt)?;
                let aggregate = ConversationReader::get(self.repository, conversation_id)?;
                let turn = self.repository.get_turn(work.turn_id)?;
                candidate.ordinal = match turn.target {
                    GenerationTarget::NewAssistant { .. } => 0,
                    GenerationTarget::ExistingCandidate {
                        prior_candidate_id, ..
                    } => self
                        .repository
                        .get_candidate(prior_candidate_id)?
                        .ordinal
                        .checked_add(1)
                        .ok_or(ConversationGenerationRunError::InvalidInput {
                            reason: "candidate ordinal overflowed",
                        })?,
                };
                let attempt = attempt_of(&turn, work.attempt_id)?;
                let reply_text =
                    crate::companion::companion_turn::classification_text(&candidate.parts);
                // A cancelled reply kept for its partial text is classified like any reply, with a fresh token.
                let partial = outcome.finish_reason == lettuce_conversations::FinishReason::Cancelled;
                let cancellation = if partial {
                    CancellationToken::new()
                } else {
                    work.handle.cancellation_token()
                };
                let loggable = companion_reply_is_logged(partial, &reply_text);
                // A regenerate (swipe) replies to an existing message; its effect is
                // recomputed from the exchange's pre-state instead of stacking.
                let existing_message_id = match turn.target {
                    GenerationTarget::ExistingCandidate { message_id, .. } => Some(message_id),
                    GenerationTarget::NewAssistant { .. } => None,
                };
                let companion_reply = if !loggable {
                    existing_message_id.map(|_| CompanionLogWrite::Forget)
                } else {
                    match prepare_reply_log(
                    self.repository,
                    self.emotion,
                    &aggregate.conversation,
                    existing_message_id,
                    &reply_text,
                    &cancellation,
                    now,
                ) {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        tracing::warn!(%conversation_id, %error, "companion reply effect skipped");
                        Some(CompanionLogWrite::Forget)
                    }
                }
                };

                let finalized = self
                    .finalize(
                        &attempt,
                        &input.profile,
                        candidate,
                        usage,
                        companion_reply,
                        FinalizationContext {
                            conversation_id,
                            expected_conversation_revision: aggregate.conversation.revision,
                            expected_turn_revision: turn.revision,
                            operation: token(ConversationGenerationOperation::Finalize),
                            usage_snapshot: crate::jobs::job_inference_usage::settle_usage_snapshot(
                                crate::jobs::job_inference_usage::inference_usage_snapshot(
                                    &input.profile,
                                    &input.context,
                                ),
                                &outcome,
                            ),
                            model: input.model,
                            usage_recorded_at: settled_at,
                            finalized_at: now,
                            scene_follow_up: scene_image.as_ref().map(|scene| {
                                lettuce_conversations::SceneFollowUpDraft {
                                    prompt: scene.prompt.clone(),
                                    ask_first: scene.ask_first,
                                    cast: scene.cast.clone(),
                                }
                            }),
                        },
                        evidence,
                    )
                    .await?;
                Ok(ConversationGenerationRunResult {
                    turn: finalized.value.turn,
                    candidate: finalized.value.candidate,
                    usage_event_id: finalized.value.usage_event_id,
                    outcomes: vec![outcome],
                    replayed: false,
                    scene_image,
                })
            }
            .await;
        if settled.is_err()
            && let Some(store) = self.reply_media
        {
            super::reply_media::discard_reply_media(store, &stored_media, now);
        }
        settled
    }

    #[allow(clippy::too_many_arguments)]
    async fn finalize(
        &self,
        attempt: &GenerationAttempt,
        profile: &ResolvedInferenceProfile,
        candidate: lettuce_conversations::InferenceCandidate,
        usage: UsageCounters,
        companion_reply: Option<CompanionLogWrite<PreparedCompanionReply>>,
        context: FinalizationContext,
        evidence: GenerationUsageEvidence,
    ) -> Result<GenerationFinalizationResult, ConversationGenerationRunError> {
        validate_finalization_identity(attempt, profile, &context.model)?;
        let replaying = self
            .repository
            .operation_record(
                context.conversation_id,
                OperationKind::Finalize,
                &context.operation,
            )?
            .is_some();
        if !replaying {
            let aggregate = ConversationReader::get(self.repository, context.conversation_id)?;
            let turn = self.repository.get_turn(attempt.turn_id)?;
            if aggregate.conversation.revision != context.expected_conversation_revision
                || turn.revision != context.expected_turn_revision
                || !aggregate
                    .branches
                    .iter()
                    .any(|branch| branch.id == turn.branch_id)
                || !turn.attempts.iter().any(|stored| {
                    stored.id == attempt.id
                        && stored.job_id == attempt.job_id
                        && stored.status == attempt.status
                })
            {
                return Err(ConversationGenerationRunError::InvalidWork {
                    reason: "stored attempt differs from the settled attempt in job or status",
                });
            }
        }
        let usage_event_id = UsagePort::record(
            self.repository,
            UsageRecord {
                snapshot: Some(context.usage_snapshot.clone()),
                turn_id: attempt.turn_id,
                attempt_id: attempt.id,
                outcome: UsageOutcome::Succeeded,
                usage,
                model_profile_id: Some(profile.chat_profile.model_profile_id),
                model_revision: Some(profile.chat_profile.model_revision),
                provider_account_id: Some(profile.chat_profile.provider_account_id),
                provider_account_revision: Some(profile.chat_profile.provider_account_revision),
                recorded_at: context.usage_recorded_at,
            },
        )
        .await
        .map_err(|error| ConversationGenerationRunError::Usage { error, evidence })?;
        let draft = FinalizationDraft {
            parts: candidate.parts,
            ordinal: candidate.ordinal,
            model: context.model,
            replay: candidate.provider_replay,
            outcome: GenerationCheckpointEvent::Completed,
            scene_follow_up: context.scene_follow_up,
        };
        // If the companion write fails, the reply is committed without it, and without the effect of the reply it replaces: a generated reply is never lost to it.
        if let Some(prepared) = companion_reply {
            let written = match prepared {
                CompanionLogWrite::Direct(prepared) => self
                    .repository
                    .finalize_companion_generation(
                        attempt.turn_id,
                        attempt.id,
                        context.expected_conversation_revision,
                        context.expected_turn_revision,
                        &context.operation,
                        draft.clone(),
                        usage_event_id,
                        prepared,
                        context.finalized_at,
                    )
                    .map_err(|error| format!("{error:?}")),
                CompanionLogWrite::Group(prepared) => self
                    .repository
                    .finalize_group_companion_generation(
                        attempt.turn_id,
                        attempt.id,
                        context.expected_conversation_revision,
                        context.expected_turn_revision,
                        &context.operation,
                        draft.clone(),
                        usage_event_id,
                        &prepared,
                        context.finalized_at,
                    )
                    .map_err(|error| format!("{error:?}")),
                CompanionLogWrite::Forget => Err("the effect of the reply is unknown".to_owned()),
            };
            let written = written.or_else(|error| {
                tracing::warn!(
                    conversation_id = %context.conversation_id,
                    %error,
                    "committing the reply without a companion effect",
                );
                self.repository
                    .finalize_generation_forgetting_effect(
                        attempt.turn_id,
                        attempt.id,
                        context.expected_conversation_revision,
                        context.expected_turn_revision,
                        &context.operation,
                        draft.clone(),
                        usage_event_id,
                        context.finalized_at,
                    )
                    .map_err(|error| format!("{error:?}"))
            });
            match written {
                Ok(result) => return Ok(result),
                Err(error) => {
                    tracing::warn!(
                        conversation_id = %context.conversation_id,
                        %error,
                        "committing the reply without its companion effect after a finalize conflict",
                    );
                }
            }
        }
        ConversationManager::new(self.repository)
            .finalize_generation_ref(
                attempt.turn_id,
                attempt.id,
                context.expected_conversation_revision,
                context.expected_turn_revision,
                &context.operation,
                draft,
                usage_event_id,
                context.finalized_at,
            )
            .map_err(ConversationGenerationRunError::from)
    }

    fn dispatch_evidence(
        &self,
        binding: &InitialInferenceBinding,
    ) -> Result<GenerationUsageEvidence, ConversationGenerationRunError> {
        Ok(self
            .repository
            .initial_inference(binding)?
            .map_or(GenerationUsageEvidence::None, |record| {
                GenerationUsageEvidence::Dispatch(record.usage_event_id)
            }))
    }

    fn attempt_job_usage(
        &self,
        work: &ConversationGenerationClaimedWork,
        attempt: &GenerationAttempt,
    ) -> Result<UsageCounters, ConversationGenerationRunError> {
        let records = self
            .repository
            .job_usage(work.handle.id())
            .map_err(|error| ConversationRepositoryError::Storage {
                reason: error.to_string(),
            })?;
        if attempt.job_id != Some(work.handle.id()) {
            return Err(ConversationGenerationRunError::InvalidWork {
                reason: "attempt belongs to another job",
            });
        }
        if records.iter().any(|record| {
            record.job_id != work.handle.id() || record.logical_attempt_id != attempt.id
        }) {
            return Err(ConversationGenerationRunError::InvalidWork {
                reason: "a usage record belongs to another job or attempt",
            });
        }
        if records.iter().any(|record| {
            matches!(
                record.result,
                None | Some(JobInferenceUsageResult::InferenceFailed)
                    | Some(JobInferenceUsageResult::Failure {
                        cancelled: false,
                        ..
                    })
            )
        }) {
            return Ok(UsageCounters::Unavailable(
                UsageUnavailableReason::TransportFailed,
            ));
        }
        if records.iter().any(|record| {
            matches!(
                record.result,
                Some(
                    JobInferenceUsageResult::Cancelled
                        | JobInferenceUsageResult::Failure {
                            cancelled: true,
                            ..
                        }
                )
            )
        }) {
            return Ok(UsageCounters::Unavailable(
                UsageUnavailableReason::CancelledBeforeResponse,
            ));
        }
        let usages = records
            .iter()
            .map(|record| match &record.result {
                Some(JobInferenceUsageResult::Response { usage, .. }) => usage.clone(),
                _ => None,
            })
            .collect::<Vec<_>>();
        aggregate_usage(&usages).ok_or(ConversationGenerationRunError::UsageOverflow)
    }

    fn replay_succeeded(
        &self,
        turn: GenerationTurn,
        attempt: GenerationAttempt,
    ) -> Result<ConversationGenerationRunResult, ConversationGenerationRunError> {
        let candidate_id =
            turn.selected_candidate_id
                .ok_or_else(|| ConversationRepositoryError::Storage {
                    reason: "generation turn has no selected candidate".to_owned(),
                })?;
        let candidate = self.repository.get_candidate(candidate_id)?;
        if candidate.turn_id != turn.id || candidate.attempt_id != attempt.id {
            return Err(ConversationRepositoryError::Storage {
                reason: "selected candidate does not belong to the turn and attempt".to_owned(),
            }
            .into());
        }
        Ok(ConversationGenerationRunResult {
            usage_event_id: attempt.usage_event_id.ok_or_else(|| {
                ConversationRepositoryError::Storage {
                    reason: "generation attempt has no usage event".to_owned(),
                }
            })?,
            turn,
            candidate,
            outcomes: Vec::new(),
            replayed: true,
            scene_image: None,
        })
    }

    pub(super) fn stage(
        &self,
        turn: &GenerationTurn,
        work: &ConversationGenerationClaimedWork,
        status: GenerationTurnStatus,
        operation: &OperationToken,
        now: TimestampMillis,
    ) -> Result<GenerationTurn, ConversationGenerationRunError> {
        let sequence = self
            .repository
            .latest_checkpoint_sequence(turn.id, work.attempt_id)?
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| ConversationRepositoryError::Storage {
                reason: "checkpoint sequence overflowed".to_owned(),
            })?;
        Ok(self
            .repository
            .append_event(
                turn.id,
                turn.revision,
                operation,
                GenerationCheckpointEnvelope {
                    turn_id: turn.id,
                    attempt_id: work.attempt_id,
                    job_id: Some(work.handle.id()),
                    correlation_id: None,
                    sequence,
                    event: GenerationCheckpointEvent::Stage { status },
                },
                now,
            )?
            .value)
    }
}

fn attempt_of(
    turn: &GenerationTurn,
    attempt_id: GenerationAttemptId,
) -> Result<GenerationAttempt, ConversationGenerationRunError> {
    turn.attempts
        .iter()
        .find(|attempt| attempt.id == attempt_id)
        .cloned()
        .ok_or(ConversationGenerationRunError::InvalidWork {
            reason: "the turn has no such attempt",
        })
}

fn initial_error(
    error: ConversationInitialInferenceError,
    evidence: GenerationUsageEvidence,
) -> ConversationGenerationRunError {
    match error {
        ConversationInitialInferenceError::Pending => {
            ConversationGenerationRunError::Pending { evidence }
        }
        ConversationInitialInferenceError::Cancelled => {
            ConversationGenerationRunError::Cancelled { evidence }
        }
        ConversationInitialInferenceError::Inference(error) => {
            ConversationGenerationRunError::Provider { error, evidence }
        }
        ConversationInitialInferenceError::InvalidOwnership { reason }
        | ConversationInitialInferenceError::InvalidModel { reason } => {
            ConversationGenerationRunError::InvalidWork { reason }
        }
        ConversationInitialInferenceError::Validation(error) => {
            ConversationGenerationRunError::Validation(error)
        }
        ConversationInitialInferenceError::Repository(error) => {
            ConversationGenerationRunError::Repository(error)
        }
        ConversationInitialInferenceError::Artifact(error) => {
            ConversationGenerationRunError::Artifact(error)
        }
    }
}

#[derive(Debug)]
pub enum ConversationGenerationSettledWork {
    Succeeded {
        result: Box<ConversationGenerationRunResult>,
        job: JobSnapshot,
    },
    Failed {
        error: ConversationGenerationRunError,
        job: JobSnapshot,
    },
    Cancelled {
        error: ConversationGenerationRunError,
        job: JobSnapshot,
    },
    Interrupted {
        error: ConversationGenerationRunError,
        job: JobSnapshot,
        child_attempt_id: GenerationAttemptId,
        child_job: Box<JobSnapshot>,
    },
    RetryScheduled {
        error: ConversationGenerationRunError,
        job: JobSnapshot,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum ConversationGenerationDispatchError {
    #[error("conversation generation job operation failed: {0}")]
    Jobs(#[from] StoreError),
    #[error("conversation generation repository operation failed: {0}")]
    Repository(#[from] ConversationRepositoryError),
    #[error("conversation generation usage ledger operation failed: {0}")]
    Usage(#[from] UsageLedgerError),
    #[error("conversation generation claimed work is inconsistent: {reason}")]
    InvalidWork { reason: &'static str },
}

#[derive(Debug)]
pub struct ConversationGenerationDispatchCoordinator<'a, C: ?Sized, J: ?Sized> {
    conversations: &'a C,
    jobs: &'a J,
}

impl<'a, C: ?Sized, J: ?Sized> ConversationGenerationDispatchCoordinator<'a, C, J> {
    #[must_use]
    pub const fn new(conversations: &'a C, jobs: &'a J) -> Self {
        Self {
            conversations,
            jobs,
        }
    }
}

impl<
    C: ConversationRepository + ToolExecutionRepository + JobUsageLedger + UsageLedger + ?Sized,
    J: JobStore + ?Sized,
> ConversationGenerationDispatchCoordinator<'_, C, J>
{
    pub fn admit(
        &self,
        conversation_id: ConversationId,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        now: TimestampMillis,
    ) -> Result<ConversationGenerationAdmission, ConversationGenerationDispatchError> {
        let aggregate = ConversationReader::get(self.conversations, conversation_id)?;
        let turn = self.conversations.get_turn(turn_id)?;
        if turn.conversation_id != conversation_id {
            return Err(ConversationGenerationDispatchError::InvalidWork {
                reason: "the turn belongs to another conversation",
            });
        }
        let attempt = turn
            .attempts
            .iter()
            .find(|attempt| attempt.id == attempt_id)
            .cloned()
            .ok_or(ConversationGenerationDispatchError::InvalidWork {
                reason: "the turn has no such attempt",
            })?;
        let key = attempt_job_idempotency_key(turn_id, attempt_id);
        if attempt.job_idempotency_key != key {
            return Err(ConversationGenerationDispatchError::InvalidWork {
                reason: "attempt job idempotency key differs from the derived key",
            });
        }
        if let Some(job_id) = attempt.job_id {
            let job =
                self.jobs
                    .get(job_id)?
                    .ok_or(ConversationGenerationDispatchError::InvalidWork {
                        reason: "the attempt job is missing from the store",
                    })?;
            if job.kind != JobKind::ConversationGeneration {
                return Err(ConversationGenerationDispatchError::InvalidWork {
                    reason: "job is not a conversation generation job",
                });
            }
            return Ok(ConversationGenerationAdmission {
                job,
                attempt,
                created: false,
            });
        }
        if !matches!(
            attempt.status,
            GenerationAttemptStatus::Created | GenerationAttemptStatus::Preparing
        ) {
            return Err(ConversationGenerationDispatchError::InvalidWork {
                reason: "attempt is neither created nor preparing",
            });
        }
        let created =
            self.jobs
                .create_or_get(attempt_job_spec(conversation_id, turn_id, attempt_id)?)?;
        let attached = self.conversations.attach_attempt_job(
            &AttachAttemptJob {
                conversation_id,
                turn_id,
                attempt_id,
                expected_revision: aggregate.conversation.revision,
                expected_turn_revision: turn.revision,
                operation: operation_token(
                    conversation_id,
                    turn_id,
                    attempt_id,
                    created.job.id,
                    ConversationGenerationOperation::AttachJob,
                ),
                job_id: created.job.id,
            },
            now,
        )?;
        Ok(ConversationGenerationAdmission {
            job: created.job,
            attempt: attached.value,
            created: true,
        })
    }

    pub fn schedule(
        &self,
        generation: &BeginGeneration,
        now: TimestampMillis,
    ) -> Result<ConversationGenerationAdmission, ConversationGenerationDispatchError> {
        self.admit(
            generation.conversation.id,
            generation.turn.id,
            generation.attempt.id,
            now,
        )
    }

    pub fn claim(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        worker_id: WorkerId,
        now: TimestampMillis,
        lease_for: Duration,
        allowed: &ResourceAvailability,
    ) -> Result<Option<ConversationGenerationClaimedWork>, ConversationGenerationDispatchError>
    {
        self.claim_with_cancellation(
            turn_id,
            attempt_id,
            ConversationGenerationClaimContext {
                worker_id,
                cancellation: CancellationToken::new(),
            },
            now,
            lease_for,
            allowed,
        )
    }

    pub fn claim_with_cancellation(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        context: ConversationGenerationClaimContext,
        now: TimestampMillis,
        lease_for: Duration,
        allowed: &ResourceAvailability,
    ) -> Result<Option<ConversationGenerationClaimedWork>, ConversationGenerationDispatchError>
    {
        let turn = self.conversations.get_turn(turn_id)?;
        let attempt = turn
            .attempts
            .iter()
            .find(|attempt| attempt.id == attempt_id)
            .ok_or(ConversationGenerationDispatchError::InvalidWork {
                reason: "the turn has no such attempt",
            })?;
        let job_id = attempt
            .job_id
            .ok_or(ConversationGenerationDispatchError::InvalidWork {
                reason: "the turn has no such attempt",
            })?;
        let job =
            self.jobs
                .get(job_id)?
                .ok_or(ConversationGenerationDispatchError::InvalidWork {
                    reason: "the attempt job is missing from the store",
                })?;
        if job.kind != JobKind::ConversationGeneration {
            return Err(ConversationGenerationDispatchError::InvalidWork {
                reason: "job is not a conversation generation job",
            });
        }
        let at = now.max(job.updated_at);
        let Some(claim) = self
            .jobs
            .claim(job_id, context.worker_id, at, lease_for, allowed)?
        else {
            return Ok(None);
        };
        if claim.input_ref != OutcomeRef::GenerationTurn(turn_id) {
            return Err(ConversationGenerationDispatchError::InvalidWork {
                reason: "claim input differs from the turn",
            });
        }
        let handle = JobHandle::with_cancellation(job_id, context.cancellation);
        if let Err(error) = self.jobs.append_and_transition(JobMutation::Start {
            claim: claim.claim.clone(),
            at,
        }) {
            let job =
                self.jobs
                    .get(job_id)?
                    .ok_or(ConversationGenerationDispatchError::InvalidWork {
                        reason: "the attempt job is missing from the store",
                    })?;
            if error == StoreError::IllegalTransition
                && handle.cancellation_token().is_cancelled()
                && job.state == JobState::CancellationRequested
                && job.claim.as_ref() == Some(&claim.claim)
            {
                return Ok(Some(ConversationGenerationClaimedWork {
                    conversation_id: turn.conversation_id,
                    turn_id,
                    attempt_id,
                    claim,
                    handle,
                    job,
                }));
            }
            return Err(error.into());
        }
        let job = self.jobs.append_and_transition(JobMutation::StageChanged {
            claim: claim.claim.clone(),
            stage: StageSnapshot::new(STAGE_LABEL, false).expect("constant job stage is valid"),
            at,
        })?;
        Ok(Some(ConversationGenerationClaimedWork {
            conversation_id: turn.conversation_id,
            turn_id,
            attempt_id,
            claim,
            handle,
            job,
        }))
    }

    pub fn settle(
        &self,
        work: ConversationGenerationClaimedWork,
        result: Result<ConversationGenerationRunResult, ConversationGenerationRunError>,
        cancellation_reason: CancellationReason,
        now: TimestampMillis,
    ) -> Result<ConversationGenerationSettledWork, ConversationGenerationDispatchError> {
        let job_id = work.claim.claim.job_id;
        if work.handle.id() != job_id
            || work.job.id != job_id
            || work.job.kind != JobKind::ConversationGeneration
            || !matches!(
                work.job.state,
                JobState::Running | JobState::CancellationRequested
            )
            || work.claim.input_ref != OutcomeRef::GenerationTurn(work.turn_id)
        {
            return Err(ConversationGenerationDispatchError::InvalidWork {
                reason: "claimed work does not match its job state or claim input",
            });
        }
        let at = now.max(work.job.updated_at);
        let error = match result {
            Ok(result) => {
                if result.turn.id != work.turn_id || result.candidate.attempt_id != work.attempt_id
                {
                    return Err(ConversationGenerationDispatchError::InvalidWork {
                        reason: "result turn or candidate attempt differs from the claimed work",
                    });
                }
                let stopped = self
                    .jobs
                    .get(job_id)?
                    .is_some_and(|job| job.state == JobState::CancellationRequested);
                let job = if stopped {
                    self.jobs
                        .append_and_transition(JobMutation::RequestCleanup {
                            claim: work.claim.claim.clone(),
                            at,
                        })?;
                    self.jobs
                        .append_and_transition(JobMutation::FinishCancellation {
                            claim: work.claim.claim,
                            at,
                        })?
                } else {
                    self.jobs.append_and_transition(JobMutation::Progress {
                        claim: work.claim.claim.clone(),
                        progress: ProgressSnapshot {
                            fraction: Some(
                                FiniteFraction::new(1.0).expect("constant job progress is valid"),
                            ),
                            ..ProgressSnapshot::default()
                        },
                        at,
                    })?;
                    self.jobs.append_and_transition(JobMutation::Succeed {
                        claim: work.claim.claim,
                        outcome: JobOutcome::Success {
                            result_ref: OutcomeRef::GenerationTurn(work.turn_id),
                        },
                        at,
                    })?
                };
                return Ok(ConversationGenerationSettledWork::Succeeded {
                    result: Box::new(result),
                    job,
                });
            }
            Err(error) => error,
        };
        match error.terminal_failure() {
            Some(ConversationGenerationTerminalFailure::Cancelled) => {
                if self
                    .turn_side(self.cancel_turn(&work.target(), error.evidence(), at))?
                    .is_none()
                {
                    return self.retry(work, error, at);
                }
                self.jobs
                    .append_and_transition(JobMutation::RequestCancellation {
                        id: job_id,
                        reason: cancellation_reason,
                        at,
                    })?;
                self.jobs
                    .append_and_transition(JobMutation::RequestCleanup {
                        claim: work.claim.claim.clone(),
                        at,
                    })?;
                let job = self
                    .jobs
                    .append_and_transition(JobMutation::FinishCancellation {
                        claim: work.claim.claim,
                        at,
                    })?;
                Ok(ConversationGenerationSettledWork::Cancelled { error, job })
            }
            Some(ConversationGenerationTerminalFailure::Failed(code)) => {
                tracing::warn!(%job_id, %error, "conversation generation failed");
                if self
                    .turn_side(self.fail_turn(
                        &work.target(),
                        code,
                        error.evidence(),
                        error.usage_message(),
                        at,
                    ))?
                    .is_none()
                {
                    return self.retry(work, error, at);
                }
                let job = self.jobs.append_and_transition(JobMutation::Fail {
                    claim: work.claim.claim,
                    error: job_error(code),
                    at,
                })?;
                Ok(ConversationGenerationSettledWork::Failed { error, job })
            }
            Some(ConversationGenerationTerminalFailure::Interrupted) => {
                let Some((child_attempt_id, child_job)) =
                    self.turn_side(self.interrupt_and_recover(&work, error.evidence(), at))?
                else {
                    return self.retry(work, error, at);
                };
                let already_linked = self.jobs.get(job_id)?.is_some_and(|job| {
                    job.children
                        .iter()
                        .any(|link| link.child_id == child_job.id)
                });
                if !already_linked {
                    self.jobs.append_and_transition(JobMutation::AttachChild {
                        parent_id: job_id,
                        child: ChildLink {
                            child_id: child_job.id,
                            required: false,
                        },
                        at,
                    })?;
                }
                let job = self.jobs.append_and_transition(JobMutation::Interrupt {
                    claim: work.claim.claim,
                    at,
                })?;
                Ok(ConversationGenerationSettledWork::Interrupted {
                    error,
                    job,
                    child_attempt_id,
                    child_job: Box::new(child_job),
                })
            }
            Some(ConversationGenerationTerminalFailure::Invalid) => {
                tracing::warn!(%job_id, %error, "conversation generation input was invalid");
                let settled = match self.current(&work.target()) {
                    Ok((_, turn, _)) if turn.status == GenerationTurnStatus::Created => {
                        self.cancel_turn(&work.target(), error.evidence(), at)
                    }
                    Ok(_) => self.fail_turn(
                        &work.target(),
                        GenerationFailureCode::Internal,
                        error.evidence(),
                        error.to_string(),
                        at,
                    ),
                    Err(error) => Err(error),
                };
                match settled {
                    Ok(())
                    | Err(
                        ConversationGenerationDispatchError::InvalidWork { .. }
                        | ConversationGenerationDispatchError::Repository(_)
                        | ConversationGenerationDispatchError::Usage(_),
                    ) => {}
                    Err(error) => return Err(error),
                }
                let job = self.jobs.append_and_transition(JobMutation::Fail {
                    claim: work.claim.claim,
                    error: JobError::new(
                        JobErrorCode::InvalidInput,
                        false,
                        "conversation-generation-invalid-input",
                    )
                    .expect("constant job error is valid"),
                    at,
                })?;
                Ok(ConversationGenerationSettledWork::Failed { error, job })
            }
            None => self.retry(work, error, at),
        }
    }

    fn retry(
        &self,
        work: ConversationGenerationClaimedWork,
        error: ConversationGenerationRunError,
        at: TimestampMillis,
    ) -> Result<ConversationGenerationSettledWork, ConversationGenerationDispatchError> {
        let job = self
            .jobs
            .append_and_transition(JobMutation::RetryScheduled {
                claim: work.claim.claim,
                at,
            })?;
        Ok(ConversationGenerationSettledWork::RetryScheduled { error, job })
    }

    fn turn_side<T>(
        &self,
        result: Result<T, ConversationGenerationDispatchError>,
    ) -> Result<Option<T>, ConversationGenerationDispatchError> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(
                ConversationGenerationDispatchError::Repository(_)
                | ConversationGenerationDispatchError::Usage(_),
            ) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn current(
        &self,
        work: &GenerationWorkTarget,
    ) -> Result<
        (lettuce_types::Revision, GenerationTurn, GenerationAttempt),
        ConversationGenerationDispatchError,
    > {
        let turn = self.conversations.get_turn(work.turn_id)?;
        let aggregate = ConversationReader::get(self.conversations, work.conversation_id)?;
        let attempt = turn
            .attempts
            .iter()
            .find(|attempt| attempt.id == work.attempt_id)
            .cloned()
            .ok_or(ConversationGenerationDispatchError::InvalidWork {
                reason: "the turn has no such attempt",
            })?;
        if turn.conversation_id != work.conversation_id
            || (work.bound && attempt.job_id != Some(work.job_id))
        {
            return Err(ConversationGenerationDispatchError::InvalidWork {
                reason: "turn belongs to another conversation or the attempt belongs to another job",
            });
        }
        Ok((aggregate.conversation.revision, turn, attempt))
    }

    fn attempt_usage_event(
        &self,
        work: &GenerationWorkTarget,
        turn: &GenerationTurn,
        attempt: &GenerationAttempt,
        evidence: GenerationUsageEvidence,
        outcome: UsageOutcome,
        error_message: Option<String>,
    ) -> Result<UsageEventId, ConversationGenerationDispatchError> {
        if let Some(existing) = self.conversations.get_for_attempt(turn.id, attempt.id)? {
            return Ok(existing.id);
        }
        let expected_dispatch = match evidence {
            GenerationUsageEvidence::Event(id) => return Ok(id),
            GenerationUsageEvidence::Dispatch(id) => Some(id),
            GenerationUsageEvidence::None => None,
        };
        let records = self.conversations.job_usage(work.job_id)?;
        let (usage, recorded_at, provenance) = match records.first() {
            Some(first) => {
                if expected_dispatch.is_some_and(|id| !records.iter().any(|record| record.id == id))
                    || records.iter().any(|record| {
                        record.job_id != work.job_id || record.logical_attempt_id != attempt.id
                    })
                {
                    return Err(ConversationGenerationDispatchError::InvalidWork {
                        reason: "a usage record belongs to another job, attempt or dispatch",
                    });
                }
                let answering = records
                    .iter()
                    .find(|record| expected_dispatch == Some(record.id))
                    .or_else(|| {
                        let model = turn.resolved_model.as_ref()?;
                        records
                            .iter()
                            .find(|record| record.model_profile_id == model.source_id)
                    })
                    .unwrap_or(first);
                let usage = if records.iter().any(|record| {
                    matches!(
                        record.result,
                        None | Some(JobInferenceUsageResult::InferenceFailed)
                            | Some(JobInferenceUsageResult::Failure {
                                cancelled: false,
                                ..
                            })
                    )
                }) {
                    UsageCounters::Unavailable(UsageUnavailableReason::TransportFailed)
                } else if records.iter().any(|record| {
                    matches!(
                        record.result,
                        Some(
                            JobInferenceUsageResult::Cancelled
                                | JobInferenceUsageResult::Failure {
                                    cancelled: true,
                                    ..
                                }
                        )
                    )
                }) {
                    UsageCounters::Unavailable(UsageUnavailableReason::CancelledBeforeResponse)
                } else {
                    let usages = records
                        .iter()
                        .map(|record| match &record.result {
                            Some(JobInferenceUsageResult::Response { usage, .. }) => usage.clone(),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    aggregate_usage(&usages).ok_or(
                        ConversationGenerationDispatchError::InvalidWork {
                            reason: "usage records could not be aggregated",
                        },
                    )?
                };
                (
                    usage,
                    records
                        .iter()
                        .map(|record| record.admitted_at)
                        .min()
                        .unwrap_or(first.admitted_at),
                    Some((
                        answering.model_profile_id,
                        answering.model_revision,
                        answering.provider_account_id,
                        answering.provider_account_revision,
                    )),
                )
            }
            None => {
                let reason = if outcome == UsageOutcome::Cancelled {
                    UsageUnavailableReason::CancelledBeforeResponse
                } else {
                    UsageUnavailableReason::NotAdmitted
                };
                (
                    UsageCounters::Unavailable(reason),
                    work.job_created_at,
                    turn.resolved_model.as_ref().map(|model| {
                        (
                            model.source_id,
                            model.source_revision,
                            model.provider_account_id,
                            model.provider_account_revision,
                        )
                    }),
                )
            }
        };
        let (model_profile_id, model_revision, provider_account_id, provider_account_revision) =
            match provenance {
                Some((model, model_revision, account, account_revision)) => (
                    Some(model),
                    Some(model_revision),
                    Some(account),
                    Some(account_revision),
                ),
                None => (None, None, None, None),
            };
        let aggregate = ConversationReader::get(self.conversations, turn.conversation_id)?;
        let answered = records
            .iter()
            .filter(|record| Some(record.model_profile_id) == model_profile_id)
            .cloned()
            .collect::<Vec<_>>();
        let snapshot = super::terminal_usage_snapshot::terminal_snapshot(
            turn,
            &aggregate.conversation,
            &answered,
            outcome,
            error_message,
        );
        Ok(self
            .conversations
            .record(UsageRecord {
                snapshot: Some(snapshot),
                turn_id: turn.id,
                attempt_id: attempt.id,
                outcome,
                usage,
                model_profile_id,
                model_revision,
                provider_account_id,
                provider_account_revision,
                recorded_at,
            })?
            .id)
    }

    fn cancel_turn(
        &self,
        work: &GenerationWorkTarget,
        evidence: GenerationUsageEvidence,
        at: TimestampMillis,
    ) -> Result<(), ConversationGenerationDispatchError> {
        let (conversation_revision, turn, attempt) = self.current(work)?;
        if is_terminal_attempt(attempt.status) {
            return Ok(());
        }
        let usage_event_id = self.attempt_usage_event(
            work,
            &turn,
            &attempt,
            evidence,
            UsageOutcome::Cancelled,
            Some(ConversationGenerationRunError::Cancelled { evidence }.to_string()),
        )?;
        let token = |operation| {
            operation_token(
                work.conversation_id,
                work.turn_id,
                work.attempt_id,
                work.job_id,
                operation,
            )
        };
        let (conversation_revision, turn_revision) =
            if turn.status == GenerationTurnStatus::CancellationRequested {
                (conversation_revision, turn.revision)
            } else {
                let requested = self.conversations.request_cancellation(
                    &CancelGeneration {
                        conversation_id: work.conversation_id,
                        turn_id: work.turn_id,
                        attempt_id: work.attempt_id,
                        expected_revision: conversation_revision,
                        expected_turn_revision: turn.revision,
                        operation: token(ConversationGenerationOperation::RequestCancellation),
                    },
                    at,
                )?;
                let aggregate = ConversationReader::get(self.conversations, work.conversation_id)?;
                (aggregate.conversation.revision, requested.value.revision)
            };
        self.conversations.settle_cancellation(
            &SettleCancellation {
                conversation_id: work.conversation_id,
                turn_id: work.turn_id,
                attempt_id: work.attempt_id,
                expected_revision: conversation_revision,
                expected_turn_revision: turn_revision,
                operation: token(ConversationGenerationOperation::SettleCancellation),
                usage_event_id,
            },
            at,
        )?;
        Ok(())
    }

    fn fail_turn(
        &self,
        work: &GenerationWorkTarget,
        code: GenerationFailureCode,
        evidence: GenerationUsageEvidence,
        error_message: String,
        at: TimestampMillis,
    ) -> Result<(), ConversationGenerationDispatchError> {
        let (conversation_revision, turn, attempt) = self.current(work)?;
        if is_terminal_attempt(attempt.status) {
            return Ok(());
        }
        let usage_event_id = self.attempt_usage_event(
            work,
            &turn,
            &attempt,
            evidence,
            UsageOutcome::Failed,
            Some(error_message),
        )?;
        self.conversations.fail_generation(
            work.turn_id,
            work.attempt_id,
            conversation_revision,
            turn.revision,
            &operation_token(
                work.conversation_id,
                work.turn_id,
                work.attempt_id,
                work.job_id,
                ConversationGenerationOperation::Fail,
            ),
            code,
            usage_event_id,
            at,
        )?;
        Ok(())
    }

    /// Fails a queued generation job whose turn or attempt cannot be
    /// resolved. The turn it names is left alone: a live attempt either owns
    /// another job or is still being admitted, and restart recovery settles
    /// anything left behind.
    pub fn fail_unresolvable_job(
        &self,
        job: &JobSnapshot,
        now: TimestampMillis,
    ) -> Result<(), ConversationGenerationDispatchError> {
        let at = now.max(job.updated_at);
        if job.state == JobState::Queued
            && let Some(claim) = self.jobs.claim(
                job.id,
                WorkerId::new(),
                at,
                UNRESOLVABLE_JOB_LEASE,
                &ResourceAvailability::all(),
            )?
        {
            self.jobs.append_and_transition(JobMutation::Start {
                claim: claim.claim.clone(),
                at,
            })?;
            self.jobs.append_and_transition(JobMutation::Fail {
                claim: claim.claim,
                error: JobError::new(
                    JobErrorCode::InvalidInput,
                    false,
                    "conversation-generation-unresolvable",
                )
                .expect("constant job error is valid"),
                at,
            })?;
        }
        Ok(())
    }

    /// Settles a live turn that cannot run, after cancelling its queued job
    /// and settling its pending tools: a turn that had not started is
    /// cancelled, any other fails. A turn whose job is running is left to
    /// that job.
    pub fn settle_unrunnable_turn(
        &self,
        turn: &GenerationTurn,
        now: TimestampMillis,
    ) -> Result<(), ConversationGenerationDispatchError> {
        let Some(attempt) = turn
            .attempts
            .iter()
            .rev()
            .find(|attempt| !is_terminal_attempt(attempt.status))
        else {
            return Ok(());
        };
        let attempt_job = match attempt.job_id {
            Some(job_id) => self
                .jobs
                .get(job_id)?
                .map(|attempt_job| self.cancel_job_after_restart(attempt_job, now))
                .transpose()?,
            None => None,
        };
        let at = attempt_job
            .as_ref()
            .map_or(now, |attempt_job| now.max(attempt_job.updated_at));
        if attempt_job
            .as_ref()
            .is_some_and(|attempt_job| !attempt_job.state.is_terminal())
        {
            return Ok(());
        }
        let target = GenerationWorkTarget {
            conversation_id: turn.conversation_id,
            turn_id: turn.id,
            attempt_id: attempt.id,
            job_id: attempt.job_id.unwrap_or_else(|| {
                JobId::from_uuid(uuid::Uuid::new_v5(
                    &attempt.id.as_uuid(),
                    b"unresolvable-job-settlement",
                ))
            }),
            job_created_at: attempt_job
                .as_ref()
                .map_or(turn.created_at, |attempt_job| attempt_job.created_at),
            bound: attempt.job_id.is_some(),
        };
        self.settle_tools_after_restart(&target, at)?;
        if turn.status.can_transition_to(GenerationTurnStatus::Failed) {
            self.fail_turn(
                &target,
                GenerationFailureCode::Internal,
                GenerationUsageEvidence::None,
                ConversationGenerationRunError::PreparationFailed {
                    code: GenerationFailureCode::Internal,
                }
                .to_string(),
                at,
            )
        } else {
            self.cancel_turn(&target, GenerationUsageEvidence::None, at)
        }
    }

    /// Cancels a turn that had not started or was being cancelled, fails a
    /// recovering one and interrupts any other, after cancelling its job and
    /// settling its pending tools; nothing runs again.
    pub fn settle_after_restart(
        &self,
        turn: &GenerationTurn,
        now: TimestampMillis,
    ) -> Result<ConversationGenerationRestartSettlement, ConversationGenerationDispatchError> {
        use ConversationGenerationRestartSettlement as Settlement;
        let Some(attempt) = turn
            .attempts
            .iter()
            .rev()
            .find(|attempt| !is_terminal_attempt(attempt.status))
        else {
            return Ok(Settlement::Unsettled);
        };
        let job = match attempt.job_id {
            Some(job_id) => self.jobs.get(job_id)?,
            None => None,
        };
        if job
            .as_ref()
            .is_some_and(|job| job.kind != JobKind::ConversationGeneration)
        {
            return Err(ConversationGenerationDispatchError::InvalidWork {
                reason: "job is not a conversation generation job",
            });
        }
        let job = job
            .map(|job| self.cancel_job_after_restart(job, now))
            .transpose()?;
        let target = match &job {
            Some(job) if !job.state.is_terminal() => return Ok(Settlement::Unsettled),
            Some(job) => GenerationWorkTarget {
                conversation_id: turn.conversation_id,
                turn_id: turn.id,
                attempt_id: attempt.id,
                job_id: job.id,
                job_created_at: job.created_at,
                bound: true,
            },
            None => GenerationWorkTarget {
                conversation_id: turn.conversation_id,
                turn_id: turn.id,
                attempt_id: attempt.id,
                job_id: JobId::from_uuid(uuid::Uuid::new_v5(
                    &attempt.id.as_uuid(),
                    b"restart-settlement",
                )),
                job_created_at: turn.created_at,
                bound: false,
            },
        };
        let at = job.as_ref().map_or(now, |job| now.max(job.updated_at));
        self.settle_tools_after_restart(&target, at)?;
        Ok(match turn.status {
            GenerationTurnStatus::Created | GenerationTurnStatus::CancellationRequested => {
                self.cancel_turn(&target, GenerationUsageEvidence::None, at)?;
                Settlement::Cancelled
            }
            GenerationTurnStatus::Recovering => {
                self.fail_turn(
                    &target,
                    GenerationFailureCode::RecoveryUnavailable,
                    GenerationUsageEvidence::None,
                    ConversationGenerationRunError::PreparationFailed {
                        code: GenerationFailureCode::RecoveryUnavailable,
                    }
                    .to_string(),
                    at,
                )?;
                Settlement::Failed
            }
            _ => {
                self.interrupt_attempt(&target, GenerationUsageEvidence::None, true, at)?;
                Settlement::Interrupted
            }
        })
    }

    /// Ends a queued or unclaimed cancelling generation job as cancelled;
    /// any other job is returned unchanged.
    pub fn cancel_job_after_restart(
        &self,
        job: JobSnapshot,
        now: TimestampMillis,
    ) -> Result<JobSnapshot, ConversationGenerationDispatchError> {
        let job = match job.state {
            JobState::Queued => {
                self.jobs
                    .append_and_transition(JobMutation::RequestCancellation {
                        id: job.id,
                        reason: CancellationReason::Recovery,
                        at: now.max(job.updated_at),
                    })?
            }
            _ => job,
        };
        if job.state != JobState::CancellationRequested || job.claim.is_some() {
            return Ok(job);
        }
        Ok(self
            .jobs
            .append_and_transition(JobMutation::FinishQueuedCancellation {
                id: job.id,
                at: now.max(job.updated_at),
            })?)
    }

    fn settle_tools_after_restart(
        &self,
        work: &GenerationWorkTarget,
        at: TimestampMillis,
    ) -> Result<(), ConversationGenerationDispatchError> {
        let transitions = self
            .conversations
            .list_tool_executions(work.conversation_id, work.turn_id, work.attempt_id)?
            .into_iter()
            .filter_map(|execution| {
                let next = match execution.status {
                    ToolExecutionStatus::Running => ToolExecutionStatus::Interrupted,
                    ToolExecutionStatus::Requested | ToolExecutionStatus::Validated => {
                        ToolExecutionStatus::Cancelled
                    }
                    _ => return None,
                };
                Some(ToolExecutionTransition {
                    id: execution.id,
                    expected_revision: execution.revision,
                    next,
                    output: None,
                    failure: None,
                })
            })
            .collect::<Vec<_>>();
        if !transitions.is_empty() {
            self.conversations
                .transition_tool_execution_batch(&transitions, at)?;
        }
        Ok(())
    }

    fn interrupt_attempt(
        &self,
        work: &GenerationWorkTarget,
        evidence: GenerationUsageEvidence,
        tools_settled: bool,
        at: TimestampMillis,
    ) -> Result<(), ConversationGenerationDispatchError> {
        let (conversation_revision, turn, attempt) = self.current(work)?;
        if attempt.status == GenerationAttemptStatus::Interrupted {
            return Ok(());
        }
        if is_terminal_attempt(attempt.status) {
            return Err(ConversationGenerationDispatchError::InvalidWork {
                reason: "attempt already ended",
            });
        }
        if !tools_settled {
            let executions = self.conversations.list_tool_executions(
                work.conversation_id,
                work.turn_id,
                work.attempt_id,
            )?;
            let active = executions
                .iter()
                .skip_while(|execution| execution.status == ToolExecutionStatus::Succeeded)
                .collect::<Vec<_>>();
            if !active.is_empty() {
                if active
                    .iter()
                    .all(|execution| execution.status == ToolExecutionStatus::Running)
                {
                    self.conversations.transition_tool_execution_batch(
                        &active
                            .iter()
                            .map(|execution| ToolExecutionTransition {
                                id: execution.id,
                                expected_revision: execution.revision,
                                next: ToolExecutionStatus::Interrupted,
                                output: None,
                                failure: None,
                            })
                            .collect::<Vec<_>>(),
                        at,
                    )?;
                } else if !active
                    .iter()
                    .all(|execution| execution.status == ToolExecutionStatus::Interrupted)
                {
                    return Err(ConversationGenerationDispatchError::InvalidWork {
                        reason: "active tool executions are not all interrupted",
                    });
                }
            }
        }
        let usage_event_id = self.attempt_usage_event(
            work,
            &turn,
            &attempt,
            evidence,
            UsageOutcome::Interrupted,
            Some(ConversationGenerationRunError::Pending { evidence }.to_string()),
        )?;
        self.conversations.interrupt_generation(
            work.turn_id,
            work.attempt_id,
            conversation_revision,
            turn.revision,
            &operation_token(
                work.conversation_id,
                work.turn_id,
                work.attempt_id,
                work.job_id,
                ConversationGenerationOperation::Interrupt,
            ),
            usage_event_id,
            at,
        )?;
        Ok(())
    }

    fn interrupt_and_recover(
        &self,
        work: &ConversationGenerationClaimedWork,
        evidence: GenerationUsageEvidence,
        at: TimestampMillis,
    ) -> Result<(GenerationAttemptId, JobSnapshot), ConversationGenerationDispatchError> {
        let token = |operation| {
            operation_token(
                work.conversation_id,
                work.turn_id,
                work.attempt_id,
                work.handle.id(),
                operation,
            )
        };
        self.interrupt_attempt(&work.target(), evidence, false, at)?;
        let (conversation_revision, turn, _) = self.current(&work.target())?;
        let child_attempt_id = if turn.status == GenerationTurnStatus::Interrupted {
            self.conversations
                .recover_generation(
                    work.turn_id,
                    work.attempt_id,
                    conversation_revision,
                    turn.revision,
                    &token(ConversationGenerationOperation::Recover),
                    at,
                )?
                .value
                .attempt
                .id
        } else {
            turn.attempts
                .iter()
                .find(|candidate| candidate.parent_attempt_id == Some(work.attempt_id))
                .map(|candidate| candidate.id)
                .ok_or(ConversationGenerationDispatchError::InvalidWork {
                    reason: "no child attempt follows the interrupted attempt",
                })?
        };
        let admission = self.admit(work.conversation_id, work.turn_id, child_attempt_id, at)?;
        Ok((child_attempt_id, admission.job))
    }
}

/// The job `admit` creates for an attempt before attaching it.
pub(crate) fn attempt_job_spec(
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    attempt_id: GenerationAttemptId,
) -> Result<JobSpec, ConversationGenerationDispatchError> {
    let subject = JobSubject::new(SubjectKind::Conversation, conversation_id.to_string()).map_err(
        |error| {
            tracing::warn!(%error, "conversation generation job subject is invalid");
            ConversationGenerationDispatchError::InvalidWork {
                reason: "the conversation id is not a valid job subject",
            }
        },
    )?;
    Ok(JobSpec::new(
        JobKind::ConversationGeneration,
        subject,
        OutcomeRef::GenerationTurn(turn_id),
    )
    .with_idempotency_key(attempt_job_idempotency_key(turn_id, attempt_id))
    .with_resources(vec![
        ResourceClass::Network,
        ResourceClass::ModelLoad,
        ResourceClass::DiskRead,
        ResourceClass::DiskWrite,
        ResourceClass::Cpu,
    ])
    .with_priority(JobPriority::Interactive)
    .with_policies(RecoveryPolicy::Restart, CancellationPolicy::Cooperative))
}

/// Whether `job` is the job `admit` created for a live attempt of `turn`
/// that has not been attached to it yet.
pub(crate) fn awaits_attach(turn: &GenerationTurn, job: &JobSnapshot) -> bool {
    turn.attempts.iter().any(|attempt| {
        let key = attempt_job_idempotency_key(turn.id, attempt.id);
        !is_terminal_attempt(attempt.status)
            && attempt.job_id.is_none()
            && attempt.job_idempotency_key == key
            && job.idempotency_key.as_ref() == Some(&key)
    })
}

const fn is_terminal_attempt(status: GenerationAttemptStatus) -> bool {
    matches!(
        status,
        GenerationAttemptStatus::Succeeded
            | GenerationAttemptStatus::Failed
            | GenerationAttemptStatus::Cancelled
            | GenerationAttemptStatus::Interrupted
    )
}

fn job_error(code: GenerationFailureCode) -> JobError {
    let (job_code, retryable, message) = match code {
        GenerationFailureCode::ProviderUnavailable | GenerationFailureCode::TimedOut => (
            JobErrorCode::ResourceUnavailable,
            true,
            "conversation-generation-provider-unavailable",
        ),
        GenerationFailureCode::ProviderRejected => (
            JobErrorCode::WorkerFailed,
            false,
            "conversation-generation-provider-rejected",
        ),
        GenerationFailureCode::EmptyOutput => (
            JobErrorCode::WorkerFailed,
            false,
            "conversation-generation-empty-output",
        ),
        GenerationFailureCode::InvalidConversation
        | GenerationFailureCode::MissingModel
        | GenerationFailureCode::ContextUnavailable
        | GenerationFailureCode::SpeakerUnavailable => (
            JobErrorCode::InvalidInput,
            false,
            "conversation-generation-invalid-input",
        ),
        GenerationFailureCode::Cancelled => (
            JobErrorCode::Cancelled,
            false,
            "conversation-generation-cancelled",
        ),
        GenerationFailureCode::RecoveryUnavailable => (
            JobErrorCode::WorkerFailed,
            false,
            "conversation-generation-recovery-unavailable",
        ),
        GenerationFailureCode::EmbeddingUnavailable => (
            JobErrorCode::CapabilityUnavailable,
            false,
            crate::EMBEDDING_UNAVAILABLE_JOB_ERROR,
        ),
        GenerationFailureCode::Internal => (
            JobErrorCode::WorkerFailed,
            false,
            "conversation-generation-internal",
        ),
    };
    JobError::new(job_code, retryable, message).expect("constant job error is valid")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FinalizationContext {
    usage_snapshot: lettuce_conversations::UsageRecordSnapshot,
    conversation_id: ConversationId,
    expected_conversation_revision: lettuce_types::Revision,
    expected_turn_revision: lettuce_types::Revision,
    operation: OperationToken,
    model: ModelSelectionSnapshot,
    usage_recorded_at: TimestampMillis,
    finalized_at: TimestampMillis,
    scene_follow_up: Option<lettuce_conversations::SceneFollowUpDraft>,
}

fn validate_finalization_identity(
    attempt: &GenerationAttempt,
    profile: &ResolvedInferenceProfile,
    model: &ModelSelectionSnapshot,
) -> Result<(), ConversationGenerationRunError> {
    attempt.validate()?;
    model.validate()?;
    let chat = &profile.chat_profile;
    if !matches!(
        attempt.status,
        GenerationAttemptStatus::Running | GenerationAttemptStatus::Succeeded
    ) || model.source_id != chat.model_profile_id
        || model.source_revision != chat.model_revision
        || model.provider_account_id != chat.provider_account_id
        || model.provider_account_revision != chat.provider_account_revision
        || model.provider_protocol != chat.provider_protocol
        || model.external_model_id != chat.external_model_id
    {
        return Err(ConversationGenerationRunError::InvalidWork {
            reason: "the resolved model differs from the live chat profile",
        });
    }
    Ok(())
}

fn aggregate_usage(
    usages: &[Option<lettuce_conversations::InferenceUsage>],
) -> Option<lettuce_conversations::UsageCounters> {
    if usages.is_empty() {
        return Some(lettuce_conversations::UsageCounters::Unavailable(
            lettuce_conversations::UsageUnavailableReason::NotAdmitted,
        ));
    }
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
    for usage in usages {
        let Some(usage) = usage else {
            return Some(lettuce_conversations::UsageCounters::Unavailable(
                lettuce_conversations::UsageUnavailableReason::ProviderOmitted,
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
        input_tokens = input_tokens.checked_add(usage.input_tokens)?;
        output_tokens = output_tokens.checked_add(usage.output_tokens)?;
    }
    Some(lettuce_conversations::UsageCounters::Known(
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

#[cfg(test)]
mod tests {
    use lettuce_conversations::{
        InferenceUsage, ProviderReportedCost, UsageCounters, UsageUnavailableReason,
    };

    use super::aggregate_usage;

    #[test]
    fn a_failed_reply_records_the_providers_own_message() {
        let failed = |message: Option<&str>| super::ConversationGenerationRunError::Provider {
            error: lettuce_conversations::PortError::Provider(
                lettuce_conversations::ProviderFailure {
                    kind: lettuce_conversations::ProviderFailureKind::RequestRejected,
                    status: 402,
                    code: Some("no_credits".into()),
                    message: message.map(Into::into),
                    request_id: None,
                },
            ),
            evidence: super::GenerationUsageEvidence::None,
        };
        assert_eq!(
            failed(Some("Add credits to continue.")).usage_message(),
            "Add credits to continue. (HTTP 402, no_credits)"
        );
        assert!(
            !failed(Some("private provider text"))
                .to_string()
                .contains("private provider text")
        );
        assert!(failed(None).usage_message().contains("HTTP 402"));
    }

    #[test]
    fn usage_aggregation_never_invents_missing_provider_counters() {
        assert_eq!(
            aggregate_usage(&[
                Some(InferenceUsage {
                    image_tokens: None,
                    audio_tokens: None,
                    total_tokens: None,
                    provider_reported_cost: ProviderReportedCost::new(0.125),
                    cache_write_tokens: Some(3),
                    web_search_requests: Some(0),
                    cached_input_tokens: Some(2),
                    reasoning_tokens: Some(1),
                    input_tokens: 10,
                    output_tokens: 2,
                }),
                Some(InferenceUsage {
                    image_tokens: None,
                    audio_tokens: None,
                    total_tokens: None,
                    provider_reported_cost: ProviderReportedCost::new(0.25),
                    cache_write_tokens: Some(2),
                    web_search_requests: None,
                    cached_input_tokens: Some(0),
                    reasoning_tokens: None,
                    input_tokens: 7,
                    output_tokens: 3,
                }),
            ]),
            Some(UsageCounters::Known(InferenceUsage {
                image_tokens: None,
                audio_tokens: None,
                total_tokens: None,
                provider_reported_cost: ProviderReportedCost::new(0.375),
                cache_write_tokens: Some(5),
                web_search_requests: None,
                cached_input_tokens: Some(2),
                reasoning_tokens: None,
                input_tokens: 17,
                output_tokens: 5,
            }))
        );
        assert_eq!(
            aggregate_usage(&[None]),
            Some(UsageCounters::Unavailable(
                UsageUnavailableReason::ProviderOmitted
            ))
        );
        assert_eq!(
            aggregate_usage(&[]),
            Some(UsageCounters::Unavailable(
                UsageUnavailableReason::NotAdmitted
            ))
        );
        let huge = InferenceUsage {
            image_tokens: None,
            audio_tokens: None,
            total_tokens: None,
            provider_reported_cost: None,
            cache_write_tokens: None,
            web_search_requests: None,
            cached_input_tokens: None,
            reasoning_tokens: None,
            input_tokens: u64::MAX,
            output_tokens: 0,
        };
        assert_eq!(aggregate_usage(&[Some(huge.clone()), Some(huge)]), None);
    }

    #[test]
    fn usage_aggregation_keeps_reported_totals_and_modalities() {
        let usage = |image, audio, total, input, output| InferenceUsage {
            image_tokens: image,
            audio_tokens: audio,
            total_tokens: total,
            provider_reported_cost: None,
            cache_write_tokens: None,
            web_search_requests: None,
            cached_input_tokens: None,
            reasoning_tokens: None,
            input_tokens: input,
            output_tokens: output,
        };
        let Some(UsageCounters::Known(combined)) = aggregate_usage(&[
            Some(usage(Some(4), Some(1), Some(30), 10, 5)),
            Some(usage(Some(2), None, None, 7, 3)),
        ]) else {
            panic!("known usage");
        };
        assert_eq!(combined.image_tokens, Some(6));
        assert_eq!(combined.audio_tokens, None);
        assert_eq!(combined.total_tokens, Some(40));
        let Some(UsageCounters::Known(unreported)) = aggregate_usage(&[
            Some(usage(None, None, None, 10, 5)),
            Some(usage(None, None, None, 7, 3)),
        ]) else {
            panic!("known usage");
        };
        assert_eq!(unreported.total_tokens, None);
        assert_eq!(unreported.effective_total_tokens(), 25);
    }
}
