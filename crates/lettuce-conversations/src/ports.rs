use async_trait::async_trait;
use lettuce_media::AssetRetainer;
use lettuce_models::ModelCapabilities;
use lettuce_types::{
    AssetId, ConversationBranchId, ConversationId, ConversationParticipantId, GenerationAttemptId,
    GenerationTurnId, JobId, MessageCandidateId, MessageId, MessageRevisionId, OperationRecordId,
    Page, PageRequest, TimestampMillis, UsageEventId,
};
use serde::{Deserialize, Serialize};

use crate::commands::{
    ArchiveConversation, AttachAttemptJob, AttachSceneMedia, ChooseCandidate, ContinueConversation,
    EditMessage, ForkBranch, PrepareGeneration, RegenerateCandidate, RenameConversation,
    RestoreConversation, RetryGeneration, SelectBranch, SendConversation, SettleCancellation,
    TombstoneMessage, UpdateMessageFlags,
};
use crate::content::{
    MediaAssetRole, Message, MessageCandidate, MessagePart, MessageRevision, MessageRole,
    ReplayArtifactRef,
};
use crate::document::{
    CharacterSnapshotBodyV1, LorebookSnapshotBodyV1, PersonaSnapshotBodyV1, PromptSnapshotBodyV1,
    SceneSnapshotBodyV1, SnapshotDocumentKind,
};
use crate::error::ConversationRepositoryError;
#[allow(unused_imports)]
pub use crate::generation::GenerationTarget;
use crate::generation::{
    GenerationAttempt, GenerationCheckpointEnvelope, GenerationCheckpointEvent,
    GenerationOperation, GenerationTurn, IdempotencyKey, LorebookAttribution, MemoryAttribution,
    PromptAttribution,
};
use crate::model::{Conversation, ConversationAggregate, ConversationBranch};
use crate::snapshot::{
    CharacterLaunchSnapshot, GroupConversationDetails, LorebookLaunchSnapshot,
    ModelSelectionSnapshot, PersonaLaunchSnapshot, PromptLaunchSnapshot, SceneLaunchSnapshot,
};

