use lettuce_companions::{CompanionTurnEffectRepository, CompanionTurnEffectRepositoryError};
use lettuce_conversations::{
    ConversationReader, ConversationRepositoryError, MessageRole, MessageVisibility,
};
use lettuce_jobs::{
    CancellationPolicy, IdempotencyKey, JobKind, JobPriority, JobQuery, JobSnapshot, JobSpec,
    JobStore, JobSubject, OutcomeRef, RecoveryPolicy, ResourceClass, StoreError, SubjectKind,
};
use lettuce_memory::{
    DynamicMemoryApprovalRepository, DynamicMemoryRunMode, MemoryRepositoryError,
};
use lettuce_types::{
    ConversationBranchId, ConversationId, MessageId, ModelProfileId, OperationId, PageLimit,
    PageRequest, TimestampMillis,
};

pub const MAX_COMPANION_POST_TURN_EFFECTS: u16 = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CompanionMemoryWindowSelection {
    Automatic,
    Recent,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(from = "StoredMemorySource")]
pub enum PostTurnMemorySource {
    Messages(Vec<(MessageId, MessageRole)>),
}

/// Jobs admitted before the message-based queue stored whole turn effects; only their messages matter.
#[derive(serde::Deserialize)]
enum StoredMemorySource {
    CompanionEffects {
        effects: Vec<StoredEffectMessages>,
        source_effect_offset: usize,
    },
    Messages(Vec<(MessageId, MessageRole)>),
}

#[derive(serde::Deserialize)]
struct StoredEffectMessages {
    user_message_id: Option<MessageId>,
    assistant_message_id: MessageId,
}