/// A bounded keyset result.  Implementations must never fetch more than the
/// caller's `PageRequest.limit` and should return an opaque continuation token.
pub type KeysetPage<T> = Page<T>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationSummary {
    pub id: ConversationId,
    pub title: String,
    pub lifecycle: crate::model::ConversationLifecycle,
    pub kind: ConversationKindTag,
    pub revision: lettuce_types::Revision,
    pub updated_at: TimestampMillis,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationKindTag {
    Direct,
    Group,
}

/// A conversation list filter. `lifecycle: None` lists active and archived
/// conversations; tombstoned ones are listed only when asked for by name.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConversationQuery {
    pub lifecycle: Option<crate::model::ConversationLifecycle>,
    pub kind: Option<ConversationKindTag>,
    /// Direct conversations with this character.
    pub character_id: Option<lettuce_types::CharacterId>,
    /// Group conversations launched from this group.
    pub source_group_id: Option<lettuce_types::GroupId>,
    pub page: PageRequest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineItem {
    pub message: Message,
    pub active_revision: Option<MessageRevision>,
    pub active_candidate: Option<MessageCandidate>,
    pub initial_origin: Option<crate::commands::InitialMessageOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelinePage {
    pub conversation_id: ConversationId,
    pub selected_branch_id: ConversationBranchId,
    /// The complete root-to-selected branch path. Persisted branch records
    /// prove this is an ancestor chain rather than a sibling ID list.
    pub branch_path: Vec<ConversationBranch>,
    pub items: Vec<TimelineItem>,
    pub boundary_parent_id: Option<MessageId>,
    pub next_cursor: Option<String>,
}

impl TimelinePage {
    pub fn validate_page(&self) -> Result<(), crate::ValidationError> {
        if self.branch_path.is_empty()
            || self.branch_path.last().map(|branch| branch.id) != Some(self.selected_branch_id)
        {
            return Err(crate::ValidationError::InvalidReference {
                field: "timeline_page.branch_path",
            });
        }
        let mut path_ids = std::collections::HashSet::new();
        for (index, branch) in self.branch_path.iter().enumerate() {
            branch.validate()?;
            if branch.conversation_id != self.conversation_id || !path_ids.insert(branch.id) {
                return Err(crate::ValidationError::InvalidReference {
                    field: "timeline_page.branch_path_identity",
                });
            }
            if index == 0 {
                if branch.parent_branch_id.is_some() || branch.fork_message_id.is_some() {
                    return Err(crate::ValidationError::InvalidReference {
                        field: "timeline_page.branch_path_root",
                    });
                }
            } else if branch.parent_branch_id != Some(self.branch_path[index - 1].id)
                || branch.fork_message_id.is_none()
            {
                return Err(crate::ValidationError::InvalidReference {
                    field: "timeline_page.branch_path_ancestry",
                });
            }
        }
        if self
            .branch_path
            .last()
            .is_some_and(|branch| branch.status != crate::model::BranchStatus::Active)
        {
            return Err(crate::ValidationError::Invariant {
                field: "timeline_page.selected_branch_active",
            });
        }
        for item in &self.items {
            item.message.validate()?;
            if item.message.conversation_id != self.conversation_id
                || !path_ids.contains(&item.message.branch_id)
            {
                return Err(crate::ValidationError::InvalidReference {
                    field: "timeline_page.item_provenance",
                });
            }
            validate_timeline_item_render(item)?;
        }
        for window in self.items.windows(2) {
            let adjacent = window[1].message.parent_message_id == Some(window[0].message.id)
                || window[0].message.parent_message_id == Some(window[1].message.id);
            if !adjacent {
                return Err(crate::ValidationError::InvalidReference {
                    field: "timeline_page.adjacency",
                });
            }
            if window[0].message.branch_id != window[1].message.branch_id {
                let (parent_item, child_item) =
                    if window[1].message.parent_message_id == Some(window[0].message.id) {
                        (&window[0], &window[1])
                    } else {
                        (&window[1], &window[0])
                    };
                let child = self
                    .branch_path
                    .iter()
                    .find(|branch| branch.id == child_item.message.branch_id)
                    .ok_or(crate::ValidationError::InvalidReference {
                        field: "timeline_page.item_branch",
                    })?;
                if child.parent_branch_id != Some(parent_item.message.branch_id)
                    || child.fork_message_id != Some(parent_item.message.id)
                {
                    return Err(crate::ValidationError::InvalidReference {
                        field: "timeline_page.branch_transition",
                    });
                }
            }
        }
        if let Some(boundary_parent_id) = self.boundary_parent_id {
            if self
                .items
                .iter()
                .any(|item| item.message.id == boundary_parent_id)
            {
                return Err(crate::ValidationError::Invariant {
                    field: "timeline_page.boundary_inside_page",
                });
            }
            if let Some(first) = self.items.first() {
                let ascending = self.items.get(1).is_none_or(|second| {
                    second.message.parent_message_id == Some(first.message.id)
                });
                let boundary_item = if ascending {
                    self.items.first()
                } else {
                    self.items.last()
                };
                if boundary_item.and_then(|item| item.message.parent_message_id)
                    != Some(boundary_parent_id)
                {
                    return Err(crate::ValidationError::InvalidReference {
                        field: "timeline_page.boundary_parent",
                    });
                }
                if let Some(first) = self.items.first()
                    && first.message.branch_id != self.branch_path[0].id
                    && first.message.parent_message_id == Some(boundary_parent_id)
                {
                    let child = self
                        .branch_path
                        .iter()
                        .find(|branch| branch.id == first.message.branch_id)
                        .ok_or(crate::ValidationError::InvalidReference {
                            field: "timeline_page.boundary_branch",
                        })?;
                    if child.fork_message_id != Some(boundary_parent_id) {
                        return Err(crate::ValidationError::InvalidReference {
                            field: "timeline_page.boundary_fork",
                        });
                    }
                }
            }
        }
        if let Some(cursor) = &self.next_cursor
            && (cursor.trim().is_empty() || cursor.len() > 4096)
        {
            return Err(crate::ValidationError::InvalidValue {
                field: "timeline_page.cursor",
            });
        }
        Ok(())
    }
}

fn validate_timeline_item_render(item: &TimelineItem) -> Result<(), crate::ValidationError> {
    match item.message.active_render_source {
        crate::content::MessageRenderSource::Revision(id) => {
            let revision =
                item.active_revision
                    .as_ref()
                    .ok_or(crate::ValidationError::InvalidReference {
                        field: "timeline_page.render_revision",
                    })?;
            if revision.id != id || revision.message_id != item.message.id {
                return Err(crate::ValidationError::InvalidReference {
                    field: "timeline_page.render_revision",
                });
            }
            if item.active_candidate.is_some() {
                return Err(crate::ValidationError::Invariant {
                    field: "timeline_page.render_source_exclusive",
                });
            }
            revision.validate()
        }
        crate::content::MessageRenderSource::Candidate(id) => {
            let candidate =
                item.active_candidate
                    .as_ref()
                    .ok_or(crate::ValidationError::InvalidReference {
                        field: "timeline_page.render_candidate",
                    })?;
            if candidate.id != id || candidate.message_id != item.message.id {
                return Err(crate::ValidationError::InvalidReference {
                    field: "timeline_page.render_candidate",
                });
            }
            if item.active_revision.is_some() {
                return Err(crate::ValidationError::Invariant {
                    field: "timeline_page.render_source_exclusive",
                });
            }
            candidate.validate()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeginGeneration {
    pub conversation: Conversation,
    pub turn: GenerationTurn,
    pub attempt: GenerationAttempt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizationDraft {
    pub parts: Vec<MessagePart>,
    /// Must be zero for a new reply. A regenerated candidate is appended
    /// after the message's existing variants whatever this holds, so the
    /// stored ordinal is the one in the finalization result.
    pub ordinal: u16,
    pub model: ModelSelectionSnapshot,
    pub replay: Option<ReplayArtifactRef>,
    pub outcome: GenerationCheckpointEvent,
    /// The scene image the reply asks for. The database stores it with the
    /// reply, or removes the message's follow-up that is not generating when
    /// there is none.
    pub scene_follow_up: Option<crate::SceneFollowUpDraft>,
}

/// Atomic mutation result: state, idempotency record, and durable outbox
/// records are committed together by a repository adapter.
///
/// A repository implementation must insert the aggregate change, the
/// [`OperationRecord`], and every returned outbox row in one database
/// transaction.  Callers must never observe one without the other.  Reads
/// intentionally return their value directly because they do not create an
/// operation or an outbox event.
///
/// A replayed mutation returns the original operation and outbox records
/// unchanged, while `value` is rehydrated from current state: the same
/// identity, but the live value rather than a snapshot of the first commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationCommit<T> {
    pub value: T,
    pub operation: OperationRecord,
    pub outbox: Vec<ConversationOutboxRecord>,
}

pub type CreateConversationResult = MutationCommit<ConversationAggregate>;
pub type SendConversationResult = MutationCommit<BeginGeneration>;
pub type ContinueConversationResult = MutationCommit<BeginGeneration>;
pub type RegenerateCandidateResult = MutationCommit<BeginGeneration>;
pub type RetryGenerationResult = MutationCommit<BeginGeneration>;
pub type ResolveGroupSpeakerResult = MutationCommit<GenerationTurn>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationFinalization {
    pub turn: GenerationTurn,
    pub assistant_message: Message,
    pub candidate: MessageCandidate,
    /// Adapters write `None` in M8. A `Some` value must carry
    /// `source_turn_id` equal to the finalized turn and never becomes the
    /// active render source.
    pub revision: Option<MessageRevision>,
    pub asset_reference_deltas: Vec<AssetReferenceDelta>,
    pub usage_event_id: UsageEventId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationFailure {
    pub turn: GenerationTurn,
    pub failure: crate::generation::GenerationFailureCode,
    pub usage_event_id: UsageEventId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationCancellation {
    pub turn: GenerationTurn,
    pub attempt_id: GenerationAttemptId,
    pub usage_event_id: UsageEventId,
}

pub type RequestCancellationResult = MutationCommit<GenerationTurn>;
pub type SettleCancellationResult = MutationCommit<GenerationCancellation>;
pub type CancelGenerationResult = SettleCancellationResult;
pub type AttachAttemptJobResult = MutationCommit<GenerationAttempt>;
pub type ChooseCandidateResult = MutationCommit<Message>;
pub type UpdateMessageFlagsResult = MutationCommit<Message>;
pub type AppendUserMessageResult = MutationCommit<Message>;
pub type ArchiveConversationResult = MutationCommit<Conversation>;
pub type RestoreConversationResult = MutationCommit<Conversation>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationRecovery {
    pub turn: GenerationTurn,
    pub attempt: GenerationAttempt,
}

impl GenerationRecovery {
    /// Recovery creates a new child attempt. It does not resume the
    /// interrupted attempt in place.
    pub fn validate_against(
        &self,
        previous_attempt: &GenerationAttempt,
        turn: &GenerationTurn,
    ) -> Result<(), crate::ValidationError> {
        if self.turn.id != turn.id || self.turn.id != previous_attempt.turn_id {
            return Err(crate::ValidationError::InvalidReference {
                field: "generation_recovery.turn",
            });
        }
        self.attempt.validate_against(previous_attempt, turn)
    }
}

pub type AppendCheckpointResult = MutationCommit<GenerationTurn>;
pub type GenerationFinalizationResult = MutationCommit<GenerationFinalization>;
pub type GenerationFailureResult = MutationCommit<GenerationFailure>;
pub type GenerationInterruptionResult = MutationCommit<GenerationTurn>;
pub type GenerationRecoveryResult = MutationCommit<GenerationRecovery>;
pub type EditMessageResult = MutationCommit<EditResult>;
pub type ForkBranchResult = MutationCommit<BranchResult>;
pub type SelectBranchResult = MutationCommit<Conversation>;
pub type TombstoneMessageResult = MutationCommit<TombstoneResult>;

/// What deleting one message did: it tombstoned a message no other branch
/// shows, or forked a new branch without it and selected that branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteMessageOutcome {
    Tombstoned(TombstoneResult),
    Branched(BranchResult),
}

pub type DeleteMessageResult = MutationCommit<DeleteMessageOutcome>;
pub type ParticipantPolicyResult = MutationCommit<Conversation>;
pub type SettingsResult = MutationCommit<Conversation>;
pub type RenameConversationResult = MutationCommit<Conversation>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditResult {
    pub message: Message,
    pub revision: MessageRevision,
    pub asset_reference_deltas: Vec<AssetReferenceDelta>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchResult {
    pub branch: ConversationBranch,
    pub conversation: Conversation,
}

impl BranchResult {
    /// A fork always selects the branch it just created.
    pub fn validate(&self) -> Result<(), crate::ValidationError> {
        self.conversation.validate()?;
        self.branch.validate()?;
        if self.branch.conversation_id != self.conversation.id
            || self.branch.status != crate::model::BranchStatus::Active
            || self.conversation.active_branch_id != self.branch.id
        {
            return Err(crate::ValidationError::InvalidReference {
                field: "branch_result.selected_branch",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TombstoneResult {
    pub conversation: Conversation,
    pub message: Message,
    pub descendant_count: u32,
    pub asset_reference_deltas: Vec<AssetReferenceDelta>,
    /// The preservation branch selected atomically by a `Fork` tombstone.
    /// Other descendant policies must leave this absent. The old branch keeps
    /// the tombstoned subtree; this new active branch continues from the
    /// message before it, and forks from whichever branch owns that parent.
    pub forked_branch: Option<ConversationBranch>,
}

impl TombstoneResult {
    pub fn validate_for_policy(
        &self,
        policy: crate::commands::DescendantPolicy,
    ) -> Result<(), crate::ValidationError> {
        self.conversation.validate()?;
        self.message.validate()?;
        if self.message.conversation_id != self.conversation.id {
            return Err(crate::ValidationError::InvalidReference {
                field: "tombstone.message_conversation",
            });
        }
        match (policy, &self.forked_branch) {
            (crate::commands::DescendantPolicy::Fork, Some(branch)) => {
                branch.validate()?;
                if branch.conversation_id != self.conversation.id
                    || self.conversation.active_branch_id != branch.id
                    || branch.status != crate::model::BranchStatus::Active
                    || branch.parent_branch_id.is_none()
                    || branch.fork_message_id.is_none()
                    || branch.fork_message_id != self.message.parent_message_id
                {
                    return Err(crate::ValidationError::InvalidReference {
                        field: "tombstone.forked_branch",
                    });
                }
            }
            (crate::commands::DescendantPolicy::Fork, None) => {
                return Err(crate::ValidationError::InvalidReference {
                    field: "tombstone.forked_branch",
                });
            }
            (_, Some(_)) => {
                return Err(crate::ValidationError::InvalidReference {
                    field: "tombstone.forked_branch",
                });
            }
            (_, None) => {}
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetReferenceDelta {
    pub asset_id: lettuce_types::AssetId,
    pub retainer: AssetRetainer,
    pub state: AssetReferenceState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum AssetReferenceState {
    Active,
    Historical,
    /// Never persisted in a `*_media_refs` table. This is a retention signal
    /// for the media crate alone.
    Released,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ConversationOutboxEvent {
    ConversationCreated {
        conversation_id: ConversationId,
        root_branch_id: ConversationBranchId,
        head_message_id: Option<MessageId>,
        initial_message_count: u16,
        at: TimestampMillis,
    },
    MessageCommitted {
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        message_id: MessageId,
        revision_id: Option<MessageRevisionId>,
        candidate_id: Option<MessageCandidateId>,
        at: TimestampMillis,
    },
    MessageRevised {
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        message_id: MessageId,
        revision_id: MessageRevisionId,
        at: TimestampMillis,
    },
    MessageTombstoned {
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        message_id: MessageId,
        descendants: crate::commands::DescendantPolicy,
        affected_message_ids: Vec<MessageId>,
        /// One id per affected message that renders from a revision: the
        /// revision it was rendering, not that message's whole history.
        affected_revision_ids: Vec<MessageRevisionId>,
        asset_reference_deltas: Vec<AssetReferenceDelta>,
        at: TimestampMillis,
    },
    TurnFinalized {
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        message_id: MessageId,
        candidate_id: MessageCandidateId,
        revision_id: Option<MessageRevisionId>,
        effective_time: TimestampMillis,
        usage_event_id: UsageEventId,
        /// Zero or one id, taken from the turn's memory attribution.
        used_memory_revision_ids: Vec<lettuce_types::MemoryRevisionId>,
    },
    TurnFailed {
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        usage_event_id: UsageEventId,
        /// Zero or one id, taken from the turn's memory attribution.
        used_memory_revision_ids: Vec<lettuce_types::MemoryRevisionId>,
        at: TimestampMillis,
    },
    TurnInterrupted {
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        usage_event_id: UsageEventId,
        used_memory_revision_ids: Vec<lettuce_types::MemoryRevisionId>,
        at: TimestampMillis,
    },
    TurnRecovering {
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        turn_id: GenerationTurnId,
        previous_attempt_id: GenerationAttemptId,
        attempt_id: GenerationAttemptId,
        at: TimestampMillis,
    },
    TurnCancellationRequested {
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        at: TimestampMillis,
    },
    TurnCancelled {
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        usage_event_id: UsageEventId,
        /// Zero or one id, taken from the turn's memory attribution.
        used_memory_revision_ids: Vec<lettuce_types::MemoryRevisionId>,
        at: TimestampMillis,
    },
    BranchForked {
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        at: TimestampMillis,
    },
    BranchLabelChanged {
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        label: String,
        at: TimestampMillis,
    },
    BranchDeleted {
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        at: TimestampMillis,
    },
    CandidateChosen {
        conversation_id: ConversationId,
        message_id: MessageId,
        candidate_id: MessageCandidateId,
        at: TimestampMillis,
    },
    BranchSelected {
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        at: TimestampMillis,
    },
    ConversationLifecycleChanged {
        conversation_id: ConversationId,
        lifecycle: crate::model::ConversationLifecycle,
        at: TimestampMillis,
    },
    TitleChanged {
        conversation_id: ConversationId,
        title: String,
        at: TimestampMillis,
    },
    SettingsChanged {
        conversation_id: ConversationId,
        settings_revision: lettuce_types::Revision,
        at: TimestampMillis,
    },
    ParticipantPolicyChanged {
        conversation_id: ConversationId,
        participant_id: ConversationParticipantId,
        at: TimestampMillis,
    },
    MessageFlagsChanged {
        conversation_id: ConversationId,
        message_id: MessageId,
        pinned: bool,
        visibility: crate::content::MessageVisibility,
        at: TimestampMillis,
    },
    /// Its producer arrives with the future purge slice.
    ConversationTombstoned {
        conversation_id: ConversationId,
        at: TimestampMillis,
    },
    AssetReferencesChanged {
        conversation_id: ConversationId,
        message_revision_id: Option<MessageRevisionId>,
        candidate_id: Option<MessageCandidateId>,
        changes: Vec<AssetReferenceDelta>,
        at: TimestampMillis,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationOutboxRecord {
    pub format_version: u32,
    pub id: lettuce_types::OutboxEventId,
    pub conversation_id: ConversationId,
    pub conversation_revision: lettuce_types::Revision,
    pub sequence: u64,
    pub operation_record_id: OperationRecordId,
    pub at: TimestampMillis,
    pub event: ConversationOutboxEvent,
}

impl ConversationOutboxRecord {
    pub fn validate(&self) -> Result<(), crate::ValidationError> {
        if self.format_version != 1 {
            return Err(crate::ValidationError::UnsupportedVersion {
                field: "outbox.format_version",
                version: self.format_version,
            });
        }
        if self.sequence == 0 || self.conversation_revision.get() == 0 {
            return Err(crate::ValidationError::InvalidValue {
                field: "outbox.sequence_revision",
            });
        }
        let event_conversation_id = match &self.event {
            ConversationOutboxEvent::ConversationCreated {
                conversation_id, ..
            }
            | ConversationOutboxEvent::MessageCommitted {
                conversation_id, ..
            }
            | ConversationOutboxEvent::MessageRevised {
                conversation_id, ..
            }
            | ConversationOutboxEvent::MessageTombstoned {
                conversation_id, ..
            }
            | ConversationOutboxEvent::TurnFinalized {
                conversation_id, ..
            }
            | ConversationOutboxEvent::TurnFailed {
                conversation_id, ..
            }
            | ConversationOutboxEvent::TurnInterrupted {
                conversation_id, ..
            }
            | ConversationOutboxEvent::TurnRecovering {
                conversation_id, ..
            }
            | ConversationOutboxEvent::TurnCancellationRequested {
                conversation_id, ..
            }
            | ConversationOutboxEvent::TurnCancelled {
                conversation_id, ..
            }
            | ConversationOutboxEvent::BranchForked {
                conversation_id, ..
            }
            | ConversationOutboxEvent::CandidateChosen {
                conversation_id, ..
            }
            | ConversationOutboxEvent::BranchLabelChanged {
                conversation_id, ..
            }
            | ConversationOutboxEvent::BranchDeleted {
                conversation_id, ..
            }
            | ConversationOutboxEvent::BranchSelected {
                conversation_id, ..
            }
            | ConversationOutboxEvent::ConversationLifecycleChanged {
                conversation_id, ..
            }
            | ConversationOutboxEvent::TitleChanged {
                conversation_id, ..
            }
            | ConversationOutboxEvent::SettingsChanged {
                conversation_id, ..
            }
            | ConversationOutboxEvent::ParticipantPolicyChanged {
                conversation_id, ..
            }
            | ConversationOutboxEvent::MessageFlagsChanged {
                conversation_id, ..
            }
            | ConversationOutboxEvent::ConversationTombstoned {
                conversation_id, ..
            }
            | ConversationOutboxEvent::AssetReferencesChanged {
                conversation_id, ..
            } => *conversation_id,
        };
        if event_conversation_id != self.conversation_id {
            return Err(crate::ValidationError::InvalidReference {
                field: "outbox.conversation_id",
            });
        }
        if let ConversationOutboxEvent::ConversationCreated {
            head_message_id,
            initial_message_count,
            ..
        } = &self.event
            && (*initial_message_count == 0) != head_message_id.is_none()
        {
            return Err(crate::ValidationError::InvalidValue {
                field: "outbox.conversation_created.initial_timeline",
            });
        }
        if let ConversationOutboxEvent::ConversationLifecycleChanged { lifecycle, .. } = &self.event
            && *lifecycle == crate::model::ConversationLifecycle::Tombstoned
        {
            return Err(crate::ValidationError::InvalidValue {
                field: "outbox.lifecycle_changed.tombstoned",
            });
        }
        if let ConversationOutboxEvent::SettingsChanged {
            settings_revision, ..
        } = &self.event
            && settings_revision.get() == 0
        {
            return Err(crate::ValidationError::ZeroRevision);
        }
        if let ConversationOutboxEvent::MessageFlagsChanged { visibility, .. } = &self.event
            && *visibility == crate::content::MessageVisibility::Tombstoned
        {
            return Err(crate::ValidationError::InvalidValue {
                field: "outbox.message_flags.visibility",
            });
        }
        if let ConversationOutboxEvent::TitleChanged { title, .. } = &self.event {
            crate::validation::validate_text(
                "conversation.title",
                title,
                crate::validation::MAX_DISPLAY_CHARS * 4,
                false,
            )?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum OperationKind {
    Create,
    Send,
    Continue,
    Regenerate,
    Retry,
    Checkpoint,
    Cancel,
    Finalize,
    Fail,
    Interrupt,
    Recover,
    ChooseCandidate,
    Edit,
    Flags,
    Fork,
    SelectBranch,
    RenameBranch,
    DeleteBranch,
    Tombstone,
    Archive,
    Restore,
    Rename,
    ParticipantPolicy,
    ParticipantAdd,
    Settings,
    AttachJob,
    PrepareGeneration,
    ResolveSpeaker,
    AppendMessage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "id",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum OperationResultRef {
    Conversation(ConversationId),
    Turn(GenerationTurnId),
    Message(MessageId),
    Candidate(MessageCandidateId),
    Branch(ConversationBranchId),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationRecord {
    pub id: OperationRecordId,
    pub conversation_id: ConversationId,
    pub kind: OperationKind,
    pub operation: crate::commands::OperationToken,
    pub result: OperationResultRef,
    pub created_at: TimestampMillis,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AttemptJobOwner {
    pub conversation_id: ConversationId,
    pub turn_id: GenerationTurnId,
    pub attempt_id: GenerationAttemptId,
}

/// Deterministic reference index for the repository-wide attach invariant.
/// SQLite adapters enforce the same rule with a partial unique index on
/// `generation_attempts(job_id)` inside the attach transaction.
#[derive(Debug, Default)]
pub struct JobOwnershipIndex {
    owners: std::collections::HashMap<JobId, AttemptJobOwner>,
}

impl JobOwnershipIndex {
    pub fn attach(
        &mut self,
        target: AttemptJobOwner,
        current_job_id: Option<JobId>,
        requested_job_id: JobId,
    ) -> Result<(), ConversationRepositoryError> {
        if current_job_id.is_some() {
            return Err(ConversationRepositoryError::JobAlreadyAttached);
        }
        if self.owners.contains_key(&requested_job_id) {
            return Err(ConversationRepositoryError::JobInUse);
        }
        self.owners.insert(requested_job_id, target);
        Ok(())
    }
}

impl OperationRecord {
    pub fn replay_or_conflict(
        &self,
        conversation_id: ConversationId,
        kind: OperationKind,
        token: &crate::commands::OperationToken,
    ) -> Result<Option<OperationResultRef>, ConversationRepositoryError> {
        if self.conversation_id == conversation_id
            && self.kind == kind
            && self.operation.key == token.key
            && self.operation.request_digest == token.request_digest
        {
            Ok(Some(self.result.clone()))
        } else {
            Err(ConversationRepositoryError::Conflict)
        }
    }
}

/// Synchronous persistence boundary.  Every mutating method returns a
/// [`MutationCommit`], and its aggregate change, operation record, and outbox
/// records must be inserted atomically in one transaction.  Each
/// begin/finalize operation is one transaction in an adapter, while
/// network/provider work occurs outside it.  Read methods return plain values.
pub trait ConversationReader: Send + Sync {
    fn get(&self, id: ConversationId)
    -> Result<ConversationAggregate, ConversationRepositoryError>;
    fn page(
        &self,
        query: &ConversationQuery,
    ) -> Result<KeysetPage<ConversationSummary>, ConversationRepositoryError>;
    fn timeline_page(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        page: &PageRequest,
    ) -> Result<TimelinePage, ConversationRepositoryError>;
    fn get_message_revision(
        &self,
        id: MessageRevisionId,
    ) -> Result<MessageRevision, ConversationRepositoryError>;
    fn page_message_revisions(
        &self,
        message_id: MessageId,
        page: &PageRequest,
    ) -> Result<KeysetPage<MessageRevision>, ConversationRepositoryError>;
    fn get_candidate(
        &self,
        id: MessageCandidateId,
    ) -> Result<MessageCandidate, ConversationRepositoryError>;
    fn page_candidates(
        &self,
        message_id: MessageId,
        page: &PageRequest,
    ) -> Result<KeysetPage<MessageCandidate>, ConversationRepositoryError>;
    fn get_turn(&self, id: GenerationTurnId)
    -> Result<GenerationTurn, ConversationRepositoryError>;
    fn page_turns(
        &self,
        conversation_id: ConversationId,
        page: &PageRequest,
    ) -> Result<KeysetPage<GenerationTurn>, ConversationRepositoryError>;
    fn operation_record(
        &self,
        conversation_id: ConversationId,
        kind: OperationKind,
        token: &crate::commands::OperationToken,
    ) -> Result<Option<OperationRecord>, ConversationRepositoryError>;
    fn page_outbox(
        &self,
        conversation_id: ConversationId,
        page: &PageRequest,
    ) -> Result<KeysetPage<ConversationOutboxRecord>, ConversationRepositoryError>;
}

/// One conversation's latest change: the feed position of its latest
/// committed write, and whether that write removed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConversationChange {
    pub conversation_id: ConversationId,
    pub position: u64,
    pub removed: bool,
}

/// The conversation change feed: every committed write moves its
/// conversation to a new, higher position, so a reader that remembers the
/// last position it read sees each changed conversation once.
pub trait ConversationChangeFeed: Send + Sync {
    /// The position of the latest change, 0 before any.
    fn conversation_change_position(&self) -> Result<u64, ConversationRepositoryError>;

    /// Changes after `after`, in position order, at most `limit`.
    fn conversation_changes_since(
        &self,
        after: u64,
        limit: u32,
    ) -> Result<Vec<ConversationChange>, ConversationRepositoryError>;

    /// The position of the latest message signal, 0 before any.
    fn message_signal_position(&self) -> Result<u64, ConversationRepositoryError>;

    /// Message signals after `after`, in position order, at most `limit`.
    fn message_signals_since(
        &self,
        after: u64,
        limit: u32,
    ) -> Result<Vec<MessageSignal>, ConversationRepositoryError>;
}

/// What happened to a message that lists and open views cannot see in the
/// conversation's own row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageSignalKind {
    /// The companion effect of a reply settled.
    CompanionEffectSettled,
    /// A reply's scene image follow-up changed state.
    SceneImageChanged,
}

/// One message's latest signal of a kind, at its feed position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageSignal {
    pub position: u64,
    pub kind: MessageSignalKind,
    pub conversation_id: ConversationId,
    pub message_id: MessageId,
}

/// The launch request digest a conversation was created with, when its
/// launch recorded one.
pub trait ConversationLaunchIntentReader: Send + Sync {
    fn launch_intent(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<lettuce_types::ContentHash>, ConversationRepositoryError>;
}

/// Unsettled turns of every conversation, oldest first.
pub trait LiveTurnReader: Send + Sync {
    fn live_turns(&self, limit: u32) -> Result<Vec<GenerationTurnId>, ConversationRepositoryError>;
}

/// One conversation list row, read from one storage snapshot. The
/// conversation carries its row, participants and current settings; its
/// launch snapshots are not verified against their artifacts, which only a
/// full `ConversationReader::get` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationOverview {
    pub summary: ConversationSummary,
    pub conversation: Conversation,
    /// The newest visible non-system message on the active branch.
    pub last_message: Option<TimelineItem>,
    /// Visible messages of every role but System on the active branch.
    pub message_count: u64,
}

/// Read models behind the conversation list and chat screens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationBranchOverview {
    pub branch: ConversationBranch,
    pub label: String,
    pub message_count: u64,
    pub active: bool,
}

pub trait ConversationOverviewReader: Send + Sync {
    fn branch_overviews(
        &self,
        conversation_id: ConversationId,
    ) -> Result<
        (lettuce_types::Revision, Vec<ConversationBranchOverview>),
        ConversationRepositoryError,
    >;
    fn branch_conversation(
        &self,
        branch_id: ConversationBranchId,
    ) -> Result<Option<ConversationId>, ConversationRepositoryError>;
    /// Conversations in the order and pages of `ConversationReader::page`.
    fn overview_page(
        &self,
        query: &ConversationQuery,
    ) -> Result<KeysetPage<ConversationOverview>, ConversationRepositoryError>;

    /// For every character with a direct conversation that is not
    /// tombstoned, its newest one (archived included), newest first, ordered
    /// `updated_at DESC, id` like the conversation list.
    fn latest_per_character(
        &self,
        page: &PageRequest,
    ) -> Result<KeysetPage<ConversationOverview>, ConversationRepositoryError>;

    /// The same for every group with a group conversation.
    fn latest_per_group(
        &self,
        page: &PageRequest,
    ) -> Result<KeysetPage<ConversationOverview>, ConversationRepositoryError>;

    /// The conversation a message belongs to.
    fn conversation_of_message(
        &self,
        message_id: MessageId,
    ) -> Result<Option<ConversationId>, ConversationRepositoryError>;

    /// The conversation's oldest unsettled turn.
    fn live_turn(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<GenerationTurnId>, ConversationRepositoryError>;

    /// The number of reply candidates of each listed message; a message
    /// without candidates is left out.
    fn candidate_counts(
        &self,
        conversation_id: ConversationId,
        message_ids: &[MessageId],
    ) -> Result<Vec<(MessageId, u32)>, ConversationRepositoryError>;

    /// Visible messages of every role but System on the active branch, the
    /// count a list row shows, and the conversation update time.
    fn message_count_and_activity(
        &self,
        conversation_id: ConversationId,
    ) -> Result<(u64, TimestampMillis), ConversationRepositoryError>;

    /// A page of the branch's timeline in conversation order, oldest first:
    /// from its first message, or after the message a cursor of this read or
    /// of `timeline_anchor` names. `next_cursor` continues with newer
    /// messages.
    fn timeline_page_after(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        page: &PageRequest,
    ) -> Result<TimelinePage, ConversationRepositoryError>;

    /// Whether a visible message after the anchor on the branch's timeline
    /// also lies on the timeline of another branch: an ancestor branch or a
    /// branch forked from one of those messages, at any depth.
    fn suffix_shared_with_other_branches(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        anchor_id: MessageId,
    ) -> Result<bool, ConversationRepositoryError>;

    /// `timeline_page_after` with, for every item, the cursor that continues
    /// right after it.
    fn timeline_scan_after(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        page: &PageRequest,
    ) -> Result<TimelineScanPage, ConversationRepositoryError>;

    /// A message on the branch's timeline, whatever its visibility, with the
    /// cursors that page the older messages (`timeline_page`) and the newer
    /// ones (`timeline_page_after`). A message off the timeline is
    /// `NotFound`.
    fn timeline_anchor(
        &self,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
        message_id: MessageId,
    ) -> Result<TimelineAnchor, ConversationRepositoryError>;
}

/// A page of a branch timeline read oldest first with the cursor after each
/// of its items.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineScanPage {
    pub page: TimelinePage,
    pub item_cursors: Vec<String>,
}

/// A message on a branch timeline and where the timeline continues around
/// it; a side without messages has no cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineAnchor {
    pub item: TimelineItem,
    pub older_cursor: Option<String>,
    pub newer_cursor: Option<String>,
}

/// Materializes one protected launch snapshot through the conversation's
/// ownership reference. Implementations must read the reference and artifact
/// from the same storage snapshot and must never resolve live source rows.
pub trait ConversationSnapshotMaterializer: Send + Sync {
    fn materialize_character(
        &self,
        conversation_id: ConversationId,
        snapshot: &CharacterLaunchSnapshot,
    ) -> Result<CharacterSnapshotBodyV1, crate::ArtifactError>;
    fn materialize_persona(
        &self,
        conversation_id: ConversationId,
        snapshot: &PersonaLaunchSnapshot,
    ) -> Result<PersonaSnapshotBodyV1, crate::ArtifactError>;
    fn materialize_scene(
        &self,
        conversation_id: ConversationId,
        snapshot: &SceneLaunchSnapshot,
    ) -> Result<SceneSnapshotBodyV1, crate::ArtifactError>;
    fn materialize_prompt(
        &self,
        conversation_id: ConversationId,
        snapshot: &PromptLaunchSnapshot,
    ) -> Result<PromptSnapshotBodyV1, crate::ArtifactError>;
    fn materialize_lorebook(
        &self,
        conversation_id: ConversationId,
        snapshot: &LorebookLaunchSnapshot,
    ) -> Result<LorebookSnapshotBodyV1, crate::ArtifactError>;
}

pub trait ConversationCreator: ConversationReader {
    /// Consume a validated launch bundle. The adapter must stage its artifact
    /// drafts and aggregate rows in one transaction, together with the
    /// idempotency record and creation outbox event.
    fn create(
        &self,
        launch: crate::PreparedConversationLaunch,
        now: TimestampMillis,
    ) -> Result<CreateConversationResult, ConversationRepositoryError>;
}

/// Mutations accept an Active or Archived conversation and answer
/// [`ConversationRepositoryError::Conflict`] for a tombstoned one. The user
/// writes (send, append user message, continue, regenerate, retry) restore an
/// archived conversation to Active in the same transaction and record the
/// restore's outbox event; every other mutation keeps the lifecycle.  The
/// begin methods additionally require that no non-terminal turn exists on the
/// conversation.  Adapters enforce that single in-flight rule; its supporting
/// index is deferred.
pub trait ConversationRepository: ConversationCreator {
    /// Same-database artifact access used by replay finalization and trusted
    /// retention workflows. Conversation creation receives its artifact
    /// drafts through [`ConversationCreator::create`] instead of using this
    /// verifier, avoiding a check-then-use race.
    fn artifact_store(&self) -> &dyn crate::ConversationArtifactStore;

    fn begin_send(
        &self,
        command: &SendConversation,
        now: TimestampMillis,
    ) -> Result<SendConversationResult, ConversationRepositoryError>;
    fn begin_continue(
        &self,
        command: &ContinueConversation,
        now: TimestampMillis,
    ) -> Result<ContinueConversationResult, ConversationRepositoryError>;
    /// Appends the user message of `command` to its branch without starting a
    /// generation; a director then continues with a chosen speaker.
    fn append_user_message(
        &self,
        command: &SendConversation,
        now: TimestampMillis,
    ) -> Result<AppendUserMessageResult, ConversationRepositoryError> {
        command
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        self.append_message(
            &crate::AppendMessage {
                conversation_id: command.conversation_id,
                branch_id: command.branch_id,
                expected_revision: command.expected_revision,
                operation: command.operation.clone(),
                message: command.message.clone(),
            },
            now,
        )
    }
    /// Appends a user or visible system message without creating a generation turn.
    fn append_message(
        &self,
        command: &crate::AppendMessage,
        now: TimestampMillis,
    ) -> Result<AppendUserMessageResult, ConversationRepositoryError>;
    fn begin_regenerate(
        &self,
        command: &RegenerateCandidate,
        now: TimestampMillis,
    ) -> Result<RegenerateCandidateResult, ConversationRepositoryError>;
    fn begin_retry(
        &self,
        command: &RetryGeneration,
        now: TimestampMillis,
    ) -> Result<RetryGenerationResult, ConversationRepositoryError>;
    fn latest_checkpoint_sequence(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
    ) -> Result<Option<u64>, ConversationRepositoryError>;
    fn append_event(
        &self,
        turn_id: GenerationTurnId,
        expected_turn_revision: lettuce_types::Revision,
        operation: &crate::commands::OperationToken,
        event: GenerationCheckpointEnvelope,
        now: TimestampMillis,
    ) -> Result<AppendCheckpointResult, ConversationRepositoryError>;
    #[allow(clippy::too_many_arguments)]
    /// Before staging this mutation, verify the exact replay reference in the
    /// draft through [`Self::artifact_store`]. A failed pre-staging write must
    /// use the store's orphan-cleanup contract.
    fn finalize_generation(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        expected_conversation_revision: lettuce_types::Revision,
        expected_turn_revision: lettuce_types::Revision,
        operation: &crate::commands::OperationToken,
        draft: FinalizationDraft,
        usage_event_id: UsageEventId,
        now: TimestampMillis,
    ) -> Result<GenerationFinalizationResult, ConversationRepositoryError>;
    #[allow(clippy::too_many_arguments)]
    fn fail_generation(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        expected_conversation_revision: lettuce_types::Revision,
        expected_turn_revision: lettuce_types::Revision,
        operation: &crate::commands::OperationToken,
        failure: crate::generation::GenerationFailureCode,
        usage_event_id: UsageEventId,
        now: TimestampMillis,
    ) -> Result<GenerationFailureResult, ConversationRepositoryError>;
    /// Settles the attempt as interrupted with its usage event and moves the
    /// turn to Interrupted; recovery then appends a child attempt.
    #[allow(clippy::too_many_arguments)]
    fn interrupt_generation(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        expected_conversation_revision: lettuce_types::Revision,
        expected_turn_revision: lettuce_types::Revision,
        operation: &crate::commands::OperationToken,
        usage_event_id: UsageEventId,
        now: TimestampMillis,
    ) -> Result<GenerationInterruptionResult, ConversationRepositoryError>;
    fn request_cancellation(
        &self,
        command: &crate::commands::CancelGeneration,
        now: TimestampMillis,
    ) -> Result<RequestCancellationResult, ConversationRepositoryError>;
    fn settle_cancellation(
        &self,
        command: &SettleCancellation,
        now: TimestampMillis,
    ) -> Result<SettleCancellationResult, ConversationRepositoryError>;
    /// Atomically attaches a job only when the target attempt is still
    /// unattached and in a pre-run state. The uniqueness check is repository
    /// wide: a non-null `JobId` may belong to exactly one attempt across all
    /// conversations. Adapters report [`ConversationRepositoryError::JobAlreadyAttached`]
    /// for a populated target and `JobInUse` when another attempt owns it.
    /// M8 must enforce this with a partial unique index on `job_id`.
    fn attach_attempt_job(
        &self,
        command: &AttachAttemptJob,
        now: TimestampMillis,
    ) -> Result<AttachAttemptJobResult, ConversationRepositoryError>;
    /// Records the model, prompt, lorebooks and memory the attempt uses. A
    /// later attempt of the same turn (a recovery child) replaces the record
    /// with what it reads then, so the turn records what its running attempt
    /// used.
    fn prepare_generation(
        &self,
        command: &PrepareGeneration,
        now: TimestampMillis,
    ) -> Result<MutationCommit<GenerationTurn>, ConversationRepositoryError>;
    fn recover_generation(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        expected_conversation_revision: lettuce_types::Revision,
        expected_turn_revision: lettuce_types::Revision,
        operation: &crate::commands::OperationToken,
        now: TimestampMillis,
    ) -> Result<GenerationRecoveryResult, ConversationRepositoryError>;

    fn resolve_group_speaker(
        &self,
        command: &crate::commands::ResolveGroupSpeaker,
        now: TimestampMillis,
    ) -> Result<ResolveGroupSpeakerResult, ConversationRepositoryError>;

    fn choose_candidate(
        &self,
        command: &ChooseCandidate,
        now: TimestampMillis,
    ) -> Result<ChooseCandidateResult, ConversationRepositoryError>;
    fn fork_branch(
        &self,
        command: &ForkBranch,
        now: TimestampMillis,
    ) -> Result<ForkBranchResult, ConversationRepositoryError>;
    fn rename_branch(
        &self,
        command: &crate::RenameBranch,
        now: TimestampMillis,
    ) -> Result<MutationCommit<BranchResult>, ConversationRepositoryError>;
    fn delete_branch(
        &self,
        command: &crate::DeleteBranch,
        now: TimestampMillis,
    ) -> Result<MutationCommit<BranchResult>, ConversationRepositoryError>;
    fn select_branch(
        &self,
        command: &SelectBranch,
        now: TimestampMillis,
    ) -> Result<SelectBranchResult, ConversationRepositoryError>;
    /// A tombstoned message can never be restored, so adapters answer
    /// [`ConversationRepositoryError::Conflict`] for one.
    fn edit_message(
        &self,
        command: &EditMessage,
        now: TimestampMillis,
    ) -> Result<EditMessageResult, ConversationRepositoryError>;
    /// Appends a media asset to one variant of a reply; see
    /// [`AttachSceneMedia`]. A tombstoned message answers
    /// [`ConversationRepositoryError::Conflict`].
    fn attach_scene_media(
        &self,
        command: &AttachSceneMedia,
        now: TimestampMillis,
    ) -> Result<EditMessageResult, ConversationRepositoryError>;
    /// Commits the scene setting and the scene message's new revision in one
    /// transaction, recorded as an edit of that message.
    fn select_scene(
        &self,
        selection: crate::PreparedSceneSelection,
        now: TimestampMillis,
    ) -> Result<EditMessageResult, ConversationRepositoryError>;
    /// Emits [`ConversationOutboxEvent::MessageFlagsChanged`].  A tombstoned
    /// message can never be restored, so adapters answer
    /// [`ConversationRepositoryError::Conflict`] for one.
    fn update_message_flags(
        &self,
        command: &UpdateMessageFlags,
        now: TimestampMillis,
    ) -> Result<UpdateMessageFlagsResult, ConversationRepositoryError>;
    /// Deletes one message without changing any other branch. A message only
    /// the selected branch shows is tombstoned with
    /// [`crate::commands::DescendantPolicy::Preserve`]. A message another
    /// branch shows is kept: a new branch forks at its parent, copies the
    /// selected branch's later messages as revision-rendered messages with
    /// new ids, and is selected. A root message another branch shows is
    /// [`ConversationRepositoryError::Unsupported`], since no parent exists
    /// to fork from. The command's policy must be `Preserve`.
    fn delete_message(
        &self,
        command: &TombstoneMessage,
        now: TimestampMillis,
    ) -> Result<DeleteMessageResult, ConversationRepositoryError>;
    /// Tombstoning a root message under [`crate::commands::DescendantPolicy::Fork`]
    /// is a conflict: there is no parent message to fork from. Tombstoning
    /// the scene message of a one-to-one conversation also turns its scene
    /// setting off in the same transaction.
    fn tombstone_message(
        &self,
        command: &TombstoneMessage,
        now: TimestampMillis,
    ) -> Result<TombstoneMessageResult, ConversationRepositoryError>;
    fn archive(
        &self,
        command: &ArchiveConversation,
        now: TimestampMillis,
    ) -> Result<ArchiveConversationResult, ConversationRepositoryError>;
    fn restore(
        &self,
        command: &RestoreConversation,
        now: TimestampMillis,
    ) -> Result<RestoreConversationResult, ConversationRepositoryError>;
    fn rename(
        &self,
        command: &RenameConversation,
        now: TimestampMillis,
    ) -> Result<RenameConversationResult, ConversationRepositoryError>;
    fn update_participant_policy(
        &self,
        command: &crate::commands::UpdateParticipantPolicy,
        now: TimestampMillis,
    ) -> Result<ParticipantPolicyResult, ConversationRepositoryError>;
    fn update_settings(
        &self,
        update: crate::PreparedConversationSettingsUpdate,
        now: TimestampMillis,
    ) -> Result<SettingsResult, ConversationRepositoryError>;
    /// Emits [`ConversationOutboxEvent::ParticipantPolicyChanged`] for the
    /// added or re-enabled participant, and `SettingsChanged` when the
    /// conversation takes over its member list.
    fn add_participant(
        &self,
        add: crate::PreparedParticipantAdd,
        now: TimestampMillis,
    ) -> Result<ParticipantPolicyResult, ConversationRepositoryError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaunchResolveRequest {
    pub conversation_id: ConversationId,
    pub operation: GenerationOperation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchResolution {
    pub conversation: Conversation,
    pub group: Option<GroupConversationDetails>,
    pub model: Option<ModelSelectionSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextRequest {
    pub conversation_id: ConversationId,
    pub branch_id: ConversationBranchId,
    pub branch_path: Vec<ConversationBranchId>,
    pub source_message_id: MessageId,
    pub operation: GenerationOperation,
    pub swap_roles: bool,
    pub guidance: Option<String>,
    pub window: ContextWindowPolicy,
    pub selected_speaker: Option<crate::generation::SelectedSpeakerDecision>,
    pub capabilities: ModelCapabilities,
    pub safety: SafetyContext,
    pub prompt_runtime: PromptRuntimeFacts,
    pub prompt_values: PromptRuntimeValues,
    /// The turn's reference time: the companion clock's effective now, or
    /// the wall clock without one. The companion state and scheduled notes
    /// are rendered at it.
    pub reference_time: TimestampMillis,
    pub usage_snapshot: Option<UsageRecordSnapshot>,
    pub memory: Option<MemoryContribution>,
    pub timeline: Vec<TimelineItem>,
}

impl ContextRequest {
    pub fn validate(&self) -> Result<(), crate::ValidationError> {
        self.validate_with_source(true)
    }

    pub fn validate_empty_preview(&self) -> Result<(), crate::ValidationError> {
        if !self.timeline.is_empty() {
            return Err(crate::ValidationError::InvalidValue {
                field: "context_request.preview_timeline",
            });
        }
        self.validate_with_source(false)
    }

    fn validate_with_source(&self, require_source: bool) -> Result<(), crate::ValidationError> {
        if self.branch_path.is_empty() || self.branch_path.last().copied() != Some(self.branch_id) {
            return Err(crate::ValidationError::InvalidReference {
                field: "context_request.branch_path",
            });
        }
        crate::validation::validate_unique(
            "context_request.branch_path",
            self.branch_path.iter().copied(),
        )?;
        self.capabilities
            .validate()
            .map_err(|_| crate::ValidationError::InvalidValue {
                field: "context_request.capabilities",
            })?;
        self.prompt_runtime.validate()?;
        self.prompt_values.validate()?;
        if let Some(guidance) = &self.guidance {
            crate::validation::validate_text(
                "context_request.guidance",
                guidance,
                crate::validation::MAX_GUIDANCE_BYTES,
                false,
            )?;
        }
        if let Some(memory) = &self.memory {
            memory.validate()?;
        }
        if require_source {
            let source_item = self
                .timeline
                .iter()
                .find(|item| item.message.id == self.source_message_id)
                .ok_or(crate::ValidationError::InvalidReference {
                    field: "context_request.source_message_id",
                })?;
            let source_role_is_coherent = match self.operation {
                GenerationOperation::Send => source_item.message.role == MessageRole::User,
                // Continue may be requested at either side of a sparse or
                // imported head, so role is intentionally left open here.
                GenerationOperation::Continue => true,
                GenerationOperation::Regenerate => {
                    source_item.message.role == MessageRole::Assistant
                }
            };
            if !source_role_is_coherent {
                return Err(crate::ValidationError::InvalidReference {
                    field: "context_request.source_message_id",
                });
            }
        }
        for item in &self.timeline {
            if item.message.conversation_id != self.conversation_id {
                return Err(crate::ValidationError::InvalidReference {
                    field: "context_request.timeline_conversation",
                });
            }
            if !self.branch_path.contains(&item.message.branch_id) {
                return Err(crate::ValidationError::InvalidReference {
                    field: "context_request.timeline_branch",
                });
            }
            item.message.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextWindowPolicy {
    pub recent_non_pinned_limit: usize,
}

impl Default for ContextWindowPolicy {
    fn default() -> Self {
        Self {
            recent_non_pinned_limit: 64,
        }
    }
}

/// Runtime values required by the prompt condition vocabulary.  Authored
/// snapshot facts remain owned by the assembler; these values are supplied by
/// the current model/runtime admission step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SceneImageProtocol {
    Remote,
    Local,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PromptRuntimeFacts {
    pub provider_id: Option<String>,
    pub provider_label: Option<String>,
    pub input_scopes: Vec<String>,
    pub output_scopes: Vec<String>,
    pub scene_generation_enabled: bool,
    pub avatar_generation_enabled: bool,
    pub is_local_image_generation_model: bool,
    pub is_scene_generation_local_image_model: bool,
    /// Which scene image protocol the chat prompt asks for; none when scene
    /// generation is off or resolves no image model.
    pub scene_image_protocol: Option<SceneImageProtocol>,
    pub dynamic_memory_enabled: bool,
    /// Whether this turn asks its model to reason: the user's setting, not
    /// the model's capability. A direct chat resolves the conversation's
    /// setting, then the model's; a group chat reads only the model's own
    /// setting.
    pub reasoning_enabled: bool,
    pub has_active_scheduled_note: bool,
    pub time_awareness_enabled: bool,
    pub companion_mode_enabled: bool,
    /// Messages on the branch up to the source, not only the sent window.
    pub conversation_message_count: Option<usize>,
}

impl PromptRuntimeFacts {
    fn validate(&self) -> Result<(), crate::ValidationError> {
        for (field, value) in [
            ("context_runtime.provider_id", self.provider_id.as_deref()),
            (
                "context_runtime.provider_label",
                self.provider_label.as_deref(),
            ),
        ] {
            if let Some(value) = value {
                crate::validation::validate_text(
                    field,
                    value,
                    crate::validation::MAX_DISPLAY_CHARS,
                    false,
                )?;
            }
        }
        for scopes in [self.input_scopes.as_slice(), self.output_scopes.as_slice()] {
            for scope in scopes {
                crate::validation::validate_text(
                    "context_runtime.scope",
                    scope,
                    crate::validation::MAX_DISPLAY_CHARS,
                    false,
                )?;
            }
        }
        Ok(())
    }
}

/// Pre-resolved authored/runtime strings which the pure prompt renderer cannot
/// derive from booleans. `None` means the value is unavailable; the assembler
/// must not manufacture a replacement.
/// How a subject of a local scene image is named in the chat prompt's scene
/// protocol: by its LoRA's trigger keywords (empty when the LoRA has none),
/// or by the generic subject filler when it has no LoRA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SceneLoraBinding {
    Keywords(String),
    NoLora,
}

/// One subject a reply's local scene image may show: its name, whether it is
/// the persona, and its LoRA binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SceneCastLora {
    pub name: String,
    pub persona: bool,
    pub binding: SceneLoraBinding,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PromptRuntimeValues {
    /// The character's and persona's local scene LoRA bindings; set only when
    /// the chat asks for the local scene image protocol, and the persona's only
    /// when the chat has a persona.
    pub character_scene_lora: Option<SceneLoraBinding>,
    pub persona_scene_lora: Option<SceneLoraBinding>,
    /// Every subject's binding for the local scene image protocol, the
    /// characters first; set only when the chat asks for it.
    pub scene_cast_lora: Option<Vec<SceneCastLora>>,
    pub content_rules: Option<String>,
    pub companion_state: Option<String>,
    pub scheduled_notes: Option<String>,
    pub date: Option<String>,
    pub date_full: Option<String>,
    pub weekday: Option<String>,
    pub time_hour: Option<String>,
    pub time_minute: Option<String>,
    pub time_second: Option<String>,
    pub time_full: Option<String>,
    pub time_12hour_format: Option<String>,
    pub time_timezone: Option<String>,
    pub time_timezone_name: Option<String>,
    pub datetime_iso: Option<String>,
}

impl PromptRuntimeValues {
    fn validate(&self) -> Result<(), crate::ValidationError> {
        for (field, value) in [
            (
                "context_runtime_values.content_rules",
                self.content_rules.as_deref(),
            ),
            (
                "context_runtime_values.companion_state",
                self.companion_state.as_deref(),
            ),
            (
                "context_runtime_values.scheduled_notes",
                self.scheduled_notes.as_deref(),
            ),
        ] {
            if let Some(value) = value {
                crate::validation::validate_text(
                    field,
                    value,
                    crate::validation::MAX_AUTHORED_TEXT_BYTES,
                    false,
                )?;
            }
        }
        for (field, binding) in [
            (
                "context_runtime_values.character_scene_lora",
                &self.character_scene_lora,
            ),
            (
                "context_runtime_values.persona_scene_lora",
                &self.persona_scene_lora,
            ),
        ] {
            if let Some(SceneLoraBinding::Keywords(keywords)) = binding {
                crate::validation::validate_text(
                    field,
                    keywords,
                    crate::validation::MAX_AUTHORED_TEXT_BYTES,
                    true,
                )?;
            }
        }
        for subject in self.scene_cast_lora.iter().flatten() {
            crate::validation::validate_text(
                "context_runtime_values.scene_cast_lora.name",
                &subject.name,
                crate::validation::MAX_AUTHORED_TEXT_BYTES,
                true,
            )?;
            if let SceneLoraBinding::Keywords(keywords) = &subject.binding {
                crate::validation::validate_text(
                    "context_runtime_values.scene_cast_lora.keywords",
                    keywords,
                    crate::validation::MAX_AUTHORED_TEXT_BYTES,
                    true,
                )?;
            }
        }
        for (field, value) in [
            ("context_runtime_values.date", self.date.as_deref()),
            (
                "context_runtime_values.date_full",
                self.date_full.as_deref(),
            ),
            ("context_runtime_values.weekday", self.weekday.as_deref()),
            (
                "context_runtime_values.time_hour",
                self.time_hour.as_deref(),
            ),
            (
                "context_runtime_values.time_minute",
                self.time_minute.as_deref(),
            ),
            (
                "context_runtime_values.time_second",
                self.time_second.as_deref(),
            ),
            (
                "context_runtime_values.time_full",
                self.time_full.as_deref(),
            ),
            (
                "context_runtime_values.time_12hour_format",
                self.time_12hour_format.as_deref(),
            ),
            (
                "context_runtime_values.time_timezone",
                self.time_timezone.as_deref(),
            ),
            (
                "context_runtime_values.time_timezone_name",
                self.time_timezone_name.as_deref(),
            ),
            (
                "context_runtime_values.datetime_iso",
                self.datetime_iso.as_deref(),
            ),
        ] {
            if let Some(value) = value {
                crate::validation::validate_text(
                    field,
                    value,
                    crate::validation::MAX_DISPLAY_CHARS * 4,
                    false,
                )?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryPromptLine {
    pub memory_id: Option<lettuce_types::MemoryId>,
    pub match_score_basis_points: Option<i32>,
    pub text: String,
    pub observed: Option<MemoryObservation>,
}

/// When a memory was observed; the application renders the words from the
/// prompt catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryObservation {
    /// Local observation time as `YYYY-MM-DD HH:MM`.
    pub local_time: String,
    pub relative: RelativeTime,
}

/// The relative-time buckets for an observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelativeTime {
    JustNow,
    Yesterday,
    Tomorrow,
    Ago { count: u64, unit: ElapsedUnit },
    In { count: u64, unit: ElapsedUnit },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElapsedUnit {
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Year,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecalledSummaryLine {
    pub text: String,
    pub time_start: Option<TimestampMillis>,
    pub time_end: Option<TimestampMillis>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryContribution {
    pub attribution: MemoryAttribution,
    pub summary: Option<String>,
    pub recalled_summaries: Vec<RecalledSummaryLine>,
    pub key_memories: Vec<MemoryPromptLine>,
    pub perspective_memories: Vec<MemoryPromptLine>,
}

impl MemoryContribution {
    fn validate(&self) -> Result<(), crate::ValidationError> {
        if let Some(summary) = &self.summary {
            crate::validation::validate_text(
                "memory_contribution.summary",
                summary,
                crate::validation::MAX_GUIDANCE_BYTES,
                false,
            )?;
        }
        for line in &self.recalled_summaries {
            crate::validation::validate_text(
                "memory_contribution.recalled_summary",
                &line.text,
                crate::validation::MAX_GUIDANCE_BYTES,
                false,
            )?;
        }
        for line in self.key_memories.iter().chain(&self.perspective_memories) {
            crate::validation::validate_text(
                "memory_contribution.memory",
                &line.text,
                crate::validation::MAX_GUIDANCE_BYTES,
                false,
            )?;
            if let Some(observed) = &line.observed {
                crate::validation::validate_text(
                    "memory_contribution.observed",
                    &observed.local_time,
                    crate::validation::MAX_DISPLAY_CHARS,
                    false,
                )?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SafetyContext {
    Standard,
    Restricted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "details", rename_all = "snake_case")]
pub enum ProviderContextPart {
    Text {
        text: String,
    },
    MediaAsset {
        asset_id: AssetId,
        role: MediaAssetRole,
    },
    ToolCall(crate::TranscriptToolCall),
    ToolResult(crate::TranscriptToolResult),
}

impl ProviderContextPart {
    fn validate(&self) -> Result<(), crate::ValidationError> {
        match self {
            Self::Text { text } => crate::validation::validate_text(
                "provider_context_part.text",
                text,
                crate::validation::MAX_AUTHORED_TEXT_BYTES,
                false,
            )?,
            Self::ToolCall(call) => call.validate()?,
            Self::ToolResult(result) => result.validate()?,
            Self::MediaAsset { .. } => {}
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderNeutralMessage {
    pub role: MessageRole,
    pub parts: Vec<ProviderContextPart>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderNeutralContext {
    pub messages: Vec<ProviderNeutralMessage>,
    pub attributions: ContextAttributions,
    pub budget: ContextBudgetReport,
}

impl ProviderNeutralContext {
    pub fn validate(&self) -> Result<(), crate::ValidationError> {
        if let Some(prompt) = &self.attributions.prompt {
            if prompt.revision.get() == 0 {
                return Err(crate::ValidationError::ZeroRevision);
            }
            crate::validation::validate_unique(
                "provider_context.prompt_entry_ids",
                prompt.selected_entry_ids.iter().copied(),
            )?;
        }
        for lorebook in &self.attributions.lorebooks {
            if lorebook.revision.get() == 0 {
                return Err(crate::ValidationError::ZeroRevision);
            }
            crate::validation::validate_unique(
                "provider_context.lorebook_entry_ids",
                lorebook.activated_entry_ids.iter().copied(),
            )?;
        }
        if let Some(sources) = &self.attributions.used_sources {
            sources.validate()?;
        }
        let mut tool_calls = std::collections::HashMap::new();
        let mut tool_results = std::collections::HashSet::new();
        for message in &self.messages {
            for part in &message.parts {
                part.validate()?;
                match part {
                    ProviderContextPart::ToolCall(call) => {
                        if message.role != MessageRole::Assistant {
                            return Err(crate::ValidationError::Invariant {
                                field: "provider_context.tool_call_role",
                            });
                        }
                        if tool_calls
                            .insert(
                                call.execution_id,
                                (call.name.as_str(), call.provider_call_id.as_deref()),
                            )
                            .is_some()
                        {
                            return Err(crate::ValidationError::Duplicate {
                                field: "provider_context.tool_call",
                            });
                        }
                    }
                    ProviderContextPart::ToolResult(result) => {
                        if message.role != MessageRole::User {
                            return Err(crate::ValidationError::Invariant {
                                field: "provider_context.tool_result_role",
                            });
                        }
                        let Some((name, provider_call_id)) = tool_calls.get(&result.execution_id)
                        else {
                            return Err(crate::ValidationError::InvalidReference {
                                field: "provider_context.tool_result",
                            });
                        };
                        if *name != result.name
                            || *provider_call_id != result.provider_call_id.as_deref()
                        {
                            return Err(crate::ValidationError::Invariant {
                                field: "provider_context.tool_result_identity",
                            });
                        }
                        if !tool_results.insert(result.execution_id) {
                            return Err(crate::ValidationError::Duplicate {
                                field: "provider_context.tool_result",
                            });
                        }
                    }
                    ProviderContextPart::Text { .. } | ProviderContextPart::MediaAsset { .. } => {}
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextAttributions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_sources: Option<UsedContextSources>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_snapshot: Option<UsageRecordSnapshot>,
    pub prompt: Option<PromptAttribution>,
    pub lorebooks: Vec<LorebookAttribution>,
    pub memory: Option<MemoryAttribution>,
    /// What each source contributed to the prompt, recorded when the context
    /// was assembled; `None` for a context assembled before sections were
    /// recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sections: Option<Vec<ContextSection>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsedContextSources {
    pub lorebook_entries: Vec<UsedLorebookEntry>,
    pub memories: Vec<UsedMemory>,
    pub memory_summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsedLorebookEntry {
    pub lorebook_id: lettuce_types::LorebookId,
    pub entry_id: lettuce_types::LorebookEntryId,
    pub lorebook_name: String,
    pub title: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsedMemory {
    pub memory_id: Option<lettuce_types::MemoryId>,
    pub text: String,
    pub match_score_basis_points: Option<i32>,
}

impl UsedContextSources {
    fn validate(&self) -> Result<(), crate::ValidationError> {
        for entry in &self.lorebook_entries {
            crate::validation::validate_text(
                "used_sources.lorebook_text",
                &entry.text,
                crate::validation::MAX_AUTHORED_TEXT_BYTES,
                false,
            )?;
        }
        for memory in &self.memories {
            crate::validation::validate_text(
                "used_sources.memory_text",
                &memory.text,
                crate::validation::MAX_GUIDANCE_BYTES,
                false,
            )?;
        }
        if let Some(summary) = &self.memory_summary {
            crate::validation::validate_text(
                "used_sources.memory_summary",
                summary,
                crate::validation::MAX_GUIDANCE_BYTES,
                false,
            )?;
        }
        Ok(())
    }
}

/// The kind of source a prompt section came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextSectionKind {
    Character,
    Persona,
    Scene,
    Lorebook,
    Memories,
    AuthorNote,
    CompanionState,
    ScheduledNotes,
    GroupCast,
    PromptEntry,
    History,
    Media,
    Tools,
}

/// One source's share of a prompt: the character, the persona, one
/// activated lorebook entry, one prompt entry and so on, with the tokens its
/// text is estimated to take.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextSection {
    pub kind: ContextSectionKind,
    pub label: Option<String>,
    pub estimated_tokens: u32,
}

impl ContextAttributions {
    pub fn validate(&self) -> Result<(), crate::ValidationError> {
        if let Some(sources) = &self.used_sources {
            sources.validate()?;
        }
        if let Some(prompt) = &self.prompt {
            if prompt.revision.get() == 0 {
                return Err(crate::ValidationError::ZeroRevision);
            }
            crate::validation::validate_unique(
                "context_attributions.prompt_entries",
                prompt.selected_entry_ids.iter().copied(),
            )?;
        }
        crate::validation::validate_unique(
            "context_attributions.lorebooks",
            self.lorebooks.iter().map(|book| book.lorebook_id),
        )?;
        for book in &self.lorebooks {
            if book.revision.get() == 0 {
                return Err(crate::ValidationError::ZeroRevision);
            }
            crate::validation::validate_unique(
                "context_attributions.lorebook_entries",
                book.activated_entry_ids.iter().copied(),
            )?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextBudgetReport {
    pub selected_messages: u32,
    pub omitted_messages: u32,
    pub input_bytes: u32,
    /// A conservative estimate intended for admission and reporting. It is
    /// not a provider tokenizer result.
    pub estimated_input_tokens: u32,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeakerPolicyRequest {
    pub conversation_id: ConversationId,
    pub branch_id: ConversationBranchId,
    pub operation: GenerationOperation,
    pub forced_speaker: Option<ConversationParticipantId>,
    pub mention_source: Option<ConversationParticipantId>,
    pub participants: Vec<SpeakerParticipantState>,
    pub prior_speaker: Option<ConversationParticipantId>,
    pub timeline: Vec<TimelineItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpeakerParticipantState {
    pub id: ConversationParticipantId,
    pub eligible: bool,
    pub muted: bool,
    pub speak_count: u32,
    pub last_spoke_turn: Option<GenerationTurnId>,
    pub last_spoke_at: Option<TimestampMillis>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelResolveRequest {
    pub conversation_id: ConversationId,
    pub operation: GenerationOperation,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InferenceRequest {
    pub turn_id: GenerationTurnId,
    pub attempt_id: GenerationAttemptId,
    pub operation: GenerationOperation,
    pub profile: ResolvedInferenceProfile,
    pub context: ProviderNeutralContext,
    pub cancellation: Option<JobId>,
    pub stream_sink: Option<lettuce_types::RequestId>,
    pub media_grants: Vec<lettuce_types::AssetId>,
    pub tools: Option<crate::ToolRequest>,
    /// Lets a local runtime reuse the previous turn's prompt; set to the
    /// conversation for chat turns.
    #[serde(default)]
    pub prompt_cache_key: Option<String>,
}

impl InferenceRequest {
    pub fn validate(&self) -> Result<(), crate::ValidationError> {
        self.context.validate()?;
        match (self.profile.tool_policy, &self.tools) {
            (ToolPolicy::Disabled, None) => {}
            (ToolPolicy::Disabled, Some(_))
            | (ToolPolicy::Allowed | ToolPolicy::Required, None) => {
                return Err(crate::ValidationError::Invariant {
                    field: "inference_request.tools",
                });
            }
            (ToolPolicy::Allowed, Some(tools)) => tools.validate()?,
            (ToolPolicy::Required, Some(tools)) => {
                tools.validate()?;
                if !matches!(
                    tools.choice,
                    crate::ToolChoice::Required | crate::ToolChoice::Named { .. }
                ) {
                    return Err(crate::ValidationError::Invariant {
                        field: "inference_request.tool_choice",
                    });
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedInferenceProfile {
    pub chat_profile: lettuce_models::ResolvedChatProfile,
    pub tool_policy: ToolPolicy,
    pub output_policy: OutputPolicy,
    pub safety_policy: SafetyContext,
    pub correlation_id: Option<lettuce_types::RequestId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPolicy {
    Disabled,
    Allowed,
    Required,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputPolicy {
    Plain,
    Structured,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferenceCandidate {
    pub ordinal: u16,
    pub parts: Vec<MessagePart>,
    pub tool_calls: Vec<crate::ProposedToolCall>,
    pub provider_replay: Option<ReplayArtifactRef>,
    /// Images the model returned with the reply; finalization stores each as
    /// a media asset and references it from the message.
    #[serde(default)]
    pub media: Vec<GeneratedMedia>,
}

/// One image a model returned, still in the provider's base64 form.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneratedMedia {
    pub mime_type: String,
    pub base64_data: String,
}

impl GeneratedMedia {
    /// Reads a `data:image/...;base64,` URL; other URLs are not generated media.
    #[must_use]
    pub fn from_data_url(url: &str) -> Option<Self> {
        let (prefix, data) = url.trim().split_once(";base64,")?;
        let mime_type = prefix.strip_prefix("data:")?;
        Self::from_inline(mime_type, data)
    }

    /// An inline image part; a non-image MIME type or empty data is not one.
    #[must_use]
    pub fn from_inline(mime_type: &str, base64_data: &str) -> Option<Self> {
        let media = Self {
            mime_type: mime_type.trim().to_ascii_lowercase(),
            base64_data: base64_data.trim().to_owned(),
        };
        media.validate().is_ok().then_some(media)
    }

    pub fn validate(&self) -> Result<(), crate::ValidationError> {
        let subtype = self.mime_type.strip_prefix("image/").unwrap_or_default();
        if subtype.is_empty()
            || self.mime_type.len() > 128
            || !self
                .mime_type
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b';')
            || self.base64_data.is_empty()
        {
            return Err(crate::ValidationError::InvalidValue {
                field: "inference_candidate.media",
            });
        }
        Ok(())
    }
}

impl std::fmt::Debug for GeneratedMedia {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GeneratedMedia")
            .field("mime_type", &self.mime_type)
            .field("base64_bytes", &self.base64_data.len())
            .finish()
    }
}

impl InferenceCandidate {
    /// Whether the candidate carries text or an image worth keeping.
    #[must_use]
    pub fn has_visible_output(&self) -> bool {
        !self.media.is_empty()
            || self
                .parts
                .iter()
                .any(|part| matches!(part, MessagePart::Text { text } if !text.trim().is_empty()))
    }

    pub fn validate(&self) -> Result<(), crate::ValidationError> {
        for part in &self.parts {
            part.validate()?;
        }
        for media in &self.media {
            media.validate()?;
        }
        for call in &self.tool_calls {
            call.validate()?;
        }
        crate::validation::validate_unique(
            "inference_candidate.provider_call_ids",
            self.tool_calls
                .iter()
                .filter_map(|call| call.provider_call_id.as_deref()),
        )?;
        if let Some(replay) = &self.provider_replay {
            replay.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct ProviderReportedCost(f64);

impl Eq for ProviderReportedCost {}

impl ProviderReportedCost {
    pub fn new(value: f64) -> Option<Self> {
        (value.is_finite() && value >= 0.0).then_some(Self(value))
    }

    pub fn get(self) -> f64 {
        self.0
    }

    pub fn checked_add(self, other: Self) -> Option<Self> {
        Self::new(self.0 + other.0)
    }
}

impl TryFrom<f64> for ProviderReportedCost {
    type Error = &'static str;

    fn try_from(value: f64) -> Result<Self, Self::Error> {
        Self::new(value).ok_or("provider cost must be finite and nonnegative")
    }
}

impl From<ProviderReportedCost> for f64 {
    fn from(value: ProviderReportedCost) -> Self {
        value.get()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InferenceUsage {
    #[serde(default)]
    pub provider_reported_cost: Option<ProviderReportedCost>,
    #[serde(default)]
    pub cache_write_tokens: Option<u64>,
    #[serde(default)]
    pub web_search_requests: Option<u64>,
    #[serde(default)]
    pub cached_input_tokens: Option<u64>,
    #[serde(default)]
    pub reasoning_tokens: Option<u64>,
    #[serde(default)]
    pub image_tokens: Option<u64>,
    #[serde(default)]
    pub audio_tokens: Option<u64>,
    /// The total the provider reported; `input + output` when it reported none.
    #[serde(default)]
    pub total_tokens: Option<u64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl InferenceUsage {
    /// The reported total, else input plus output.
    #[must_use]
    pub const fn effective_total_tokens(&self) -> u64 {
        match self.total_tokens {
            Some(total) => total,
            None => self.input_tokens.saturating_add(self.output_tokens),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferenceOutcome {
    pub provider_response_id: Option<String>,
    pub candidates: Vec<InferenceCandidate>,
    pub usage: Option<InferenceUsage>,
    pub finish_reason: FinishReason,
    /// Provider-native finish reason for diagnostics and compatibility.
    pub provider_finish_reason: Option<String>,
    /// Bounded request identifier returned in the provider's response headers.
    pub provider_request_id: Option<String>,
    pub warning_codes: Vec<InferenceWarningCode>,
}

impl InferenceOutcome {
    pub fn validate(&self) -> Result<(), crate::ValidationError> {
        if self.candidates.is_empty() {
            return Err(crate::ValidationError::InvalidValue {
                field: "inference_outcome.candidates",
            });
        }
        for candidate in &self.candidates {
            candidate.validate()?;
        }
        let candidates_with_tools = self
            .candidates
            .iter()
            .filter(|candidate| !candidate.tool_calls.is_empty())
            .count();
        if candidates_with_tools > 0 && self.candidates.len() != 1 {
            return Err(crate::ValidationError::Invariant {
                field: "inference_outcome.tool_candidate",
            });
        }
        crate::validation::validate_unique(
            "inference_outcome.candidate_ordinals",
            self.candidates.iter().map(|candidate| candidate.ordinal),
        )?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FinishReason {
    Stop,
    Length,
    Cancelled,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InferenceWarningCode {
    Truncated,
    SafetyTransformed,
    ProviderDegraded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaRequest {
    pub turn_id: GenerationTurnId,
    pub asset_ids: Vec<lettuce_types::AssetId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRequest {
    pub conversation_id: ConversationId,
    pub branch_id: ConversationBranchId,
    pub source_message_id: Option<MessageId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryResult {
    pub revision_id: Option<lettuce_types::MemoryRevisionId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionRequest {
    pub conversation_id: ConversationId,
    pub turn_id: GenerationTurnId,
    pub message_revision_id: MessageRevisionId,
    pub effective_time: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionEffectProposal {
    pub effect_id: lettuce_types::CompanionEffectId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<UsageRecordSnapshot>,
    pub turn_id: GenerationTurnId,
    pub attempt_id: GenerationAttemptId,
    pub outcome: UsageOutcome,
    pub usage: UsageCounters,
    pub model_profile_id: Option<lettuce_types::ModelProfileId>,
    pub model_revision: Option<lettuce_types::Revision>,
    pub provider_account_id: Option<lettuce_types::ProviderAccountId>,
    pub provider_account_revision: Option<lettuce_types::Revision>,
    pub recorded_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UsageRecordSnapshot {
    pub character_id: Option<lettuce_types::CharacterId>,
    pub character_name: Option<String>,
    pub model_name: Option<String>,
    pub provider_kind: Option<String>,
    pub provider_label: Option<String>,
    pub operation_kind: Option<String>,
    pub finish_reason: Option<String>,
    pub error_message: Option<String>,
    pub memory_tokens: Option<u64>,
    pub summary_tokens: Option<u64>,
    pub provider_response_id: Option<String>,
}

impl UsageRecord {
    pub fn validate(&self) -> Result<(), crate::ValidationError> {
        let model_pair_complete = self.model_profile_id.is_some() == self.model_revision.is_some();
        let provider_pair_complete =
            self.provider_account_id.is_some() == self.provider_account_revision.is_some();
        if !model_pair_complete || !provider_pair_complete {
            return Err(crate::ValidationError::InvalidReference {
                field: "usage_record.provenance_pair",
            });
        }
        match &self.usage {
            UsageCounters::Known(_) => {
                if self.model_profile_id.is_none() || self.provider_account_id.is_none() {
                    return Err(crate::ValidationError::InvalidReference {
                        field: "usage_record.known_provenance",
                    });
                }
            }
            UsageCounters::Unavailable(_) => {}
        }
        if self
            .model_revision
            .is_some_and(|revision| revision.get() == 0)
            || self
                .provider_account_revision
                .is_some_and(|revision| revision.get() == 0)
        {
            return Err(crate::ValidationError::ZeroRevision);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum UsageCounters {
    Known(InferenceUsage),
    Unavailable(UsageUnavailableReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageUnavailableReason {
    NotAdmitted,
    CancelledBeforeResponse,
    ProviderOmitted,
    TransportFailed,
    Imported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageOutcome {
    Succeeded,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderFailureKind {
    CredentialRejected,
    RequestRejected,
    Unavailable,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderFailure {
    pub kind: ProviderFailureKind,
    pub status: u16,
    pub code: Option<String>,
    pub message: Option<String>,
    pub request_id: Option<String>,
}

impl std::fmt::Debug for ProviderFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderFailure")
            .field("kind", &self.kind)
            .field("status", &self.status)
            .field("code", &self.code)
            .field("message", &self.message.as_ref().map(|_| "[REDACTED]"))
            .field("request_id", &self.request_id)
            .finish()
    }
}

/// Status, code and request id. The provider's message can quote the prompt,
/// so it is left out of what gets logged.
impl std::fmt::Display for ProviderFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "HTTP {}", self.status)?;
        if let Some(code) = &self.code {
            write!(formatter, ", {code}")?;
        }
        if let Some(request_id) = &self.request_id {
            write!(formatter, ", request {request_id}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
pub enum PortError {
    #[error("conversation dependency is unavailable")]
    Unavailable,
    #[error("conversation dependency rejected the operation")]
    Rejected,
    #[error("conversation dependency returned no result")]
    Empty,
    #[error("provider response could not be processed")]
    InvalidResponse,
    #[error("conversation operation was cancelled")]
    Cancelled,
    #[error("provider request failed ({0})")]
    Provider(ProviderFailure),
}

impl PortError {
    /// Whether `message` is the text this error was recorded with. Builds
    /// before 3.0.2 recorded provider failures without their status.
    #[must_use]
    pub fn matches_recorded_message(&self, message: &str) -> bool {
        message == self.to_string()
            || (matches!(self, Self::Provider(_)) && message == "provider request failed")
    }
}

/// Redacted failures emitted while assembling provider-neutral context.
///
/// Variants intentionally carry no authored text, provider payload, or
/// dependency error. Callers can map these stable categories to UX and
/// telemetry without accidentally logging prompt content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ContextAssemblyError {
    #[error("context request is invalid: {reason}")]
    InvalidRequest { reason: crate::ValidationError },
    #[error("conversation is unavailable")]
    ConversationUnavailable,
    #[error("snapshot is unavailable ({kind:?})")]
    SnapshotUnavailable { kind: SnapshotDocumentKind },
    #[error("snapshot is invalid ({kind:?})")]
    SnapshotInvalid { kind: SnapshotDocumentKind },
    #[error("prompt rendering failed: {reason}")]
    PromptRender { reason: &'static str },
    #[error("lorebook activation failed: {reason}")]
    LorebookActivation { reason: &'static str },
    #[error("conversation speaker is missing")]
    MissingSpeaker,
    #[error("conversation timeline is invalid: {reason}")]
    InvalidTimeline { reason: &'static str },
    #[error("context part is unsupported: {reason}")]
    UnsupportedPart { reason: &'static str },
    #[error("context exceeds its size limit: {reason}")]
    SizeLimit { reason: &'static str },
    #[error("built-in runtime prompt text is unavailable: {reason}")]
    RuntimeTextUnavailable { reason: &'static str },
}

#[async_trait]
pub trait LaunchResolver: Send + Sync {
    async fn resolve(&self, request: LaunchResolveRequest) -> Result<LaunchResolution, PortError>;
}

#[async_trait]
pub trait ContextAssembler: Send + Sync {
    async fn assemble(
        &self,
        request: ContextRequest,
    ) -> Result<ProviderNeutralContext, ContextAssemblyError>;
}

#[async_trait]
pub trait SpeakerPolicy: Send + Sync {
    async fn choose(
        &self,
        request: SpeakerPolicyRequest,
    ) -> Result<crate::generation::SelectedSpeakerDecision, PortError>;
}

#[async_trait]
pub trait ModelResolver: Send + Sync {
    async fn resolve(
        &self,
        request: ModelResolveRequest,
    ) -> Result<ResolvedInferenceProfile, PortError>;
}

#[async_trait]
pub trait InferencePort: Send + Sync {
    async fn run(&self, request: InferenceRequest) -> Result<InferenceOutcome, PortError>;
}

#[async_trait]
pub trait MediaPort: Send + Sync {
    async fn validate_assets(&self, request: MediaRequest) -> Result<(), PortError>;
}

#[async_trait]
pub trait MemoryPort: Send + Sync {
    async fn resolve(&self, request: MemoryRequest) -> Result<MemoryResult, PortError>;
}

#[async_trait]
pub trait CompanionPort: Send + Sync {
    async fn propose(
        &self,
        request: CompanionRequest,
    ) -> Result<Vec<CompanionEffectProposal>, PortError>;
}

#[async_trait]
pub trait UsagePort: Send + Sync {
    async fn record(&self, record: UsageRecord) -> Result<UsageEventId, PortError>;
}

#[async_trait]
pub trait JobPort: Send + Sync {
    async fn start(&self, spec: AttemptJobSpec) -> Result<JobId, PortError>;
    async fn cancel(&self, job_id: JobId) -> Result<(), PortError>;
    async fn emit(&self, event: GenerationCheckpointEnvelope) -> Result<(), PortError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptJobSpec {
    pub turn_id: GenerationTurnId,
    pub attempt_id: GenerationAttemptId,
    pub idempotency_key: IdempotencyKey,
}

#[async_trait]
pub trait Clock: Send + Sync {
    async fn now(&self) -> Result<TimestampMillis, PortError>;
}

#[async_trait]
pub trait ConversationApplication: Send + Sync {
    async fn send(&self, command: SendConversation) -> Result<SendConversationResult, PortError>;
    async fn continue_generation(
        &self,
        command: ContinueConversation,
    ) -> Result<ContinueConversationResult, PortError>;
    async fn regenerate(
        &self,
        command: RegenerateCandidate,
    ) -> Result<RegenerateCandidateResult, PortError>;
    async fn retry(&self, command: RetryGeneration) -> Result<RetryGenerationResult, PortError>;
    async fn cancel(
        &self,
        command: crate::commands::CancelGeneration,
    ) -> Result<CancelGenerationResult, PortError>;
    async fn get_operation(
        &self,
        conversation_id: ConversationId,
        operation_id: OperationRecordId,
    ) -> Result<OperationRecord, PortError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_provider_failure_names_its_status_and_code_but_not_its_message() {
        let mut failure = super::ProviderFailure {
            kind: super::ProviderFailureKind::RequestRejected,
            status: 402,
            code: Some("insufficient_quota".into()),
            message: Some("private provider text".into()),
            request_id: Some("req-1".into()),
        };
        assert_eq!(
            super::PortError::Provider(failure.clone()).to_string(),
            "provider request failed (HTTP 402, insufficient_quota, request req-1)"
        );
        failure.code = None;
        failure.request_id = None;
        assert_eq!(failure.to_string(), "HTTP 402");
    }

    #[test]
    fn provider_failures_recorded_without_their_status_still_match() {
        let failure = super::PortError::Provider(super::ProviderFailure {
            kind: super::ProviderFailureKind::Unavailable,
            status: 503,
            code: None,
            message: None,
            request_id: None,
        });
        assert!(failure.matches_recorded_message("provider request failed"));
        assert!(failure.matches_recorded_message("provider request failed (HTTP 503)"));
        assert!(!failure.matches_recorded_message("provider request failed (HTTP 402)"));
        assert!(!super::PortError::Empty.matches_recorded_message("provider request failed"));
    }

    #[test]
    fn context_request_requires_a_source_message_in_the_timeline() {
        let branch_id = ConversationBranchId::new();
        let request = ContextRequest {
            conversation_id: ConversationId::new(),
            branch_id,
            branch_path: vec![branch_id],
            source_message_id: MessageId::new(),
            operation: GenerationOperation::Send,
            swap_roles: false,
            guidance: None,
            window: ContextWindowPolicy::default(),
            selected_speaker: None,
            capabilities: ModelCapabilities::default(),
            safety: SafetyContext::Standard,
            prompt_runtime: PromptRuntimeFacts::default(),
            prompt_values: PromptRuntimeValues::default(),
            reference_time: TimestampMillis::new(0),
            usage_snapshot: None,
            memory: None,
            timeline: Vec::new(),
        };
        assert!(matches!(
            request.validate(),
            Err(crate::ValidationError::InvalidReference {
                field: "context_request.source_message_id"
            })
        ));
    }

    #[test]
    fn provider_context_parts_are_limited_to_text_and_media() {
        let context = ProviderNeutralContext {
            messages: vec![ProviderNeutralMessage {
                role: MessageRole::System,
                parts: vec![
                    ProviderContextPart::Text {
                        text: "rules".into(),
                    },
                    ProviderContextPart::MediaAsset {
                        asset_id: AssetId::new(),
                        role: MediaAssetRole::Inline,
                    },
                ],
            }],
            attributions: ContextAttributions::default(),
            budget: ContextBudgetReport {
                selected_messages: 1,
                omitted_messages: 0,
                input_bytes: 5,
                estimated_input_tokens: 2,
                truncated: false,
            },
        };
        assert!(context.validate().is_ok());
    }

    #[test]
    fn runtime_facts_and_memory_text_are_bounded() {
        let runtime = PromptRuntimeFacts {
            provider_label: Some("x".repeat(crate::validation::MAX_DISPLAY_CHARS + 1)),
            ..PromptRuntimeFacts::default()
        };
        assert!(runtime.validate().is_err());

        let memory = MemoryContribution {
            attribution: MemoryAttribution {
                revision_id: lettuce_types::MemoryRevisionId::new(),
            },
            summary: Some("summary".into()),
            recalled_summaries: Vec::new(),
            key_memories: vec![MemoryPromptLine {
                memory_id: None,
                match_score_basis_points: None,
                text: "a durable fact".into(),
                observed: Some(MemoryObservation {
                    local_time: "2026-09-11 10:00".into(),
                    relative: RelativeTime::Ago {
                        count: 2,
                        unit: ElapsedUnit::Hour,
                    },
                }),
            }],
            perspective_memories: Vec::new(),
        };
        assert!(memory.validate().is_ok());
    }

    #[test]
    fn pre_resolved_prompt_runtime_values_are_bounded_and_optional() {
        let values = PromptRuntimeValues {
            content_rules: Some("keep replies concise".into()),
            date: Some("2026-08-25".into()),
            ..PromptRuntimeValues::default()
        };
        assert!(values.validate().is_ok());
        let oversized = PromptRuntimeValues {
            companion_state: Some("x".repeat(crate::validation::MAX_AUTHORED_TEXT_BYTES + 1)),
            ..PromptRuntimeValues::default()
        };
        assert!(oversized.validate().is_err());
    }

    #[test]
    fn context_assembly_errors_do_not_include_authored_text() {
        let errors = [
            ContextAssemblyError::InvalidRequest {
                reason: crate::ValidationError::InvalidReference { field: "timeline" },
            },
            ContextAssemblyError::ConversationUnavailable,
            ContextAssemblyError::SnapshotUnavailable {
                kind: SnapshotDocumentKind::Prompt,
            },
            ContextAssemblyError::SnapshotInvalid {
                kind: SnapshotDocumentKind::Lorebook,
            },
            ContextAssemblyError::PromptRender {
                reason: "test reason",
            },
            ContextAssemblyError::LorebookActivation {
                reason: "test reason",
            },
            ContextAssemblyError::MissingSpeaker,
            ContextAssemblyError::InvalidTimeline {
                reason: "test reason",
            },
            ContextAssemblyError::UnsupportedPart {
                reason: "test reason",
            },
            ContextAssemblyError::SizeLimit {
                reason: "test reason",
            },
            ContextAssemblyError::RuntimeTextUnavailable {
                reason: "test reason",
            },
        ];
        for error in errors {
            assert!(!format!("{error:?}").contains("secret"));
            assert!(!error.to_string().contains("secret"));
        }
    }
}