impl From<StoredMemorySource> for PostTurnMemorySource {
    fn from(stored: StoredMemorySource) -> Self {
        match stored {
            StoredMemorySource::Messages(messages) => Self::Messages(messages),
            StoredMemorySource::CompanionEffects {
                effects,
                source_effect_offset,
            } => Self::Messages(
                effects
                    .into_iter()
                    .skip(source_effect_offset)
                    .flat_map(|effect| {
                        effect
                            .user_message_id
                            .map(|id| (id, MessageRole::User))
                            .into_iter()
                            .chain([(effect.assistant_message_id, MessageRole::Assistant)])
                    })
                    .collect(),
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionPostTurnMemoryBatch {
    pub conversation_id: ConversationId,
    pub branch_id: ConversationBranchId,
    pub idempotency_key: IdempotencyKey,
    pub summary_message_interval: u32,
    pub window_selection: CompanionMemoryWindowSelection,
    pub unsummarized_message_count: u64,
    pub source: PostTurnMemorySource,
    pub selected_model_profile_id: Option<ModelProfileId>,
    pub update_dynamic_memory_model_on_success: bool,
    #[serde(default)]
    pub chain_follow_up: bool,
}

impl CompanionPostTurnMemoryBatch {
    #[must_use]
    pub fn source_messages(&self) -> Option<Vec<(MessageId, MessageRole)>> {
        let PostTurnMemorySource::Messages(messages) = &self.source;
        let unique = messages
            .iter()
            .map(|(id, _)| *id)
            .collect::<std::collections::HashSet<_>>();
        (!messages.is_empty() && unique.len() == messages.len()).then(|| messages.clone())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompanionPostTurnMemoryAdmission {
    pub batch: CompanionPostTurnMemoryBatch,
    pub job: JobSnapshot,
    pub created: bool,
}

#[derive(Debug, Clone)]
pub struct MemoryControlOperation {
    pub command: String,
    pub key: String,
    pub digest: String,
    pub at: TimestampMillis,
}

pub trait MemoryAdmissionStore: JobStore {
    fn admit_memory_batch(
        &self,
        spec: JobSpec,
        batch: CompanionPostTurnMemoryBatch,
    ) -> Result<CompanionPostTurnMemoryAdmission, StoreError>;
    fn admit_controlled_memory_batch(
        &self,
        spec: JobSpec,
        batch: CompanionPostTurnMemoryBatch,
        operation: &MemoryControlOperation,
    ) -> Result<CompanionPostTurnMemoryAdmission, StoreError> {
        let _ = (spec, batch, operation);
        Err(StoreError::InvalidData {
            reason: "this store does not admit memory jobs".to_owned(),
        })
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FrozenMemoryAdmission {
    pub version: u32,
    pub batch: CompanionPostTurnMemoryBatch,
}

pub(crate) fn decode_memory_admission(
    detail: serde_json::Value,
) -> Result<CompanionPostTurnMemoryBatch, StoreError> {
    let frozen: FrozenMemoryAdmission =
        serde_json::from_value(detail).map_err(|error| StoreError::InvalidData {
            reason: format!("frozen memory admission could not be decoded: {error}"),
        })?;
    if frozen.version != 1 || frozen.batch.source_messages().is_none() {
        return Err(StoreError::InvalidData {
            reason: "frozen memory admission has an unknown version or no source messages"
                .to_owned(),
        });
    }
    Ok(frozen.batch)
}

impl MemoryAdmissionStore for lettuce_database::Database {
    fn admit_memory_batch(
        &self,
        spec: JobSpec,
        batch: CompanionPostTurnMemoryBatch,
    ) -> Result<CompanionPostTurnMemoryAdmission, StoreError> {
        admit_database_memory_batch(self, spec, batch, None)
    }

    fn admit_controlled_memory_batch(
        &self,
        spec: JobSpec,
        batch: CompanionPostTurnMemoryBatch,
        operation: &MemoryControlOperation,
    ) -> Result<CompanionPostTurnMemoryAdmission, StoreError> {
        admit_database_memory_batch(self, spec, batch, Some(operation))
    }
}

fn admit_database_memory_batch(
    database: &lettuce_database::Database,
    spec: JobSpec,
    batch: CompanionPostTurnMemoryBatch,
    operation: Option<&MemoryControlOperation>,
) -> Result<CompanionPostTurnMemoryAdmission, StoreError> {
    if batch.source_messages().is_none() || batch.summary_message_interval == 0 {
        return Err(StoreError::InvalidData {
            reason: "memory batch has no source messages or a zero summary interval".to_owned(),
        });
    }
    let key = batch.idempotency_key.as_str().to_owned();
    let conversation_id = batch.conversation_id;
    let branch_id = batch.branch_id;
    let detail =
        serde_json::to_value(FrozenMemoryAdmission { version: 1, batch }).map_err(|error| {
            StoreError::InvalidData {
                reason: format!("memory admission could not be encoded: {error}"),
            }
        })?;
    let admitted = database.admit_memory_job_with_api_receipt(
        conversation_id,
        branch_id,
        spec,
        &key,
        &key,
        &detail,
        operation.map(|op| {
            (
                op.command.as_str(),
                op.key.as_str(),
                op.digest.as_str(),
                op.at,
            )
        }),
    )?;
    let stored = database
        .job_detail(admitted.job.id)
        .map_err(|error| StoreError::Storage {
            reason: error.to_string(),
        })?
        .ok_or_else(|| StoreError::InvalidData {
            reason: "admitted memory job has no stored detail".to_owned(),
        })?;
    let batch = decode_memory_admission(stored.detail)?;
    if operation.is_none() && batch.idempotency_key.as_str() != key {
        return Err(StoreError::InvalidData {
            reason: "stored memory admission has a different idempotency key".to_owned(),
        });
    }
    Ok(CompanionPostTurnMemoryAdmission {
        batch,
        job: admitted.job,
        created: admitted.created,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CompanionPostTurnMemoryAdmissionError {
    #[error("companion effect discovery failed: {0:?}")]
    Effects(CompanionTurnEffectRepositoryError),
    #[error("companion effect batch is invalid: {reason}")]
    InvalidBatch { reason: String },
    #[error("post-turn memory job admission failed: {0}")]
    Jobs(StoreError),
    #[error("dynamic memory approval persistence failed: {0}")]
    Approval(MemoryRepositoryError),
    #[error("conversation lookup failed: {0}")]
    Conversation(ConversationRepositoryError),
    #[error("conversation memory lookup failed: {0}")]
    Memory(MemoryRepositoryError),
    #[error("a memory cycle is already running for this conversation")]
    CycleInProgress,
}

/// Failed memory cycles in a row after which a branch waits for a manual run.
const MAX_AUTOMATIC_FAILED_CYCLES: u32 = 3;

#[derive(Debug)]
pub struct CompanionPostTurnMemoryAdmissionCoordinator<'a, R: ?Sized, J: ?Sized> {
    effects: &'a R,
    jobs: &'a J,
    operation: Option<&'a MemoryControlOperation>,
}

impl<
    'a,
    R: CompanionTurnEffectRepository + DynamicMemoryApprovalRepository + ?Sized,
    J: MemoryAdmissionStore + ?Sized,
> CompanionPostTurnMemoryAdmissionCoordinator<'a, R, J>
{
    #[must_use]
    pub const fn new(effects: &'a R, jobs: &'a J) -> Self {
        Self {
            effects,
            jobs,
            operation: None,
        }
    }

    pub(crate) fn with_operation(mut self, operation: &'a MemoryControlOperation) -> Self {
        self.operation = Some(operation);
        self
    }

    pub fn skip_pending_approval(
        &self,
        conversation_id: ConversationId,
        now: TimestampMillis,
    ) -> Result<
        Option<lettuce_memory::DynamicMemoryPendingApproval>,
        CompanionPostTurnMemoryAdmissionError,
    > {
        let branch_id = self
            .effects
            .active_branch_for_conversation(conversation_id)
            .map_err(CompanionPostTurnMemoryAdmissionError::Effects)?;
        self.effects
            .skip_dynamic_memory_pending_approval(conversation_id, branch_id, now)
            .map_err(CompanionPostTurnMemoryAdmissionError::Approval)
    }

    pub fn pending_approval_count(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<u64>, CompanionPostTurnMemoryAdmissionError> {
        let branch_id = self
            .effects
            .active_branch_for_conversation(conversation_id)
            .map_err(CompanionPostTurnMemoryAdmissionError::Effects)?;
        Ok(self
            .effects
            .get_dynamic_memory_pending_approval(conversation_id, branch_id)
            .map_err(CompanionPostTurnMemoryAdmissionError::Approval)?
            .filter(|approval| approval.pending)
            .map(|approval| approval.prompted_message_count))
    }

    /// A forced cycle for plain conversations: the run mode is ignored, and
    /// the window covers every unsummarized message (or the most recent
    /// interval-sized slice when fewer than an interval remain, already
    /// summarized messages included, even when nothing is new).
    pub fn trigger_plain_and_admit(
        &self,
        conversation_id: ConversationId,
        summary_message_interval: u32,
        selected_model_profile_id: Option<ModelProfileId>,
        update_dynamic_memory_model_on_success: bool,
    ) -> Result<Option<CompanionPostTurnMemoryAdmission>, CompanionPostTurnMemoryAdmissionError>
    where
        R: ConversationReader
            + lettuce_memory::MemoryRepository
            + lettuce_memory::MemorySummaryRepository,
    {
        self.trigger_recent_messages_and_admit(
            conversation_id,
            summary_message_interval,
            selected_model_profile_id,
            update_dynamic_memory_model_on_success,
            false,
        )
    }

    pub fn trigger_remaining_plain_and_admit(
        &self,
        conversation_id: ConversationId,
        summary_message_interval: u32,
        selected_model_profile_id: Option<ModelProfileId>,
        update_dynamic_memory_model_on_success: bool,
    ) -> Result<Option<CompanionPostTurnMemoryAdmission>, CompanionPostTurnMemoryAdmissionError>
    where
        R: ConversationReader
            + lettuce_memory::MemoryRepository
            + lettuce_memory::MemorySummaryRepository,
    {
        self.trigger_recent_messages_and_admit(
            conversation_id,
            summary_message_interval,
            selected_model_profile_id,
            update_dynamic_memory_model_on_success,
            true,
        )
    }

    fn trigger_recent_messages_and_admit(
        &self,
        conversation_id: ConversationId,
        summary_message_interval: u32,
        selected_model_profile_id: Option<ModelProfileId>,
        update_dynamic_memory_model_on_success: bool,
        unsummarized_only: bool,
    ) -> Result<Option<CompanionPostTurnMemoryAdmission>, CompanionPostTurnMemoryAdmissionError>
    where
        R: ConversationReader
            + lettuce_memory::MemoryRepository
            + lettuce_memory::MemorySummaryRepository,
    {
        let interval = usize::try_from(summary_message_interval)
            .ok()
            .filter(|interval| *interval >= 1)
            .ok_or(CompanionPostTurnMemoryAdmissionError::InvalidBatch {
                reason: "summary message interval is zero or does not fit in usize".to_owned(),
            })?;
        let branch_id = ConversationReader::get(self.effects, conversation_id)
            .map_err(CompanionPostTurnMemoryAdmissionError::Conversation)?
            .conversation
            .active_branch_id;
        let messages = visible_dialogue(self.effects, conversation_id, branch_id)?;
        let space = lettuce_memory::MemoryRepository::get_for_branch(
            self.effects,
            conversation_id,
            branch_id,
        )
        .map_err(CompanionPostTurnMemoryAdmissionError::Memory)?
        .ok_or(CompanionPostTurnMemoryAdmissionError::InvalidBatch {
            reason: "the conversation has no memory space for the branch".to_owned(),
        })?;
        let cursor = lettuce_memory::MemorySummaryRepository::summary_cursor(
            self.effects,
            space.id,
            conversation_id,
            branch_id,
        )
        .map_err(CompanionPostTurnMemoryAdmissionError::Memory)?;
        let cursor = usize::try_from(cursor).map_err(|_| {
            CompanionPostTurnMemoryAdmissionError::InvalidBatch {
                reason: "memory summary cursor does not fit in usize".to_owned(),
            }
        })?;
        if messages.is_empty() {
            self.effects
                .clear_dynamic_memory_pending_approval(conversation_id, branch_id)
                .map_err(CompanionPostTurnMemoryAdmissionError::Approval)?;
            return Ok(None);
        }
        let unsummarized = messages.len().saturating_sub(cursor);
        if unsummarized_only && unsummarized == 0 {
            return Ok(None);
        }
        let unsummarized_message_count = u64::try_from(unsummarized).map_err(|_| {
            CompanionPostTurnMemoryAdmissionError::InvalidBatch {
                reason: "unsummarized message count does not fit in u64".to_owned(),
            }
        })?;
        let max_cycle = interval.saturating_mul(2);
        let (window_selection, source_messages) = if unsummarized > max_cycle {
            (
                CompanionMemoryWindowSelection::Automatic,
                messages[cursor..cursor + max_cycle].to_vec(),
            )
        } else if unsummarized_only {
            (
                CompanionMemoryWindowSelection::Automatic,
                messages[cursor..].to_vec(),
            )
        } else {
            let source_count = unsummarized.max(interval).min(messages.len());
            (
                CompanionMemoryWindowSelection::Recent,
                messages[messages.len() - source_count..].to_vec(),
            )
        };
        let admitted = self.admit_selected(
            conversation_id,
            branch_id,
            summary_message_interval,
            window_selection,
            CompanionMemoryWindowSelection::Recent,
            unsummarized_message_count,
            PostTurnMemorySource::Messages(source_messages),
            None,
            selected_model_profile_id,
            update_dynamic_memory_model_on_success,
        )?;
        self.effects
            .clear_dynamic_memory_pending_approval(conversation_id, branch_id)
            .map_err(CompanionPostTurnMemoryAdmissionError::Approval)?;
        admitted
            .map(Some)
            .ok_or(CompanionPostTurnMemoryAdmissionError::CycleInProgress)
    }

    pub fn admit_plain_after_turn(
        &self,
        conversation_id: ConversationId,
        summary_message_interval: u32,
        run_mode: DynamicMemoryRunMode,
        now: TimestampMillis,
    ) -> Result<Option<CompanionPostTurnMemoryAdmission>, CompanionPostTurnMemoryAdmissionError>
    where
        R: ConversationReader
            + lettuce_memory::MemoryRepository
            + lettuce_memory::MemorySummaryRepository,
    {
        let branch_id = ConversationReader::get(self.effects, conversation_id)
            .map_err(CompanionPostTurnMemoryAdmissionError::Conversation)?
            .conversation
            .active_branch_id;
        self.admit_plain_for_branch(
            conversation_id,
            branch_id,
            summary_message_interval,
            run_mode,
            now,
        )
    }

    pub(crate) fn admit_plain_for_branch(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        summary_message_interval: u32,
        run_mode: DynamicMemoryRunMode,
        now: TimestampMillis,
    ) -> Result<Option<CompanionPostTurnMemoryAdmission>, CompanionPostTurnMemoryAdmissionError>
    where
        R: ConversationReader
            + lettuce_memory::MemoryRepository
            + lettuce_memory::MemorySummaryRepository,
    {
        let interval = usize::try_from(summary_message_interval)
            .ok()
            .filter(|interval| *interval >= 1)
            .ok_or(CompanionPostTurnMemoryAdmissionError::InvalidBatch {
                reason: "summary message interval is zero or does not fit in usize".to_owned(),
            })?;
        if run_mode == DynamicMemoryRunMode::Manual {
            return Ok(None);
        }
        let messages = visible_dialogue(self.effects, conversation_id, branch_id)?;
        if !messages
            .iter()
            .any(|(_, role)| *role == MessageRole::Assistant)
        {
            return Ok(None);
        }
        let space = lettuce_memory::MemoryRepository::get_for_branch(
            self.effects,
            conversation_id,
            branch_id,
        )
        .map_err(CompanionPostTurnMemoryAdmissionError::Memory)?
        .ok_or(CompanionPostTurnMemoryAdmissionError::InvalidBatch {
            reason: "the conversation has no memory space for the branch".to_owned(),
        })?;
        let cursor = lettuce_memory::MemorySummaryRepository::summary_cursor(
            self.effects,
            space.id,
            conversation_id,
            branch_id,
        )
        .map_err(CompanionPostTurnMemoryAdmissionError::Memory)?;
        let cursor = usize::try_from(cursor).map_err(|_| {
            CompanionPostTurnMemoryAdmissionError::InvalidBatch {
                reason: "memory summary cursor does not fit in usize".to_owned(),
            }
        })?;
        let unsummarized = messages.len().saturating_sub(cursor);
        if unsummarized < interval {
            return Ok(None);
        }
        let unsummarized_message_count = u64::try_from(unsummarized).map_err(|_| {
            CompanionPostTurnMemoryAdmissionError::InvalidBatch {
                reason: "unsummarized message count does not fit in u64".to_owned(),
            }
        })?;
        if run_mode == DynamicMemoryRunMode::AskFirst {
            self.effects
                .prompt_dynamic_memory_if_due(
                    conversation_id,
                    branch_id,
                    unsummarized_message_count,
                    summary_message_interval,
                    now,
                )
                .map_err(CompanionPostTurnMemoryAdmissionError::Approval)?;
            return Ok(None);
        }
        // After repeated failures only a manual run tries again, so a broken window cannot cost a call per turn.
        if lettuce_memory::MemorySummaryRepository::failed_cycles_since_success(
            self.effects,
            conversation_id,
            branch_id,
        )
        .map_err(CompanionPostTurnMemoryAdmissionError::Memory)?
            >= MAX_AUTOMATIC_FAILED_CYCLES
        {
            return Ok(None);
        }
        let chunk_size = unsummarized.min(interval.saturating_mul(2));
        let admitted = self.admit_selected(
            conversation_id,
            branch_id,
            summary_message_interval,
            CompanionMemoryWindowSelection::Automatic,
            CompanionMemoryWindowSelection::Automatic,
            unsummarized_message_count,
            PostTurnMemorySource::Messages(messages[cursor..cursor + chunk_size].to_vec()),
            None,
            None,
            false,
        )?;
        if admitted.is_some() {
            self.effects
                .clear_dynamic_memory_pending_approval(conversation_id, branch_id)
                .map_err(CompanionPostTurnMemoryAdmissionError::Approval)?;
        }
        Ok(admitted)
    }

    #[allow(clippy::too_many_arguments)]
    fn admit_selected(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        summary_message_interval: u32,
        window_selection: CompanionMemoryWindowSelection,
        key_window_selection: CompanionMemoryWindowSelection,
        unsummarized_message_count: u64,
        source: PostTurnMemorySource,
        rewind_operation_id: Option<OperationId>,
        selected_model_profile_id: Option<ModelProfileId>,
        update_dynamic_memory_model_on_success: bool,
    ) -> Result<Option<CompanionPostTurnMemoryAdmission>, CompanionPostTurnMemoryAdmissionError>
    {
        let PostTurnMemorySource::Messages(messages) = &source;
        if messages.is_empty()
            || (window_selection == CompanionMemoryWindowSelection::Automatic
                && unsummarized_message_count == 0)
        {
            return Err(CompanionPostTurnMemoryAdmissionError::InvalidBatch { reason: "source is empty, its effect offset is out of range, or an automatic window has no unsummarized messages".to_owned() });
        }
        let idempotency_key = batch_idempotency_key(
            conversation_id,
            branch_id,
            summary_message_interval,
            key_window_selection,
            rewind_operation_id,
            selected_model_profile_id,
            update_dynamic_memory_model_on_success,
            &source,
        )?;
        let subject = job_spec(conversation_id, idempotency_key.clone())?.subject;
        let mut jobs = Vec::new();
        let mut cursor = None;
        loop {
            let page = self
                .jobs
                .list(JobQuery {
                    state: None,
                    kind: Some(JobKind::MemoryExtraction),
                    subject: Some(subject.id.clone()),
                    page: PageRequest {
                        cursor: cursor.take(),
                        limit: PageLimit::new(200),
                    },
                })
                .map_err(CompanionPostTurnMemoryAdmissionError::Jobs)?;
            jobs.extend(page.items);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        let mut idempotency_key = idempotency_key;
        let forced = key_window_selection == CompanionMemoryWindowSelection::Recent;
        while let Some(ended) = jobs.iter().find(|job| {
            job.idempotency_key.as_ref() == Some(&idempotency_key)
                && job.is_terminal()
                && (forced || job.state != lettuce_jobs::JobState::Succeeded)
        }) {
            if ended.state != lettuce_jobs::JobState::Succeeded
                && crate::jobs::job_recovery::failed_as_interrupted(ended)
            {
                return Ok(None);
            }
            idempotency_key = retry_idempotency_key(&idempotency_key, ended.id)?;
        }
        if jobs
            .into_iter()
            .any(|job| !job.is_terminal() && job.idempotency_key.as_ref() != Some(&idempotency_key))
        {
            return Ok(None);
        }
        let PostTurnMemorySource::Messages(messages) = &source;
        let covered = u64::try_from(messages.len()).unwrap_or(u64::MAX);
        let chain_follow_up = forced && unsummarized_message_count > covered;
        let batch = CompanionPostTurnMemoryBatch {
            conversation_id,
            branch_id,
            idempotency_key: idempotency_key.clone(),
            summary_message_interval,
            window_selection,
            unsummarized_message_count,
            source,
            selected_model_profile_id,
            update_dynamic_memory_model_on_success,
            chain_follow_up,
        };
        let spec = job_spec(conversation_id, idempotency_key)?;
        let result = match self.operation {
            Some(operation) => self
                .jobs
                .admit_controlled_memory_batch(spec, batch, operation),
            None => self.jobs.admit_memory_batch(spec, batch),
        };
        match result {
            Ok(admission) => Ok(Some(admission)),
            Err(StoreError::AlreadyActive) => Ok(None),
            Err(error) => Err(CompanionPostTurnMemoryAdmissionError::Jobs(error)),
        }
    }
}

fn visible_dialogue<R: ConversationReader + ?Sized>(
    conversations: &R,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
) -> Result<Vec<(MessageId, MessageRole)>, CompanionPostTurnMemoryAdmissionError> {
    let mut messages = Vec::new();
    let mut cursor = None;
    loop {
        let page = conversations
            .timeline_page(
                conversation_id,
                branch_id,
                &PageRequest {
                    cursor,
                    limit: PageLimit::new(200),
                },
            )
            .map_err(CompanionPostTurnMemoryAdmissionError::Conversation)?;
        messages.extend(
            page.items
                .iter()
                .filter(|item| {
                    item.message.visibility == MessageVisibility::Visible
                        && matches!(
                            item.message.role,
                            MessageRole::User | MessageRole::Assistant
                        )
                })
                .map(|item| (item.message.id, item.message.role)),
        );
        let Some(next) = page.next_cursor else {
            messages.reverse();
            return Ok(messages);
        };
        cursor = Some(next);
    }
}

#[allow(clippy::too_many_arguments)]
fn batch_idempotency_key(
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
    summary_message_interval: u32,
    window_selection: CompanionMemoryWindowSelection,
    rewind_operation_id: Option<OperationId>,
    selected_model_profile_id: Option<ModelProfileId>,
    update_dynamic_memory_model_on_success: bool,
    source: &PostTurnMemorySource,
) -> Result<IdempotencyKey, CompanionPostTurnMemoryAdmissionError> {
    let PostTurnMemorySource::Messages(messages) = source;
    let valid = !messages.is_empty();
    if !valid {
        return Err(CompanionPostTurnMemoryAdmissionError::InvalidBatch {
            reason: "batch source is empty or has effects of another conversation".to_owned(),
        });
    }
    let mut digest = blake3::Hasher::new();
    digest.update(conversation_id.to_string().as_bytes());
    digest.update(branch_id.to_string().as_bytes());
    digest.update(&summary_message_interval.to_le_bytes());
    digest.update(match window_selection {
        CompanionMemoryWindowSelection::Automatic => b"automatic",
        CompanionMemoryWindowSelection::Recent => b"recent",
    });
    digest.update(b"messages".as_slice());
    if let Some(operation_id) = rewind_operation_id {
        digest.update(operation_id.to_string().as_bytes());
    }
    if let Some(model_profile_id) = selected_model_profile_id {
        digest.update(model_profile_id.to_string().as_bytes());
    }
    digest.update(&[u8::from(update_dynamic_memory_model_on_success)]);
    for (message_id, _) in messages {
        digest.update(message_id.to_string().as_bytes());
    }
    IdempotencyKey::new(format!("companion-memory-{}", digest.finalize().to_hex())).map_err(
        |error| CompanionPostTurnMemoryAdmissionError::InvalidBatch {
            reason: format!("batch idempotency key is invalid: {error}"),
        },
    )
}

/// Key for retrying a window whose job failed or was cancelled.
fn retry_idempotency_key(
    key: &IdempotencyKey,
    ended: lettuce_types::JobId,
) -> Result<IdempotencyKey, CompanionPostTurnMemoryAdmissionError> {
    let mut digest = blake3::Hasher::new();
    digest.update(key.as_str().as_bytes());
    digest.update(ended.to_string().as_bytes());
    IdempotencyKey::new(format!("companion-memory-{}", digest.finalize().to_hex())).map_err(
        |error| CompanionPostTurnMemoryAdmissionError::InvalidBatch {
            reason: format!("batch idempotency key is invalid: {error}"),
        },
    )
}

pub(crate) fn job_spec(
    conversation_id: ConversationId,
    idempotency_key: IdempotencyKey,
) -> Result<JobSpec, CompanionPostTurnMemoryAdmissionError> {
    let subject = JobSubject::new(SubjectKind::Conversation, conversation_id.to_string()).map_err(
        |error| CompanionPostTurnMemoryAdmissionError::InvalidBatch {
            reason: format!("job subject is invalid: {error}"),
        },
    )?;
    Ok(JobSpec::new(
        JobKind::MemoryExtraction,
        subject,
        OutcomeRef::Conversation(conversation_id),
    )
    .with_idempotency_key(idempotency_key)
    .with_resources(vec![
        ResourceClass::Network,
        ResourceClass::ModelLoad,
        ResourceClass::DiskRead,
        ResourceClass::DiskWrite,
        ResourceClass::Cpu,
    ])
    .with_priority(JobPriority::Background)
    .with_policies(RecoveryPolicy::Restart, CancellationPolicy::Cooperative))
}

#[cfg(test)]
pub(crate) mod memory_job_test_store;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::memory_job_test_store::MemoryJobs as InMemoryJobStore;
    use lettuce_jobs::{
        CancellationReason, JobErrorCode, JobState, ResourceAvailability, WorkerId,
    };
    use lettuce_types::{MessageId, TimestampMillis};

    use super::*;

    fn batch() -> CompanionPostTurnMemoryBatch {
        let conversation_id = ConversationId::new();
        let source = PostTurnMemorySource::Messages(vec![
            (MessageId::new(), MessageRole::User),
            (MessageId::new(), MessageRole::Assistant),
        ]);
        CompanionPostTurnMemoryBatch {
            conversation_id,
            branch_id: ConversationBranchId::new(),
            idempotency_key: IdempotencyKey::new(format!("memory-{conversation_id}")).expect("key"),
            summary_message_interval: 1,
            window_selection: CompanionMemoryWindowSelection::Automatic,
            unsummarized_message_count: 2,
            source,
            selected_model_profile_id: None,
            update_dynamic_memory_model_on_success: false,
            chain_follow_up: false,
        }
    }

    fn claim(
        coordinator: &crate::CompanionMemoryDispatchCoordinator<
            '_,
            lettuce_database::Database,
            InMemoryJobStore,
        >,
        jobs: &InMemoryJobStore,
        batch: CompanionPostTurnMemoryBatch,
        at: i64,
    ) -> crate::CompanionMemoryClaimedWork {
        let spec = job_spec(batch.conversation_id, batch.idempotency_key.clone()).expect("spec");
        let admission = jobs.admit_memory_batch(spec, batch).expect("admit");
        coordinator
            .claim_admissions(
                vec![admission],
                WorkerId::new(),
                TimestampMillis::new(at),
                Duration::from_secs(60),
                &ResourceAvailability::all(),
            )
            .expect("claim")
            .remove(0)
    }

    #[test]
    fn a_job_stored_with_whole_turn_effects_is_read_as_its_messages() {
        let (user, assistant, skipped) = (MessageId::new(), MessageId::new(), MessageId::new());
        let source: PostTurnMemorySource = serde_json::from_value(serde_json::json!({
            "CompanionEffects": {
                "effects": [
                    { "assistant_message_id": skipped, "user_message_id": null, "status": "Ready" },
                    { "assistant_message_id": assistant, "user_message_id": user, "seed": {} }
                ],
                "source_effect_offset": 1,
                "settle_effects": true
            }
        }))
        .expect("stored source");
        assert_eq!(
            source,
            PostTurnMemorySource::Messages(vec![
                (user, MessageRole::User),
                (assistant, MessageRole::Assistant)
            ])
        );
    }

    #[test]
    fn missing_branch_admission_leaves_no_job_or_receipt() {
        let database = lettuce_database::Database::open_in_memory().expect("database");
        let conversation_id = ConversationId::new();
        let key = IdempotencyKey::new("missing-memory-branch").expect("key");
        let batch = CompanionPostTurnMemoryBatch {
            conversation_id,
            branch_id: ConversationBranchId::new(),
            idempotency_key: key.clone(),
            summary_message_interval: 2,
            window_selection: CompanionMemoryWindowSelection::Automatic,
            unsummarized_message_count: 2,
            source: PostTurnMemorySource::Messages(vec![
                (MessageId::new(), MessageRole::User),
                (MessageId::new(), MessageRole::Assistant),
            ]),
            selected_model_profile_id: None,
            update_dynamic_memory_model_on_success: false,
            chain_follow_up: false,
        };
        assert!(matches!(
            database
                .admit_memory_batch(job_spec(conversation_id, key.clone()).expect("spec"), batch),
            Err(StoreError::NotFound)
        ));
        assert!(
            database
                .list(Default::default())
                .expect("jobs")
                .items
                .is_empty()
        );
        assert!(
            database
                .job_operation(key.as_str())
                .expect("receipt")
                .is_none()
        );
    }

    #[test]
    fn runner_errors_settle_cancel_fail_or_retry_on_the_same_claim() {
        let database = lettuce_database::Database::open_in_memory().expect("database");
        let (cancellation_batch, failure_batch, retry_batch) = (batch(), batch(), batch());
        let cancellation_jobs = InMemoryJobStore::new();
        let cancellation_coordinator =
            crate::CompanionMemoryDispatchCoordinator::new(&database, &cancellation_jobs);
        let cancellation_work = claim(
            &cancellation_coordinator,
            &cancellation_jobs,
            cancellation_batch.clone(),
            20,
        );
        cancellation_work.handle.request_cancel();
        cancellation_jobs
            .append_and_transition(lettuce_jobs::JobMutation::RequestCancellation {
                id: cancellation_work.claim.claim.job_id,
                reason: CancellationReason::Shutdown,
                at: cancellation_work.job.updated_at,
            })
            .expect("request durable cancellation");
        let cancellation = cancellation_coordinator
            .settle_run(
                cancellation_work,
                Err(crate::CompanionMemoryJobRunError::Inference(
                    crate::CompanionMemoryInferenceError::Cancelled,
                )),
                CancellationReason::Shutdown,
                TimestampMillis::new(21),
            )
            .expect("settle cancellation");
        let crate::CompanionMemorySettledWork::Cancelled { job, .. } = cancellation else {
            panic!("expected cancelled job");
        };
        assert_eq!(job.state, JobState::Cancelled);
        assert_eq!(job.cancellation.reason, Some(CancellationReason::Shutdown));

        let failure_jobs = InMemoryJobStore::new();
        let failure_coordinator =
            crate::CompanionMemoryDispatchCoordinator::new(&database, &failure_jobs);
        let failure_work = claim(
            &failure_coordinator,
            &failure_jobs,
            failure_batch.clone(),
            40,
        );
        let failure = failure_coordinator
            .settle_run(
                failure_work,
                Err(crate::CompanionMemoryJobRunError::Inference(
                    crate::CompanionMemoryInferenceError::Inference(
                        lettuce_conversations::PortError::Unavailable,
                    ),
                )),
                CancellationReason::User,
                TimestampMillis::new(41),
            )
            .expect("settle failure");
        let crate::CompanionMemorySettledWork::Failed { job, .. } = failure else {
            panic!("expected failed job");
        };
        assert_eq!(job.state, JobState::Failed);
        assert_eq!(
            job.error.as_ref().map(|error| error.code),
            Some(JobErrorCode::ResourceUnavailable)
        );

        let retry_jobs = InMemoryJobStore::new();
        let retry_coordinator =
            crate::CompanionMemoryDispatchCoordinator::new(&database, &retry_jobs);
        let retry_work = claim(&retry_coordinator, &retry_jobs, retry_batch.clone(), 60);
        let job_id = retry_work.claim.claim.job_id;
        let retry = retry_coordinator
            .settle_run(
                retry_work,
                Err(crate::CompanionMemoryJobRunError::Admission(
                    crate::CompanionPostTurnMemoryRunError::InvalidAdmission {
                        reason: "simulated failure".to_owned(),
                    },
                )),
                CancellationReason::Recovery,
                TimestampMillis::new(61),
            )
            .expect("schedule retry");
        let crate::CompanionMemorySettledWork::RetryScheduled { job, .. } = retry else {
            panic!("expected retry job");
        };
        assert_eq!(job.state, JobState::Queued);
        let reclaimed = claim(&retry_coordinator, &retry_jobs, retry_batch.clone(), 62);
        assert_eq!(reclaimed.claim.claim.job_id, job_id);
        assert_eq!(reclaimed.claim.claim.attempt.get(), 2);
    }
}
