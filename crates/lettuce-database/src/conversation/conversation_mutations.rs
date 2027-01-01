//! Conversation mutations that open a generation turn.
//!
//! Every method here runs through the shared mutation kernel: an Immediate
//! transaction, a replay check on the operation token, the staged writes, the
//! operation record, and the outbox events. The generation-begin family adds
//! one rule of its own: a conversation may hold at most one live turn, so a
//! second begin while a turn is unsettled is a conflict.
//!
//! `append_event` is deliberately shaped differently: its signature carries no
//! conversation revision, so it reads the lifecycle instead of comparing and
//! swapping it, and it leaves the conversation revision and outbox untouched.

use lettuce_conversations::{
    ArchiveConversation, ArchiveConversationResult, ArtifactError, AssetReferenceDelta,
    AssetReferenceState, AttachAttemptJob, AttachAttemptJobResult, BeginGeneration, BranchResult,
    CancelGeneration, ChooseCandidate, ChooseCandidateResult, ContinueConversation,
    ContinueConversationResult, ConversationBranch, ConversationKind, ConversationLifecycle,
    ConversationOutboxEvent, ConversationRepository, ConversationRepositoryError,
    DeleteMessageOutcome, DescendantPolicy, EditMessage, EditMessageResult, EditResult,
    FinalizationDraft, ForkBranch, ForkBranchResult, GenerationAttempt, GenerationAttemptStatus,
    GenerationCancellation, GenerationCheckpointEnvelope, GenerationCheckpointEvent,
    GenerationFailure, GenerationFailureCode, GenerationFailureResult, GenerationFinalization,
    GenerationFinalizationResult, GenerationInput, GenerationInterruptionResult,
    GenerationOperation, GenerationRecovery, GenerationRecoveryResult, GenerationTarget,
    GenerationTurn, GenerationTurnStatus, Message, MessageCandidate, MessageDraft, MessagePart,
    OperationKind, OperationResultRef, OperationToken, ParticipantPolicyResult, PrepareGeneration,
    PreparedConversationSettingsUpdate, RegenerateCandidate, RegenerateCandidateResult,
    RenameConversation, RenameConversationResult, RequestCancellationResult, ResolveGroupSpeaker,
    ResolveGroupSpeakerResult, RestoreConversation, RestoreConversationResult, RetryGeneration,
    RetryGenerationResult, SelectBranch, SelectBranchResult, SelectedSpeakerDecision,
    SendConversation, SendConversationResult, SettingsCasRequirement, SettingsResult,
    SettleCancellation, SettleCancellationResult, SnapshotSelection, TombstoneMessage,
    TombstoneMessageResult, TombstoneResult, UpdateMessageFlags, UpdateMessageFlagsResult,
    UpdateParticipantPolicy, attempt_job_idempotency_key,
};
use lettuce_types::{
    AssetId, ConversationBranchId, ConversationId, ConversationParticipantId, GenerationAttemptId,
    GenerationTurnId, MessageCandidateId, MessageId, MessageRevisionId, Revision, TimestampMillis,
    UsageEventId,
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Serialize;

use crate::{
    Database, conversation::conversation_artifact_adapter, conversation::conversation_creator,
    conversation::conversation_mutation_kernel as kernel, conversation::conversation_query,
    conversation::conversation_vertical_slice as slice,
};

const SQLITE_CONSTRAINT_UNIQUE: i32 = 2067;
const SQLITE_CONSTRAINT_PRIMARYKEY: i32 = 1555;

const MESSAGE_SELECT_SQL: &str = "SELECT conversation_id, id, branch_id, parent_message_id, author_participant_id, role, logical_time, effective_time, visibility, pinned, scene_edited, timeline_ordinal, active_revision_id, active_candidate_id, revision, created_at, updated_at FROM conversation_messages WHERE conversation_id = ?1 AND id = ?2";

/// The attach path owns the repository-wide job uniqueness rule, so a hit on
/// the partial unique index is `JobInUse` rather than a storage fault.
fn map_attach_constraint(error: rusqlite::Error) -> ConversationRepositoryError {
    if let rusqlite::Error::SqliteFailure(code, Some(message)) = &error
        && code.code == rusqlite::ErrorCode::ConstraintViolation
        && code.extended_code == SQLITE_CONSTRAINT_UNIQUE
        && message == "UNIQUE constraint failed: generation_attempts.job_id"
    {
        return ConversationRepositoryError::JobInUse;
    }
    kernel::map_constraint(error)
}

/// A usage event is recorded once per conversation, so a reused id is a
/// caller conflict rather than a storage fault.
fn map_usage_constraint(error: rusqlite::Error) -> ConversationRepositoryError {
    if let rusqlite::Error::SqliteFailure(code, Some(message)) = &error
        && code.code == rusqlite::ErrorCode::ConstraintViolation
        && matches!(
            code.extended_code,
            SQLITE_CONSTRAINT_PRIMARYKEY | SQLITE_CONSTRAINT_UNIQUE
        )
        && message.contains("conversation_usage_refs")
    {
        return ConversationRepositoryError::Conflict;
    }
    kernel::map_constraint(error)
}

fn invalid(field: &'static str) -> ConversationRepositoryError {
    ConversationRepositoryError::Invalid(lettuce_conversations::ValidationError::InvalidReference {
        field,
    })
}

/// The composed turn key must survive a round trip through `IdempotencyKey`,
/// whose character cap is tighter than the column's, so an over-long caller
/// key is rejected before it can be written and then fail to hydrate.
const MAX_TURN_KEY_CHARS: usize = 128;

fn turn_key(
    kind: OperationKind,
    token: &OperationToken,
) -> Result<String, ConversationRepositoryError> {
    let key = kernel::turn_idempotency_key(kind, token);
    if key.chars().count() > MAX_TURN_KEY_CHARS {
        return Err(ConversationRepositoryError::Invalid(
            lettuce_conversations::ValidationError::TooLarge {
                field: "generation_turn.idempotency_key",
            },
        ));
    }
    Ok(key)
}

/// A checkpoint may only drive the turn through the stages the runtime owns.
/// Cancellation, settlement, and recovery each have their own mutation, which
/// is where the usage rows and outbox events a terminal turn needs are minted.
fn is_appendable_stage(status: GenerationTurnStatus) -> bool {
    matches!(
        status,
        GenerationTurnStatus::Preparing
            | GenerationTurnStatus::SelectingSpeaker
            | GenerationTurnStatus::ContextPrepared
            | GenerationTurnStatus::Running
            | GenerationTurnStatus::Finalizing
    )
}

fn advance_attempt_stage(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    attempt_id: GenerationAttemptId,
    stage: GenerationTurnStatus,
    now: TimestampMillis,
) -> Result<(), ConversationRepositoryError> {
    let (next_status, started_at, allowed): (&str, Option<i64>, &[&str]) = match stage {
        GenerationTurnStatus::Preparing => ("preparing", None, &["created", "preparing"]),
        GenerationTurnStatus::SelectingSpeaker | GenerationTurnStatus::ContextPrepared => {
            ("preparing", None, &["preparing"])
        }
        GenerationTurnStatus::Running | GenerationTurnStatus::Finalizing => (
            "running",
            Some(now.get()),
            &["created", "preparing", "running"],
        ),
        _ => return Err(ConversationRepositoryError::Conflict),
    };
    let current: Option<String> = transaction
        .query_row(
            "SELECT status FROM generation_attempts WHERE conversation_id = ?1 AND turn_id = ?2 AND id = ?3",
            params![
                conversation_id.to_string(),
                turn_id.to_string(),
                attempt_id.to_string(),
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(slice::db)?;
    let current = current.ok_or(ConversationRepositoryError::NotFound)?;
    if !allowed.contains(&current.as_str()) {
        return Err(ConversationRepositoryError::Conflict);
    }
    transaction
        .execute(
            "UPDATE generation_attempts SET status = ?4, started_at = COALESCE(started_at, ?5) WHERE conversation_id = ?1 AND turn_id = ?2 AND id = ?3",
            params![
                conversation_id.to_string(),
                turn_id.to_string(),
                attempt_id.to_string(),
                next_status,
                started_at,
            ],
        )
        .map_err(kernel::map_constraint)?;
    Ok(())
}

fn is_group(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<bool, ConversationRepositoryError> {
    transaction
        .query_row(
            "SELECT kind = 'group' FROM conversations WHERE id = ?1",
            [conversation_id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(slice::db)?
        .ok_or(ConversationRepositoryError::NotFound)
}

/// Speaker selection belongs to group conversations and role swapping to
/// direct ones. The 0008 triggers enforce both; checking here keeps the
/// caller's error class a domain validation rather than a storage conflict.
fn require_speaker_shape(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    forced_speaker: Option<ConversationParticipantId>,
    swap_roles: bool,
) -> Result<(), ConversationRepositoryError> {
    let group = is_group(transaction, conversation_id)?;
    if !group && forced_speaker.is_some() {
        return Err(invalid("generation_turn.direct_speaker"));
    }
    if group && swap_roles {
        return Err(invalid("generation_turn.swap_roles"));
    }
    if let Some(forced) = forced_speaker {
        require_effective_forced_speaker(transaction, conversation_id, forced)?;
    }
    Ok(())
}

/// A forced speaker must be an enabled member of the conversation now.
fn require_effective_forced_speaker(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    forced: ConversationParticipantId,
) -> Result<(), ConversationRepositoryError> {
    let conversation = conversation_value(transaction, conversation_id)?;
    let membership = group_membership_in(transaction, &conversation)?;
    if lettuce_conversations::is_effective_member(&conversation, membership.as_ref(), forced) {
        Ok(())
    } else {
        Err(invalid("generation_turn.forced_speaker"))
    }
}

/// Work already in flight settles even after the conversation is archived:
/// archiving is metadata, and a turn that cannot finish would strand its
/// attempt forever.
fn require_settleable(lifecycle: ConversationLifecycle) -> Result<(), ConversationRepositoryError> {
    match lifecycle {
        ConversationLifecycle::Active | ConversationLifecycle::Archived => Ok(()),
        ConversationLifecycle::Tombstoned => Err(ConversationRepositoryError::Conflict),
    }
}

/// Settings carry no conversation revision, so admission reads the lifecycle
/// directly instead of swapping it; like every mutation it accepts an
/// archived conversation and leaves it archived.
fn require_writable_conversation(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<(), ConversationRepositoryError> {
    let lifecycle: String = transaction
        .query_row(
            "SELECT lifecycle FROM conversations WHERE id = ?1",
            [conversation_id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(slice::db)?
        .ok_or(ConversationRepositoryError::NotFound)?;
    require_settleable(slice::lifecycle_from_name(&lifecycle)?)
}

/// `append_event` has no expected revision to compare, so it reads the
/// lifecycle directly instead of swapping it.
fn require_settleable_conversation(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<(), ConversationRepositoryError> {
    let lifecycle: String = transaction
        .query_row(
            "SELECT lifecycle FROM conversations WHERE id = ?1",
            [conversation_id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(slice::db)?
        .ok_or(ConversationRepositoryError::NotFound)?;
    require_settleable(slice::lifecycle_from_name(&lifecycle)?)
}

/// A generation may only start on the branch the conversation currently
/// renders, so a stale branch reference is a conflict rather than a not-found.
fn require_active_branch(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
) -> Result<(), ConversationRepositoryError> {
    let active: String = transaction
        .query_row(
            "SELECT active_branch_id FROM conversations WHERE id = ?1",
            [conversation_id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(slice::db)?
        .ok_or(ConversationRepositoryError::NotFound)?;
    if active == branch_id.to_string() {
        Ok(())
    } else {
        Err(ConversationRepositoryError::Conflict)
    }
}

/// One live turn per conversation. Every unsettled status counts, including
/// the recovery states, so a crashed turn blocks new work until it settles.
fn require_no_live_turn(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<(), ConversationRepositoryError> {
    let live: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM conversation_turns WHERE conversation_id = ?1 AND status NOT IN ('succeeded', 'failed', 'cancelled', 'interrupted'))",
            [conversation_id.to_string()],
            |row| row.get(0),
        )
        .map_err(slice::db)?;
    if live {
        Err(ConversationRepositoryError::Conflict)
    } else {
        Ok(())
    }
}

fn cas_turn(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    expected: Revision,
) -> Result<(), ConversationRepositoryError> {
    let revision: Option<i64> = transaction
        .query_row(
            "SELECT revision FROM conversation_turns WHERE conversation_id = ?1 AND id = ?2",
            params![conversation_id.to_string(), turn_id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(slice::db)?;
    let actual = slice::rev(revision.ok_or(ConversationRepositoryError::NotFound)?)?;
    if actual == expected {
        Ok(())
    } else {
        Err(ConversationRepositoryError::StaleRevision { expected, actual })
    }
}

/// Where the next message on a branch attaches. A fresh fork has no head of
/// its own yet, so its first message hangs off the fork point and keeps the
/// inherited ancestry reachable; the topology trigger accepts that parent.
/// The message a new message on `branch_id` attaches to: its head, else its
/// fork message. Branch topology is immutable, so a branch without messages of
/// its own whose fork message was deleted has nothing to attach to and
/// conflicts instead of continuing from deleted history.
fn branch_parent(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
) -> Result<Option<MessageId>, ConversationRepositoryError> {
    let parent: Option<(Option<String>, bool)> = transaction
        .query_row(
            "SELECT COALESCE(branch.head_message_id, branch.fork_message_id), branch.head_message_id IS NULL AND EXISTS(SELECT 1 FROM conversation_messages AS fork WHERE fork.conversation_id = branch.conversation_id AND fork.id = branch.fork_message_id AND fork.visibility = 'tombstoned') FROM conversation_branches AS branch WHERE branch.conversation_id = ?1 AND branch.id = ?2",
            params![conversation_id.to_string(), branch_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(slice::db)?;
    let (parent, deleted_fork) = parent.ok_or(ConversationRepositoryError::NotFound)?;
    if deleted_fork {
        return Err(ConversationRepositoryError::Conflict);
    }
    conversation_query::parse_opt(parent)
}

/// The active branch's last message in a companion chat, one-to-one or group; `None` for any other chat.
fn companion_chat_tail(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
) -> Result<Option<Option<MessageId>>, ConversationRepositoryError> {
    let tail: Option<Option<String>> = transaction
        .query_row(
            "SELECT COALESCE(branch.head_message_id, branch.fork_message_id)
             FROM conversation_branches AS branch
             JOIN conversations AS chat ON chat.id = branch.conversation_id
             LEFT JOIN conversation_settings AS settings ON settings.conversation_id = chat.id
             WHERE branch.conversation_id = ?1 AND branch.id = ?2
               AND (EXISTS (SELECT 1 FROM companion_session_states AS session
                             WHERE session.conversation_id = chat.id)
                 OR (chat.kind = 'group' AND COALESCE(settings.companion_mode,
                       (SELECT companion_mode FROM groups
                         WHERE id = json_extract(chat.kind_json, '$.value.details.group.source_id')),
                       0)))",
            params![conversation_id.to_string(), branch_id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(slice::db)?;
    tail.map(conversation_query::parse_opt).transpose()
}

/// Whether the messages of a chat move companions: a one-to-one companion chat or a group in companion mode.
pub(crate) fn is_companion_chat_in(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<bool, ConversationRepositoryError> {
    let branch_id = conversation_value(transaction, conversation_id)?.active_branch_id;
    Ok(companion_chat_tail(transaction, conversation_id, branch_id)?.is_some())
}

/// Whether a companion chat refuses to change this message: only the branch's
/// last message may change, and only while no other branch continues from it.
fn companion_message_locked(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
    message_id: MessageId,
) -> Result<bool, ConversationRepositoryError> {
    let Some(tail) = companion_chat_tail(transaction, conversation_id, branch_id)? else {
        return Ok(false);
    };
    if tail != Some(message_id) {
        return Ok(true);
    }
    transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM conversation_messages
                            WHERE conversation_id = ?1 AND parent_message_id = ?2
                              AND visibility <> 'tombstoned')",
            params![conversation_id.to_string(), message_id.to_string()],
            |row| row.get(0),
        )
        .map_err(slice::db)
}

fn branch_head(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
) -> Result<Option<MessageId>, ConversationRepositoryError> {
    let head: Option<String> = transaction
        .query_row(
            "SELECT head_message_id FROM conversation_branches WHERE conversation_id = ?1 AND id = ?2",
            params![conversation_id.to_string(), branch_id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(slice::db)?
        .ok_or(ConversationRepositoryError::NotFound)?;
    conversation_query::parse_opt(head)
}

/// Moves a branch head that was deleted back to its nearest surviving
/// ancestor, so the branch continues and regenerates from its last remaining
/// message the way a physically deleted tail did. An ancestor on the parent
/// branch leaves the head empty, which falls back to the fork message.
pub(crate) fn retreat_branch_head(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
    now: TimestampMillis,
) -> Result<(), ConversationRepositoryError> {
    let Some(head) = branch_head(transaction, conversation_id, branch_id)? else {
        return Ok(());
    };
    let mut current = Some(head);
    while let Some(message_id) = current {
        let state = message_state(transaction, conversation_id, message_id)?;
        if state.visibility != "tombstoned" {
            break;
        }
        current = state.parent_message_id;
    }
    if current == Some(head) {
        return Ok(());
    }
    let surviving = match current {
        Some(message_id) => (message_state(transaction, conversation_id, message_id)?.branch_id
            == branch_id)
            .then_some(message_id),
        None => None,
    };
    transaction
        .execute(
            "UPDATE conversation_branches SET head_message_id = ?1, updated_at = ?2 WHERE conversation_id = ?3 AND id = ?4",
            params![
                surviving.map(|id| id.to_string()),
                now.get(),
                conversation_id.to_string(),
                branch_id.to_string(),
            ],
        )
        .map_err(kernel::map_constraint)?;
    Ok(())
}

struct TurnDraft {
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    branch_id: ConversationBranchId,
    operation: GenerationOperation,
    input: GenerationInput,
    target: GenerationTarget,
    idempotency_key: String,
    guidance: Option<String>,
    model_override: Option<String>,
    forced_speaker: Option<ConversationParticipantId>,
    swap_roles: bool,
}

fn insert_turn(
    transaction: &Transaction<'_>,
    draft: &TurnDraft,
    now: TimestampMillis,
) -> Result<(), ConversationRepositoryError> {
    let (input_kind, user_message_id, head_message_id, candidate_message_id, candidate_id) =
        match draft.input {
            GenerationInput::UserMessage { message_id } => (
                "user_message",
                Some(message_id.to_string()),
                None,
                None,
                None,
            ),
            GenerationInput::ExistingHead { head_message_id } => (
                "existing_head",
                None,
                Some(head_message_id.to_string()),
                None,
                None,
            ),
            GenerationInput::ExistingCandidate {
                message_id,
                candidate_id,
            } => (
                "existing_candidate",
                None,
                None,
                Some(message_id.to_string()),
                Some(candidate_id.to_string()),
            ),
        };
    let (target_kind, target_message_id, target_parent_message_id, target_prior_candidate_id) =
        match draft.target {
            GenerationTarget::NewAssistant {
                message_id,
                parent_message_id,
            } => (
                "new_assistant",
                message_id.to_string(),
                parent_message_id.map(|id| id.to_string()),
                None,
            ),
            GenerationTarget::ExistingCandidate {
                message_id,
                prior_candidate_id,
            } => (
                "existing_candidate",
                message_id.to_string(),
                None,
                Some(prior_candidate_id.to_string()),
            ),
        };
    transaction
        .execute(
            "INSERT INTO conversation_turns (conversation_id, id, branch_id, operation, input_kind, user_message_id, head_message_id, candidate_message_id, candidate_id, idempotency_key, correlation_id, status, target_kind, target_message_id, target_parent_message_id, target_prior_candidate_id, retry_of_turn_id, guidance, requested_model_override_json, forced_speaker_participant_id, swap_roles, revision, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, 'created', ?11, ?12, ?13, ?14, NULL, ?15, ?16, ?17, ?18, 1, ?19, ?19)",
            params![
                draft.conversation_id.to_string(),
                draft.turn_id.to_string(),
                draft.branch_id.to_string(),
                kernel::generation_operation_name(draft.operation),
                input_kind,
                user_message_id,
                head_message_id,
                candidate_message_id,
                candidate_id,
                draft.idempotency_key,
                target_kind,
                target_message_id,
                target_parent_message_id,
                target_prior_candidate_id,
                draft.guidance,
                draft.model_override,
                draft.forced_speaker.map(|id| id.to_string()),
                i64::from(draft.swap_roles),
                now.get(),
            ],
        )
        .map_err(kernel::map_constraint)?;
    Ok(())
}

/// Every begin opens attempt zero. Later attempts belong to recovery, which
/// links them to their interrupted predecessor.
fn insert_attempt(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    ordinal: u16,
    parent_attempt_id: Option<GenerationAttemptId>,
) -> Result<GenerationAttemptId, ConversationRepositoryError> {
    let attempt_id = GenerationAttemptId::new();
    transaction
        .execute(
            "INSERT INTO generation_attempts (conversation_id, turn_id, id, ordinal, parent_attempt_id, status, job_idempotency_key, job_id, started_at, finished_at, usage_event_id, usage_outcome, failure) VALUES (?1, ?2, ?3, ?4, ?5, 'created', ?6, NULL, NULL, NULL, NULL, NULL, NULL)",
            params![
                conversation_id.to_string(),
                turn_id.to_string(),
                attempt_id.to_string(),
                i64::from(ordinal),
                parent_attempt_id.map(|id| id.to_string()),
                attempt_job_idempotency_key(turn_id, attempt_id).as_str(),
            ],
        )
        .map_err(kernel::map_constraint)?;
    Ok(attempt_id)
}

fn insert_first_attempt(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
) -> Result<GenerationAttemptId, ConversationRepositoryError> {
    insert_attempt(transaction, conversation_id, turn_id, 0, None)
}

/// Settlement writes in the order the 0008 triggers require: the usage row
/// first, then the attempt, so the turn's own terminal update already sees
/// every attempt settled with its usage reference.
struct AttemptSettlement {
    outcome: GenerationAttemptStatus,
    failure: Option<GenerationFailureCode>,
    usage_event_id: UsageEventId,
}

fn settle_attempt_terminal(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    attempt_id: GenerationAttemptId,
    settlement: AttemptSettlement,
    now: TimestampMillis,
) -> Result<(), ConversationRepositoryError> {
    let AttemptSettlement {
        outcome,
        failure,
        usage_event_id,
    } = settlement;
    let outcome_name = kernel::attempt_status_name(outcome);
    transaction
        .execute(
            "INSERT INTO conversation_usage_refs (conversation_id, turn_id, attempt_id, usage_event_id, outcome, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                conversation_id.to_string(),
                turn_id.to_string(),
                attempt_id.to_string(),
                usage_event_id.to_string(),
                outcome_name,
                now.get(),
            ],
        )
        .map_err(map_usage_constraint)?;
    let changed = transaction
        .execute(
            "UPDATE generation_attempts SET status = ?4, usage_event_id = ?5, usage_outcome = ?4, failure = ?6, started_at = COALESCE(started_at, ?7), finished_at = ?7 WHERE conversation_id = ?1 AND turn_id = ?2 AND id = ?3",
            params![
                conversation_id.to_string(),
                turn_id.to_string(),
                attempt_id.to_string(),
                outcome_name,
                usage_event_id.to_string(),
                failure.map(kernel::failure_name),
                now.get(),
            ],
        )
        .map_err(kernel::map_constraint)?;
    if changed == 0 {
        return Err(ConversationRepositoryError::NotFound);
    }
    Ok(())
}

/// The named attempt must still be open. A settled one would either regress
/// through the terminal-attempt trigger or double-count its usage.
fn require_live_attempt(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    attempt_id: GenerationAttemptId,
) -> Result<(), ConversationRepositoryError> {
    let status: Option<String> = transaction
        .query_row(
            "SELECT status FROM generation_attempts WHERE conversation_id = ?1 AND turn_id = ?2 AND id = ?3",
            params![
                conversation_id.to_string(),
                turn_id.to_string(),
                attempt_id.to_string(),
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(slice::db)?;
    let status = status.ok_or(ConversationRepositoryError::NotFound)?;
    if is_terminal_attempt(&status) {
        return Err(ConversationRepositoryError::Conflict);
    }
    Ok(())
}

/// A terminal turn requires every attempt settled, so a live sibling is a
/// conflict rather than a trigger abort.
fn require_no_other_live_attempt(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    attempt_id: GenerationAttemptId,
) -> Result<(), ConversationRepositoryError> {
    let live: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM generation_attempts WHERE conversation_id = ?1 AND turn_id = ?2 AND id <> ?3 AND status NOT IN ('succeeded', 'failed', 'cancelled', 'interrupted'))",
            params![
                conversation_id.to_string(),
                turn_id.to_string(),
                attempt_id.to_string(),
            ],
            |row| row.get(0),
        )
        .map_err(slice::db)?;
    if live {
        Err(ConversationRepositoryError::Conflict)
    } else {
        Ok(())
    }
}

fn is_terminal_attempt(status: &str) -> bool {
    matches!(status, "succeeded" | "failed" | "cancelled" | "interrupted")
}

/// The domain's transition table is the same one migration 0008 encodes, so
/// an illegal hop is reported as a conflict before the trigger fires.
fn require_transition(
    from: GenerationTurnStatus,
    to: GenerationTurnStatus,
) -> Result<(), ConversationRepositoryError> {
    if from.can_transition_to(to) {
        Ok(())
    } else {
        Err(ConversationRepositoryError::Conflict)
    }
}

fn fail_turn(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    failure: GenerationFailureCode,
    now: TimestampMillis,
) -> Result<(), ConversationRepositoryError> {
    transaction
        .execute(
            "UPDATE conversation_turns SET status = 'failed', failure = ?3, revision = revision + 1, updated_at = ?4 WHERE conversation_id = ?1 AND id = ?2",
            params![
                conversation_id.to_string(),
                turn_id.to_string(),
                kernel::failure_name(failure),
                now.get(),
            ],
        )
        .map_err(kernel::map_constraint)?;
    Ok(())
}

fn succeed_turn(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    candidate_id: MessageCandidateId,
    now: TimestampMillis,
) -> Result<(), ConversationRepositoryError> {
    transaction
        .execute(
            "UPDATE conversation_turns SET status = 'succeeded', selected_candidate_id = ?3, revision = revision + 1, updated_at = ?4 WHERE conversation_id = ?1 AND id = ?2",
            params![
                conversation_id.to_string(),
                turn_id.to_string(),
                candidate_id.to_string(),
                now.get(),
            ],
        )
        .map_err(kernel::map_constraint)?;
    Ok(())
}

fn load_candidate(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    candidate_id: MessageCandidateId,
) -> Result<MessageCandidate, ConversationRepositoryError> {
    transaction
        .query_row(
            "SELECT conversation_id, id, message_id, branch_id, turn_id, attempt_id, ordinal, parts_json, model_json, created_at, provider_replay_artifact_id, provider_replay_retention, author_participant_id FROM conversation_message_candidates WHERE conversation_id = ?1 AND id = ?2",
            params![conversation_id.to_string(), candidate_id.to_string()],
            |row| {
                conversation_query::hydrate_candidate_row(transaction, row)
                    .map_err(|_| rusqlite::Error::InvalidQuery)
            },
        )
        .optional()
        .map_err(slice::db)?
        .ok_or(ConversationRepositoryError::NotFound)
}

fn load_message(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
) -> Result<Message, ConversationRepositoryError> {
    let (item, _) = transaction
        .query_row(
            MESSAGE_SELECT_SQL,
            params![conversation_id.to_string(), message_id.to_string()],
            |row| {
                conversation_query::message_row(transaction, row)
                    .map_err(|_| rusqlite::Error::InvalidQuery)
            },
        )
        .optional()
        .map_err(slice::db)?
        .ok_or(ConversationRepositoryError::NotFound)?;
    Ok(item.message)
}

/// Reads one candidate's media projection back as retention deltas, so the
/// committed rows are the single source for both the result and the replay.
fn candidate_deltas(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    candidate_id: MessageCandidateId,
) -> Result<Vec<AssetReferenceDelta>, ConversationRepositoryError> {
    let mut statement = transaction
        .prepare("SELECT asset_id, state FROM candidate_media_refs WHERE conversation_id = ?1 AND candidate_id = ?2 ORDER BY part_ordinal")
        .map_err(slice::db)?;
    let rows: Vec<(String, String)> = statement
        .query_map(
            params![conversation_id.to_string(), candidate_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(slice::db)?
        .collect::<rusqlite::Result<_>>()
        .map_err(slice::db)?;
    drop(statement);
    let mut deltas = Vec::with_capacity(rows.len());
    for (asset_id, state) in rows {
        deltas.push(AssetReferenceDelta {
            asset_id: slice::parse_id(asset_id)?,
            retainer: lettuce_media::AssetRetainer::MessageCandidate(candidate_id),
            state: match state.as_str() {
                "active" => AssetReferenceState::Active,
                "historical" => AssetReferenceState::Historical,
                _ => {
                    return Err(ConversationRepositoryError::Storage {
                        reason: "candidate deltas: a stored value is not recognised".to_owned(),
                    });
                }
            },
        });
    }
    Ok(deltas)
}

/// Group turns carry the speaker their selection resolved; a direct turn has
/// exactly one character participant and no speaker columns at all. A
/// regenerated message keeps its author unless the turn names another.
fn resolve_candidate_author(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    turn: &GenerationTurn,
) -> Result<ConversationParticipantId, ConversationRepositoryError> {
    if let Some(speaker) = turn.selected_speaker.as_ref() {
        return Ok(speaker.participant_id);
    }
    if let Some(forced) = turn.forced_speaker {
        return Ok(forced);
    }
    if let GenerationTarget::ExistingCandidate { message_id, .. } = turn.target {
        let author: Option<Option<String>> = transaction
            .query_row(
                "SELECT author_participant_id FROM conversation_messages WHERE conversation_id = ?1 AND id = ?2",
                params![conversation_id.to_string(), message_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(slice::db)?;
        let author = author
            .ok_or(ConversationRepositoryError::NotFound)?
            .ok_or(ConversationRepositoryError::Conflict)?;
        return slice::parse_id(author);
    }
    let mut statement = transaction
        .prepare("SELECT id FROM conversation_participants WHERE conversation_id = ?1 AND role = 'character' ORDER BY ordinal, id LIMIT 2")
        .map_err(slice::db)?;
    let candidates: Vec<String> = statement
        .query_map([conversation_id.to_string()], |row| row.get(0))
        .map_err(slice::db)?
        .collect::<rusqlite::Result<_>>()
        .map_err(slice::db)?;
    drop(statement);
    let [only] = candidates.as_slice() else {
        return Err(ConversationRepositoryError::Conflict);
    };
    slice::parse_id(only.clone())
}

struct CandidateIdentity {
    candidate_id: MessageCandidateId,
    message_id: MessageId,
    turn_id: GenerationTurnId,
    attempt_id: GenerationAttemptId,
    author: ConversationParticipantId,
}

/// The draft's own bounds are checked before the transaction opens so an
/// oversized part or a non-conversation replay never reaches a CHECK.
fn validate_finalization_draft(
    draft: &FinalizationDraft,
) -> Result<(), ConversationRepositoryError> {
    if !matches!(draft.outcome, GenerationCheckpointEvent::Completed) {
        return Err(invalid("finalization.outcome"));
    }
    for part in &draft.parts {
        part.validate()
            .map_err(ConversationRepositoryError::Invalid)?;
    }
    draft
        .model
        .validate()
        .map_err(ConversationRepositoryError::Invalid)?;
    if let Some(replay) = &draft.replay {
        replay
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        if replay.retention != lettuce_conversations::ReplayRetention::Conversation {
            return Err(invalid("finalization.replay_retention"));
        }
    }
    Ok(())
}

/// Materializes the assistant message a `new_assistant` turn reserved at
/// begin. Its identity was minted then, so finalization only fills the row.
#[allow(clippy::too_many_arguments)]
fn insert_assistant_message(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
    message_id: MessageId,
    parent_message_id: Option<MessageId>,
    author: ConversationParticipantId,
    candidate_id: MessageCandidateId,
    now: TimestampMillis,
) -> Result<(), ConversationRepositoryError> {
    let ordinal = allocate_timeline_ordinal(transaction, conversation_id)?;
    let effective_at = message_effective_time(transaction, conversation_id, now)?;
    transaction
        .execute(
            "INSERT INTO conversation_messages (conversation_id, id, branch_id, parent_message_id, author_participant_id, role, timeline_ordinal, logical_time, effective_time, visibility, pinned, scene_edited, active_revision_id, active_candidate_id, revision, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, 'assistant', ?6, ?7, ?9, 'visible', 0, 0, NULL, ?8, 1, ?7, ?7)",
            params![
                conversation_id.to_string(),
                message_id.to_string(),
                branch_id.to_string(),
                parent_message_id.map(|id| id.to_string()),
                author.to_string(),
                ordinal,
                now.get(),
                candidate_id.to_string(),
                effective_at.get(),
            ],
        )
        .map_err(kernel::map_constraint)?;
    Ok(())
}

/// Candidate ordinals are dense per message, so the repository derives the
/// next one and treats the draft's value as an expectation to confirm.
fn next_candidate_ordinal(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
) -> Result<u16, ConversationRepositoryError> {
    let next: i64 = transaction
        .query_row(
            "SELECT COALESCE(max(ordinal) + 1, 0) FROM conversation_message_candidates WHERE conversation_id = ?1 AND message_id = ?2",
            params![conversation_id.to_string(), message_id.to_string()],
            |row| row.get(0),
        )
        .map_err(slice::db)?;
    u16::try_from(next).map_err(|error| ConversationRepositoryError::Storage {
        reason: error.to_string(),
    })
}

fn insert_candidate(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
    draft: &FinalizationDraft,
    identity: CandidateIdentity,
    now: TimestampMillis,
) -> Result<(), ConversationRepositoryError> {
    let ordinal = next_candidate_ordinal(transaction, conversation_id, identity.message_id)?;
    if ordinal == 0 && draft.ordinal != 0 {
        return Err(invalid("finalization.ordinal"));
    }
    let (replay_artifact_id, replay_retention) = match &draft.replay {
        Some(replay) => (Some(replay.artifact_id.to_string()), Some("conversation")),
        None => (None, None),
    };
    transaction
        .execute(
            "INSERT INTO conversation_message_candidates (conversation_id, id, message_id, branch_id, turn_id, attempt_id, author_participant_id, ordinal, parts_json, model_json, created_at, provider_replay_artifact_id, provider_replay_retention) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                conversation_id.to_string(),
                identity.candidate_id.to_string(),
                identity.message_id.to_string(),
                branch_id.to_string(),
                identity.turn_id.to_string(),
                identity.attempt_id.to_string(),
                identity.author.to_string(),
                i64::from(ordinal),
                slice::encode(&draft.parts)?,
                slice::encode(&draft.model)?,
                now.get(),
                replay_artifact_id,
                replay_retention,
            ],
        )
        .map_err(kernel::map_constraint)?;
    for (part_ordinal, part) in draft.parts.iter().enumerate() {
        let MessagePart::MediaAsset { asset_id, role } = part else {
            continue;
        };
        transaction
            .execute(
                "INSERT INTO candidate_media_refs (conversation_id, candidate_id, part_ordinal, asset_id, media_role, state, created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'active', ?6)",
                params![
                    conversation_id.to_string(),
                    identity.candidate_id.to_string(),
                    i64::try_from(part_ordinal).map_err(|error| ConversationRepositoryError::Storage {
                        reason: error.to_string(),
                    })?,
                    asset_id.to_string(),
                    conversation_creator::media_role_name(*role),
                    now.get(),
                ],
            )
            .map_err(kernel::map_constraint)?;
    }
    Ok(())
}

/// The latest edit that rewrote `candidate_id`, which a selection of that
/// variant renders in place of the candidate's own parts.
fn latest_edit_of(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
    candidate_id: MessageCandidateId,
) -> Result<Option<MessageRevisionId>, ConversationRepositoryError> {
    let id: Option<String> = transaction
        .query_row(
            "SELECT id FROM conversation_message_revisions WHERE conversation_id = ?1 AND message_id = ?2 AND supersedes_candidate_id = ?3 ORDER BY sequence DESC LIMIT 1",
            params![
                conversation_id.to_string(),
                message_id.to_string(),
                candidate_id.to_string(),
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(slice::db)?;
    conversation_query::parse_opt(id)
}

/// Rebuilds the finalization result from the committed rows, so the first
/// commit and any later replay read the same way.
fn finalization_value(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    candidate_id: MessageCandidateId,
    usage_event_id: UsageEventId,
    asset_reference_deltas: Vec<AssetReferenceDelta>,
) -> Result<GenerationFinalization, ConversationRepositoryError> {
    let turn = load_turn(transaction, conversation_id, turn_id)?;
    let candidate = load_candidate(transaction, conversation_id, candidate_id)?;
    if candidate.turn_id != turn_id {
        return Err(ConversationRepositoryError::Conflict);
    }
    let assistant_message = load_message(transaction, conversation_id, candidate.message_id)?;
    Ok(GenerationFinalization {
        turn,
        assistant_message,
        candidate,
        revision: None,
        asset_reference_deltas,
        usage_event_id,
    })
}

/// Retention deltas are event-shaped facts about one commit. A replay reads
/// them back from the operation's own outbox records, because the live media
/// rows keep moving as later regenerations retire candidates.
fn recorded_deltas(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    operation: &lettuce_conversations::OperationRecord,
) -> Result<Vec<AssetReferenceDelta>, ConversationRepositoryError> {
    let records = kernel::read_outbox_for_operation(transaction, conversation_id, operation.id)?;
    let mut deltas = Vec::new();
    for record in records {
        if let ConversationOutboxEvent::AssetReferencesChanged { changes, .. } = record.event {
            deltas.extend(changes);
        }
    }
    Ok(deltas)
}

/// The guard sequence every terminal settlement shares: the conversation and
/// turn are compare-and-swapped, then the attempt is proven open and alone.
fn settle_preamble(
    transaction: &Transaction<'_>,
    context: &kernel::MutationCtx,
    turn_id: GenerationTurnId,
    attempt_id: GenerationAttemptId,
    expected_conversation_revision: Revision,
    expected_turn_revision: Revision,
) -> Result<GenerationTurn, ConversationRepositoryError> {
    let conversation = kernel::cas_conversation(
        transaction,
        context.conversation_id,
        expected_conversation_revision,
    )?;
    require_settleable(conversation.lifecycle)?;
    cas_turn(
        transaction,
        context.conversation_id,
        turn_id,
        expected_turn_revision,
    )?;
    require_live_attempt(transaction, context.conversation_id, turn_id, attempt_id)?;
    require_no_other_live_attempt(transaction, context.conversation_id, turn_id, attempt_id)?;
    load_turn(transaction, context.conversation_id, turn_id)
}

/// A replayed settlement must describe the turn the caller asked about.
fn replayed_settlement(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    operation: &lettuce_conversations::OperationRecord,
    turn_id: GenerationTurnId,
) -> Result<GenerationTurn, ConversationRepositoryError> {
    let replayed = replayed_turn(operation)?;
    if replayed != turn_id {
        return Err(ConversationRepositoryError::Conflict);
    }
    load_turn(transaction, conversation_id, turn_id)
}

fn recovery_value(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
) -> Result<GenerationRecovery, ConversationRepositoryError> {
    let turn = load_turn(transaction, conversation_id, turn_id)?;
    let attempt =
        turn.attempts
            .last()
            .cloned()
            .ok_or_else(|| ConversationRepositoryError::Storage {
                reason: "recovery value: a required value is missing".to_owned(),
            })?;
    Ok(GenerationRecovery { turn, attempt })
}

/// Which side of a message's render sources owns a media projection. The two
/// tables are shaped identically; only the owning column differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaOwner {
    Revision(MessageRevisionId),
    Candidate(MessageCandidateId),
}

impl MediaOwner {
    fn table(self) -> &'static str {
        match self {
            Self::Revision(_) => "revision_media_refs",
            Self::Candidate(_) => "candidate_media_refs",
        }
    }

    fn column(self) -> &'static str {
        match self {
            Self::Revision(_) => "message_revision_id",
            Self::Candidate(_) => "candidate_id",
        }
    }

    fn id(self) -> String {
        match self {
            Self::Revision(id) => id.to_string(),
            Self::Candidate(id) => id.to_string(),
        }
    }

    fn retainer(self) -> lettuce_media::AssetRetainer {
        match self {
            Self::Revision(id) => lettuce_media::AssetRetainer::MessageRevision(id),
            Self::Candidate(id) => lettuce_media::AssetRetainer::MessageCandidate(id),
        }
    }
}

fn owner_assets(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    owner: MediaOwner,
) -> Result<Vec<AssetId>, ConversationRepositoryError> {
    let sql = format!(
        "SELECT asset_id FROM {} WHERE conversation_id = ?1 AND {} = ?2 ORDER BY part_ordinal",
        owner.table(),
        owner.column()
    );
    let mut statement = transaction.prepare(&sql).map_err(slice::db)?;
    let rows: Vec<String> = statement
        .query_map(params![conversation_id.to_string(), owner.id()], |row| {
            row.get(0)
        })
        .map_err(slice::db)?
        .collect::<rusqlite::Result<_>>()
        .map_err(slice::db)?;
    drop(statement);
    rows.into_iter().map(slice::parse_id).collect()
}

fn set_owner_media_state(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    owner: MediaOwner,
    state: &str,
) -> Result<(), ConversationRepositoryError> {
    let sql = format!(
        "UPDATE {} SET state = ?3 WHERE conversation_id = ?1 AND {} = ?2",
        owner.table(),
        owner.column()
    );
    transaction
        .execute(
            &sql,
            params![conversation_id.to_string(), owner.id(), state],
        )
        .map_err(kernel::map_constraint)?;
    Ok(())
}

fn owner_deltas(
    assets: &[AssetId],
    owner: MediaOwner,
    state: AssetReferenceState,
) -> Vec<AssetReferenceDelta> {
    assets
        .iter()
        .map(|asset_id| AssetReferenceDelta {
            asset_id: *asset_id,
            retainer: owner.retainer(),
            state,
        })
        .collect()
}

fn owner_event(
    conversation_id: ConversationId,
    owner: MediaOwner,
    changes: Vec<AssetReferenceDelta>,
    at: TimestampMillis,
) -> ConversationOutboxEvent {
    let (message_revision_id, candidate_id) = match owner {
        MediaOwner::Revision(id) => (Some(id), None),
        MediaOwner::Candidate(id) => (None, Some(id)),
    };
    ConversationOutboxEvent::AssetReferencesChanged {
        conversation_id,
        message_revision_id,
        candidate_id,
        changes,
        at,
    }
}

type MessageStateRow = (
    String,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<String>,
);

#[derive(Debug, Clone)]
struct MessageState {
    branch_id: ConversationBranchId,
    parent_message_id: Option<MessageId>,
    role: String,
    visibility: String,
    active_revision_id: Option<MessageRevisionId>,
    active_candidate_id: Option<MessageCandidateId>,
}

impl MessageState {
    fn render_owner(&self) -> Option<MediaOwner> {
        match (self.active_revision_id, self.active_candidate_id) {
            (Some(id), None) => Some(MediaOwner::Revision(id)),
            (None, Some(id)) => Some(MediaOwner::Candidate(id)),
            _ => None,
        }
    }
}

fn message_state(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
) -> Result<MessageState, ConversationRepositoryError> {
    let row: Option<MessageStateRow> = transaction
        .query_row(
            "SELECT branch_id, parent_message_id, role, visibility, active_revision_id, active_candidate_id FROM conversation_messages WHERE conversation_id = ?1 AND id = ?2",
            params![conversation_id.to_string(), message_id.to_string()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()
        .map_err(slice::db)?;
    let (branch_id, parent_message_id, role, visibility, active_revision_id, active_candidate_id) =
        row.ok_or(ConversationRepositoryError::NotFound)?;
    Ok(MessageState {
        branch_id: slice::parse_id(branch_id)?,
        parent_message_id: conversation_query::parse_opt(parent_message_id)?,
        role,
        visibility,
        active_revision_id: conversation_query::parse_opt(active_revision_id)?,
        active_candidate_id: conversation_query::parse_opt(active_candidate_id)?,
    })
}

/// A live generation owns every message it reads or writes: its target, the
/// user message it answers, the head it continues, and the candidate it
/// regenerates. Content mutations wait for it to settle.
fn require_no_live_turn_for_message(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
) -> Result<(), ConversationRepositoryError> {
    let live: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM conversation_turns WHERE conversation_id = ?1 AND status NOT IN ('succeeded', 'failed', 'cancelled', 'interrupted') AND (target_message_id = ?2 OR user_message_id = ?2 OR head_message_id = ?2 OR candidate_message_id = ?2))",
            params![conversation_id.to_string(), message_id.to_string()],
            |row| row.get(0),
        )
        .map_err(slice::db)?;
    if live {
        Err(ConversationRepositoryError::Conflict)
    } else {
        Ok(())
    }
}

fn load_branch(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
) -> Result<ConversationBranch, ConversationRepositoryError> {
    transaction
        .query_row(
            "SELECT id, parent_branch_id, fork_message_id, head_message_id, status, revision, created_at, updated_at, label, label_updated_at FROM conversation_branches WHERE conversation_id = ?1 AND id = ?2",
            params![conversation_id.to_string(), branch_id.to_string()],
            |row| slice::read_branch(row, conversation_id),
        )
        .optional()
        .map_err(slice::db)?
        .ok_or(ConversationRepositoryError::NotFound)
}

fn select_active_branch(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
) -> Result<(), ConversationRepositoryError> {
    transaction
        .execute(
            "UPDATE conversations SET active_branch_id = ?2 WHERE id = ?1",
            params![conversation_id.to_string(), branch_id.to_string()],
        )
        .map_err(kernel::map_constraint)?;
    Ok(())
}

fn conversation_value(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<lettuce_conversations::Conversation, ConversationRepositoryError> {
    Ok(slice::hydrate_conversation(transaction, conversation_id, || {})?.conversation)
}

/// A replay is only the same mutation when it names the same target. Keys are
/// unique per conversation and kind, so this is what separates two edits of
/// different messages that reused one caller key.
fn replayed_message(
    operation: &lettuce_conversations::OperationRecord,
    message_id: MessageId,
) -> Result<(), ConversationRepositoryError> {
    match operation.result {
        OperationResultRef::Message(id) if id == message_id => Ok(()),
        _ => Err(ConversationRepositoryError::Conflict),
    }
}

fn recorded_events(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    operation: &lettuce_conversations::OperationRecord,
) -> Result<Vec<ConversationOutboxEvent>, ConversationRepositoryError> {
    Ok(
        kernel::read_outbox_for_operation(transaction, conversation_id, operation.id)?
            .into_iter()
            .map(|record| record.event)
            .collect(),
    )
}

fn verify_current_snapshot(
    transaction: &Transaction<'_>,
    reference: &lettuce_conversations::ProtectedSnapshotRef,
) -> Result<(), ConversationRepositoryError> {
    conversation_artifact_adapter::verify_snapshot_in_transaction(transaction, reference)
        .map_err(ConversationRepositoryError::ArtifactReference)
}

fn attach_snapshot_ref(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    artifact_id: lettuce_types::SnapshotArtifactId,
) -> Result<(), ConversationRepositoryError> {
    transaction
        .execute(
            "INSERT OR IGNORE INTO conversation_snapshot_refs (conversation_id, artifact_id) VALUES (?1, ?2)",
            params![conversation_id.to_string(), artifact_id.to_string()],
        )
        .map_err(slice::db)?;
    Ok(())
}

fn write_participant_change(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    change: &lettuce_conversations::ParticipantPolicyChange,
    now: TimestampMillis,
) -> Result<(), ConversationRepositoryError> {
    let model_selection_json = match &change.model_override {
        Some(selection) => {
            if let SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) =
                selection
            {
                verify_current_snapshot(transaction, &model.snapshot_ref)?;
                attach_snapshot_ref(transaction, conversation_id, model.snapshot_ref.artifact_id)?;
            }
            Some(slice::encode(selection)?)
        }
        None => None,
    };
    transaction
        .execute(
            "UPDATE conversation_participants SET enabled = COALESCE(?3, enabled), muted = COALESCE(?4, muted), model_selection_json = COALESCE(?5, model_selection_json), revision = revision + 1, updated_at = ?6 WHERE conversation_id = ?1 AND id = ?2",
            params![
                conversation_id.to_string(),
                change.participant_id.to_string(),
                change.enabled.map(i64::from),
                change.muted.map(i64::from),
                model_selection_json,
                now.get(),
            ],
        )
        .map_err(kernel::map_constraint)?;
    Ok(())
}

/// Marks the participant aspects the conversation now owns in its settings,
/// creating the settings record when there is none. Returns the new settings
/// revision when a flag changed.
fn take_participant_overrides(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    conversation: &lettuce_conversations::Conversation,
    overrides: lettuce_conversations::ParticipantOverrides,
    now: TimestampMillis,
) -> Result<Option<Revision>, ConversationRepositoryError> {
    let current = read_current_settings(transaction, conversation_id)?;
    let before = current.clone().unwrap_or_else(|| {
        lettuce_conversations::CurrentConversationSettings::inherited(Revision::INITIAL)
    });
    let mut next = before.clone();
    next.members_overridden |= overrides.members;
    next.muted_overridden |= overrides.muted;
    next.member_models_overridden |= overrides.member_models;
    if next == before {
        return Ok(None);
    }
    if let Some(current) = &current {
        next.revision =
            current
                .revision
                .next()
                .map_err(|error| ConversationRepositoryError::Storage {
                    reason: error.to_string(),
                })?;
    }
    next.validate_against_kind(&conversation.kind)
        .map_err(ConversationRepositoryError::Invalid)?;
    write_settings(transaction, conversation_id, &next, current.is_none(), now)?;
    Ok(Some(next.revision))
}

fn verify_settings_snapshot(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    reference: &lettuce_conversations::ProtectedSnapshotRef,
) -> Result<(), ConversationRepositoryError> {
    verify_current_snapshot(transaction, reference)?;
    let attached: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM conversation_snapshot_refs WHERE conversation_id = ?1 AND artifact_id = ?2)",
            params![conversation_id.to_string(), reference.artifact_id.to_string()],
            |row| row.get(0),
        )
        .map_err(slice::db)?;
    if !attached {
        return Err(ConversationRepositoryError::ArtifactReference(
            ArtifactError::InvalidReference(
                lettuce_conversations::ValidationError::InvalidReference {
                    field: "conversation_settings.snapshot_ref",
                },
            ),
        ));
    }
    Ok(())
}

fn edit_result(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
    revision_id: MessageRevisionId,
    asset_reference_deltas: Vec<AssetReferenceDelta>,
) -> Result<EditResult, ConversationRepositoryError> {
    let revision = transaction
        .query_row(
            "SELECT conversation_id, id, message_id, branch_id, sequence, parts_json, authored_at, provider_replay_artifact_id, provider_replay_retention, source_turn_id, supersedes_candidate_id FROM conversation_message_revisions WHERE conversation_id = ?1 AND id = ?2",
            params![conversation_id.to_string(), revision_id.to_string()],
            |row| {
                conversation_query::hydrate_revision_row(transaction, row)
                    .map_err(|_| rusqlite::Error::InvalidQuery)
            },
        )
        .optional()
        .map_err(slice::db)?
        .ok_or(ConversationRepositoryError::NotFound)?;
    if revision.message_id != message_id {
        return Err(ConversationRepositoryError::Conflict);
    }
    Ok(EditResult {
        message: load_message(transaction, conversation_id, message_id)?,
        revision,
        asset_reference_deltas,
    })
}

/// What an edit wrote: its revision, the branch of the message and the
/// media reference changes of the new and the retired render owner.
struct WrittenEdit {
    revision_id: MessageRevisionId,
    branch_id: ConversationBranchId,
    owned_deltas: Vec<(MediaOwner, Vec<AssetReferenceDelta>)>,
}

/// Appends the edit's revision and makes it the message's render; the
/// caller checks the conversation and bumps it.
fn write_edit(
    transaction: &Transaction<'_>,
    context: &kernel::MutationCtx,
    command: &EditMessage,
) -> Result<WrittenEdit, ConversationRepositoryError> {
    let state = message_state(transaction, context.conversation_id, command.message_id)?;
    if state.visibility == "tombstoned" {
        return Err(ConversationRepositoryError::Conflict);
    }
    if command.draft.scene_edited && state.role != "scene" {
        return Err(invalid("message_edit.scene_edited"));
    }
    require_no_live_turn_for_message(transaction, context.conversation_id, command.message_id)?;
    let sequence: i64 = transaction
        .query_row(
            "SELECT COALESCE(max(sequence) + 1, 1) FROM conversation_message_revisions WHERE conversation_id = ?1 AND message_id = ?2",
            params![
                context.conversation_id.to_string(),
                command.message_id.to_string(),
            ],
            |row| row.get(0),
        )
        .map_err(slice::db)?;
    let revision_id = MessageRevisionId::new();
    let supersedes = match (state.active_candidate_id, state.active_revision_id) {
        (Some(candidate_id), _) => Some(candidate_id.to_string()),
        (None, Some(active)) => transaction
            .query_row(
                "SELECT supersedes_candidate_id FROM conversation_message_revisions WHERE conversation_id = ?1 AND id = ?2",
                params![context.conversation_id.to_string(), active.to_string()],
                |row| row.get::<_, Option<String>>(0),
            )
            .map_err(slice::db)?,
        (None, None) => None,
    };
    transaction
        .execute(
            "INSERT INTO conversation_message_revisions (conversation_id, id, message_id, branch_id, sequence, parts_json, authored_at, source_turn_id, provider_replay_artifact_id, provider_replay_retention, supersedes_candidate_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, NULL, NULL, ?8)",
            params![
                context.conversation_id.to_string(),
                revision_id.to_string(),
                command.message_id.to_string(),
                state.branch_id.to_string(),
                sequence,
                slice::encode(&command.draft.parts)?,
                context.now.get(),
                supersedes,
            ],
        )
        .map_err(kernel::map_constraint)?;
    for (part_ordinal, part) in command.draft.parts.iter().enumerate() {
        let MessagePart::MediaAsset { asset_id, role } = part else {
            continue;
        };
        transaction
            .execute(
                "INSERT INTO revision_media_refs (conversation_id, message_revision_id, part_ordinal, asset_id, media_role, state, created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'active', ?6)",
                params![
                    context.conversation_id.to_string(),
                    revision_id.to_string(),
                    i64::try_from(part_ordinal).map_err(|error| ConversationRepositoryError::Storage {
                        reason: error.to_string(),
                    })?,
                    asset_id.to_string(),
                    conversation_creator::media_role_name(*role),
                    context.now.get(),
                ],
            )
            .map_err(kernel::map_constraint)?;
    }
    transaction
        .execute(
            "UPDATE conversation_messages SET active_revision_id = ?3, active_candidate_id = NULL, visibility = ?4, pinned = ?5, scene_edited = ?6, revision = revision + 1, updated_at = ?7 WHERE conversation_id = ?1 AND id = ?2",
            params![
                context.conversation_id.to_string(),
                command.message_id.to_string(),
                revision_id.to_string(),
                kernel::message_visibility_name(command.draft.visibility),
                i64::from(command.draft.pinned),
                i64::from(command.draft.scene_edited),
                context.now.get(),
            ],
        )
        .map_err(kernel::map_constraint)?;
    let created = MediaOwner::Revision(revision_id);
    let mut owned_deltas = vec![(
        created,
        owner_deltas(
            &owner_assets(transaction, context.conversation_id, created)?,
            created,
            AssetReferenceState::Active,
        ),
    )];
    if let Some(retired) = state.render_owner() {
        set_owner_media_state(transaction, context.conversation_id, retired, "historical")?;
        let assets = owner_assets(transaction, context.conversation_id, retired)?;
        owned_deltas.push((
            retired,
            owner_deltas(&assets, retired, AssetReferenceState::Historical),
        ));
    }
    Ok(WrittenEdit {
        revision_id,
        branch_id: state.branch_id,
        owned_deltas,
    })
}

/// Appends the asset to `command.candidate_id`'s latest rendering. The
/// message's shown render is edited when it is that variant and no
/// generation is live; otherwise the new revision waits, historical, for the
/// variant to be selected.
fn write_candidate_media(
    transaction: &Transaction<'_>,
    context: &kernel::MutationCtx,
    command: &lettuce_conversations::AttachSceneMedia,
) -> Result<(WrittenEdit, bool), ConversationRepositoryError> {
    let state = message_state(transaction, context.conversation_id, command.message_id)?;
    if state.visibility == "tombstoned" {
        return Err(ConversationRepositoryError::Conflict);
    }
    let (base, edit, candidate_id, shown) = match command.target {
        lettuce_conversations::SceneFollowUpTarget::Candidate(candidate_id) => {
            let candidate_parts: String = transaction.query_row("SELECT parts_json FROM conversation_message_candidates WHERE conversation_id = ?1 AND id = ?2 AND message_id = ?3", params![context.conversation_id.to_string(), candidate_id.to_string(), command.message_id.to_string()], |row| row.get(0)).optional().map_err(slice::db)?.ok_or(ConversationRepositoryError::NotFound)?;
            let edit = latest_edit_of(
                transaction,
                context.conversation_id,
                command.message_id,
                candidate_id,
            )?;
            let base = match edit {
                Some(id) => transaction.query_row("SELECT parts_json FROM conversation_message_revisions WHERE conversation_id = ?1 AND id = ?2", params![context.conversation_id.to_string(), id.to_string()], |row| row.get(0)).map_err(slice::db)?,
                None => candidate_parts,
            };
            let selected_edit = match state.active_revision_id {
                Some(id) => transaction.query_row(
                    "SELECT supersedes_candidate_id FROM conversation_message_revisions WHERE conversation_id = ?1 AND id = ?2",
                    params![context.conversation_id.to_string(), id.to_string()],
                    |row| row.get::<_, Option<String>>(0),
                ).map_err(slice::db)? == Some(candidate_id.to_string()),
                None => false,
            };
            let shown = state.active_candidate_id == Some(candidate_id) || selected_edit;
            let base = if command.complete_deferred && selected_edit {
                transaction.query_row(
                    "SELECT parts_json FROM conversation_message_revisions WHERE conversation_id = ?1 AND id = ?2",
                    params![context.conversation_id.to_string(), state.active_revision_id.map(|id| id.to_string())],
                    |row| row.get(0),
                ).map_err(slice::db)?
            } else {
                base
            };
            (base, edit, Some(candidate_id), shown)
        }
        lettuce_conversations::SceneFollowUpTarget::StarterRevision(revision_id) => {
            let base: String = transaction.query_row("SELECT revision.parts_json FROM conversation_message_revisions revision JOIN conversation_initial_message_origins origin ON origin.conversation_id = revision.conversation_id AND origin.message_id = revision.message_id WHERE revision.conversation_id = ?1 AND revision.message_id = ?2 AND revision.id = ?3 AND origin.source_kind = 'starter'", params![context.conversation_id.to_string(), command.message_id.to_string(), revision_id.to_string()], |row| row.get(0)).optional().map_err(slice::db)?.ok_or(ConversationRepositoryError::NotFound)?;
            (
                base,
                Some(revision_id),
                None,
                state.active_revision_id == Some(revision_id),
            )
        }
    };
    if command.complete_deferred && !shown {
        return Ok((
            WrittenEdit {
                revision_id: edit.ok_or(ConversationRepositoryError::NotFound)?,
                branch_id: state.branch_id,
                owned_deltas: Vec::new(),
            },
            false,
        ));
    }
    let mut parts: Vec<MessagePart> = slice::decode(&base)?;
    if !parts.iter().any(|part| matches!(part, MessagePart::MediaAsset { asset_id, .. } if *asset_id == command.asset_id)) {
        parts.push(MessagePart::MediaAsset { asset_id: command.asset_id, role: command.role });
    }
    let live = match require_no_live_turn_for_message(
        transaction,
        context.conversation_id,
        command.message_id,
    ) {
        Ok(()) => false,
        Err(ConversationRepositoryError::Conflict) => true,
        Err(error) => return Err(error),
    };
    if command.complete_deferred && live {
        return Err(ConversationRepositoryError::Conflict);
    }
    if shown && !live {
        let (pinned, scene_edited): (bool, bool) = transaction
            .query_row(
                "SELECT pinned, scene_edited FROM conversation_messages WHERE conversation_id = ?1 AND id = ?2",
                params![context.conversation_id.to_string(), command.message_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(slice::db)?;
        return write_edit(
            transaction,
            context,
            &EditMessage {
                conversation_id: command.conversation_id,
                message_id: command.message_id,
                expected_revision: Revision::INITIAL,
                operation: command.operation.clone(),
                draft: lettuce_conversations::MessageEditDraft {
                    parts,
                    visibility: conversation_query::message_visibility(&state.visibility)?,
                    pinned,
                    scene_edited,
                },
            },
        )
        .map(|written| (written, false));
    }
    let sequence: i64 = transaction
        .query_row(
            "SELECT COALESCE(max(sequence) + 1, 1) FROM conversation_message_revisions WHERE conversation_id = ?1 AND message_id = ?2",
            params![context.conversation_id.to_string(), command.message_id.to_string()],
            |row| row.get(0),
        )
        .map_err(slice::db)?;
    let revision_id = MessageRevisionId::new();
    transaction
        .execute(
            "INSERT INTO conversation_message_revisions (conversation_id, id, message_id, branch_id, sequence, parts_json, authored_at, source_turn_id, provider_replay_artifact_id, provider_replay_retention, supersedes_candidate_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, NULL, NULL, ?8)",
            params![
                context.conversation_id.to_string(),
                revision_id.to_string(),
                command.message_id.to_string(),
                state.branch_id.to_string(),
                sequence,
                slice::encode(&parts)?,
                context.now.get(),
                candidate_id.map(|id| id.to_string()),
            ],
        )
        .map_err(kernel::map_constraint)?;
    for (part_ordinal, part) in parts.iter().enumerate() {
        let MessagePart::MediaAsset { asset_id, role } = part else {
            continue;
        };
        transaction
            .execute(
                "INSERT INTO revision_media_refs (conversation_id, message_revision_id, part_ordinal, asset_id, media_role, state, created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'historical', ?6)",
                params![
                    context.conversation_id.to_string(),
                    revision_id.to_string(),
                    i64::try_from(part_ordinal).map_err(|error| ConversationRepositoryError::Storage {
                        reason: error.to_string(),
                    })?,
                    asset_id.to_string(),
                    conversation_creator::media_role_name(*role),
                    context.now.get(),
                ],
            )
            .map_err(kernel::map_constraint)?;
    }
    let created = MediaOwner::Revision(revision_id);
    let assets = owner_assets(transaction, context.conversation_id, created)?;
    Ok((
        WrittenEdit {
            revision_id,
            branch_id: state.branch_id,
            owned_deltas: vec![(
                created,
                owner_deltas(&assets, created, AssetReferenceState::Historical),
            )],
        },
        shown && live,
    ))
}

fn edit_events(
    context: &kernel::MutationCtx,
    revision: Revision,
    message_id: MessageId,
    written: &WrittenEdit,
) -> Vec<kernel::StagedEvent> {
    let mut events = vec![kernel::StagedEvent {
        conversation_revision: revision,
        at: context.now,
        event: ConversationOutboxEvent::MessageRevised {
            conversation_id: context.conversation_id,
            branch_id: written.branch_id,
            message_id,
            revision_id: written.revision_id,
            at: context.now,
        },
    }];
    for (owner, changes) in &written.owned_deltas {
        if changes.is_empty() {
            continue;
        }
        events.push(kernel::StagedEvent {
            conversation_revision: revision,
            at: context.now,
            event: owner_event(
                context.conversation_id,
                *owner,
                changes.clone(),
                context.now,
            ),
        });
    }
    events
}

fn replayed_edit(
    transaction: &Transaction<'_>,
    command: &EditMessage,
    operation: &lettuce_conversations::OperationRecord,
) -> Result<EditResult, ConversationRepositoryError> {
    replayed_message(operation, command.message_id)?;
    let mut recorded = None;
    for event in recorded_events(transaction, command.conversation_id, operation)? {
        match event {
            ConversationOutboxEvent::MessageRevised {
                message_id,
                revision_id,
                ..
            } if message_id == command.message_id => recorded = Some(revision_id),
            _ => {}
        }
    }
    let revision_id = recorded.ok_or(ConversationRepositoryError::Conflict)?;
    let deltas = recorded_deltas(transaction, command.conversation_id, operation)?;
    edit_result(
        transaction,
        command.conversation_id,
        command.message_id,
        revision_id,
        deltas,
    )
}

/// Applies a settings update: its CAS on the settings revision, its patch
/// and the snapshot artifacts it stages. The caller bumps the conversation
/// and records the change.
fn write_settings_update(
    transaction: &Transaction<'_>,
    context: &kernel::MutationCtx,
    command: &lettuce_conversations::UpdateConversationSettings,
    drafts: Vec<lettuce_conversations::SnapshotArtifactDraft>,
) -> Result<lettuce_conversations::CurrentConversationSettings, ConversationRepositoryError> {
    require_writable_conversation(transaction, context.conversation_id)?;
    let kind = conversation_kind(transaction, context.conversation_id)?;
    let current = read_current_settings(transaction, context.conversation_id)?;
    match (command.cas_requirement(), &current) {
        (SettingsCasRequirement::CreateOnly, Some(_)) => {
            return Err(ConversationRepositoryError::Conflict);
        }
        (SettingsCasRequirement::Exact(expected), None) => {
            return Err(ConversationRepositoryError::StaleRevision {
                expected,
                actual: Revision::INITIAL,
            });
        }
        (SettingsCasRequirement::Exact(expected), Some(settings))
            if settings.revision != expected =>
        {
            return Err(ConversationRepositoryError::StaleRevision {
                expected,
                actual: settings.revision,
            });
        }
        _ => {}
    }
    let next = command
        .patch
        .apply(current.as_ref(), command.expected_settings_revision)
        .map_err(ConversationRepositoryError::Invalid)?;
    next.validate_against_kind(&kind)
        .map_err(ConversationRepositoryError::Invalid)?;
    for draft in drafts {
        let reference = conversation_artifact_adapter::stage_snapshot_in_transaction(
            transaction,
            draft,
            context.now,
        )
        .map_err(ConversationRepositoryError::ArtifactReference)?;
        transaction
            .execute(
                "INSERT OR IGNORE INTO conversation_snapshot_refs (conversation_id, artifact_id) VALUES (?1, ?2)",
                params![
                    context.conversation_id.to_string(),
                    reference.artifact_id.to_string()
                ],
            )
            .map_err(slice::db)?;
    }
    for reference in lettuce_conversations::conversation_settings_snapshot_references(&next) {
        verify_settings_snapshot(transaction, context.conversation_id, reference)?;
    }
    write_settings(
        transaction,
        context.conversation_id,
        &next,
        current.is_none(),
        context.now,
    )?;
    Ok(next)
}

fn conversation_kind(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<ConversationKind, ConversationRepositoryError> {
    let kind_json: String = transaction
        .query_row(
            "SELECT kind_json FROM conversations WHERE id = ?1",
            [conversation_id.to_string()],
            |row| row.get(0),
        )
        .map_err(slice::db)?;
    slice::decode(&kind_json).map_err(|error| ConversationRepositoryError::Storage {
        reason: error.to_string(),
    })
}

/// Turns a one-to-one conversation's scene setting off when its scene
/// message is tombstoned; a setting already off changes nothing. Answers the
/// new settings revision when it wrote one.
fn clear_scene_setting(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    now: TimestampMillis,
) -> Result<Option<Revision>, ConversationRepositoryError> {
    let ConversationKind::Direct(details) = conversation_kind(transaction, conversation_id)? else {
        return Ok(None);
    };
    let current = read_current_settings(transaction, conversation_id)?;
    let already_off = match &current {
        Some(settings) => match settings.scene_provenance {
            lettuce_conversations::SettingProvenance::Disabled => true,
            lettuce_conversations::SettingProvenance::CurrentOverride => false,
            lettuce_conversations::SettingProvenance::LaunchInherited => {
                matches!(
                    details.scene,
                    lettuce_conversations::SnapshotSelection::Disabled
                )
            }
        },
        None => matches!(
            details.scene,
            lettuce_conversations::SnapshotSelection::Disabled
        ),
    };
    if already_off {
        return Ok(None);
    }
    let next = lettuce_conversations::CurrentConversationSettingsPatch {
        scene: lettuce_conversations::PatchValue::Clear,
        ..lettuce_conversations::CurrentConversationSettingsPatch::default()
    }
    .apply(
        current.as_ref(),
        current.as_ref().map(|settings| settings.revision),
    )
    .map_err(ConversationRepositoryError::Invalid)?;
    write_settings(transaction, conversation_id, &next, current.is_none(), now)?;
    Ok(Some(next.revision))
}

/// Descendants of one message on its own branch. The policy is branch-local
/// by contract: a fork's subtree belongs to that fork, not to this tombstone.
fn branch_descendants(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
    message_id: MessageId,
) -> Result<Vec<MessageId>, ConversationRepositoryError> {
    let mut statement = transaction
        .prepare(
            "WITH RECURSIVE subtree(id) AS (
                 SELECT id FROM conversation_messages
                 WHERE conversation_id = ?1 AND branch_id = ?2 AND parent_message_id = ?3
                 UNION
                 SELECT message.id FROM conversation_messages AS message
                 JOIN subtree ON message.parent_message_id = subtree.id
                 WHERE message.conversation_id = ?1 AND message.branch_id = ?2
             )
             SELECT subtree.id FROM subtree
             JOIN conversation_messages AS message
               ON message.conversation_id = ?1 AND message.id = subtree.id
             WHERE message.visibility <> 'tombstoned'
             ORDER BY message.timeline_ordinal",
        )
        .map_err(slice::db)?;
    let rows: Vec<String> = statement
        .query_map(
            params![
                conversation_id.to_string(),
                branch_id.to_string(),
                message_id.to_string()
            ],
            |row| row.get(0),
        )
        .map_err(slice::db)?
        .collect::<rusqlite::Result<_>>()
        .map_err(slice::db)?;
    drop(statement);
    rows.into_iter().map(slice::parse_id).collect()
}

fn message_effective_time(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    now: TimestampMillis,
) -> Result<TimestampMillis, ConversationRepositoryError> {
    let value: Option<String> = transaction
        .query_row(
            "SELECT companion_clock_json FROM conversation_settings
         WHERE conversation_id = ?1 AND companion_clock_json IS NOT NULL",
            [conversation_id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(slice::db)?;
    let clock = value
        .map(|value| slice::decode::<lettuce_conversations::ConversationClockSettings>(&value))
        .transpose()?
        .unwrap_or_default();
    clock
        .validate()
        .map_err(ConversationRepositoryError::Invalid)?;
    Ok(clock.effective_now(now))
}

fn read_current_settings(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<Option<lettuce_conversations::CurrentConversationSettings>, ConversationRepositoryError>
{
    transaction
        .query_row(
            slice::SETTINGS_SELECT,
            [conversation_id.to_string()],
            slice::read_settings,
        )
        .optional()
        .map_err(slice::db)
}

pub(crate) fn write_settings(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    settings: &lettuce_conversations::CurrentConversationSettings,
    create: bool,
    now: TimestampMillis,
) -> Result<(), ConversationRepositoryError> {
    let revision = slice::sql_revision(settings.revision)?;
    let memory = settings.memory.as_ref().map(slice::encode).transpose()?;
    let model = settings
        .model_override
        .as_ref()
        .map(slice::encode)
        .transpose()?;
    let voice = settings.voice.as_ref().map(slice::encode).transpose()?;
    let prompt = settings.prompt.as_ref().map(slice::encode).transpose()?;
    let lorebooks = settings.lorebooks.as_ref().map(slice::encode).transpose()?;
    let persona = settings.persona.as_ref().map(slice::encode).transpose()?;
    let scene = settings.scene.as_ref().map(slice::encode).transpose()?;
    if create {
        transaction
            .execute(
                "INSERT INTO conversation_settings (conversation_id, revision, author_note, author_note_provenance, memory_json, memory_provenance, model_override_json, model_provenance, voice_json, voice_provenance, prompt_json, prompt_provenance, lorebooks_json, lorebooks_provenance, persona_json, persona_provenance, scene_json, scene_provenance, speaker_selection, speaker_selection_provenance, created_at, updated_at, companion_clock_json, model_settings_json, background_asset_id, background_hidden, chat_mode, disable_character_lorebooks, roleplay_prompt_json, roleplay_prompt_provenance, members_overridden, muted_overridden, member_models_overridden, disable_character_notes, companion_mode, companion_pause) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?20, ?21, ?19, ?19, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33, ?34, ?35)",
                params![
                    conversation_id.to_string(),
                    revision,
                    settings.author_note,
                    slice::provenance_name(settings.author_note_provenance),
                    memory,
                    slice::provenance_name(settings.memory_provenance),
                    model,
                    slice::provenance_name(settings.model_provenance),
                    voice,
                    slice::provenance_name(settings.voice_provenance),
                    prompt,
                    slice::provenance_name(settings.prompt_provenance),
                    lorebooks,
                    slice::provenance_name(settings.lorebooks_provenance),
                    persona,
                    slice::provenance_name(settings.persona_provenance),
                    scene,
                    slice::provenance_name(settings.scene_provenance),
                    now.get(),
                    settings.speaker_selection.map(slice::speaker_selection_name),
                    slice::provenance_name(settings.speaker_selection_provenance),
                    settings.companion_clock.as_ref().map(slice::encode).transpose()?,
                    crate::conversation::conversation_vertical_slice::encode_model_settings(&settings.model_settings)?,
                    crate::conversation::conversation_vertical_slice::background_asset(settings.background),
                    crate::conversation::conversation_vertical_slice::background_hidden(settings.background),
                    Option::<String>::None,
                    settings.disable_character_lorebooks,
                    Option::<String>::None,
                    slice::provenance_name(lettuce_conversations::SettingProvenance::LaunchInherited),
                    settings.members_overridden,
                    settings.muted_overridden,
                    settings.member_models_overridden,
                    settings.disable_character_notes,
                    settings.companion_mode,
                    settings.companion_pause,
                ],
            )
            .map_err(kernel::map_constraint)?;
        return Ok(());
    }
    let changed = transaction
        .execute(
            "UPDATE conversation_settings SET revision = ?2, author_note = ?3, author_note_provenance = ?4, memory_json = ?5, memory_provenance = ?6, model_override_json = ?7, model_provenance = ?8, voice_json = ?9, voice_provenance = ?10, prompt_json = ?11, prompt_provenance = ?12, lorebooks_json = ?13, lorebooks_provenance = ?14, persona_json = ?15, persona_provenance = ?16, scene_json = ?17, scene_provenance = ?18, updated_at = ?19, speaker_selection = ?21, speaker_selection_provenance = ?22, companion_clock_json = ?23, model_settings_json = ?24, background_asset_id = ?25, background_hidden = ?26, chat_mode = ?27, disable_character_lorebooks = ?28, roleplay_prompt_json = ?29, roleplay_prompt_provenance = ?30, members_overridden = ?31, muted_overridden = ?32, member_models_overridden = ?33, disable_character_notes = ?34, companion_mode = ?35, companion_pause = ?36 WHERE conversation_id = ?1 AND revision = ?20",
            params![
                conversation_id.to_string(),
                revision,
                settings.author_note,
                slice::provenance_name(settings.author_note_provenance),
                memory,
                slice::provenance_name(settings.memory_provenance),
                model,
                slice::provenance_name(settings.model_provenance),
                voice,
                slice::provenance_name(settings.voice_provenance),
                prompt,
                slice::provenance_name(settings.prompt_provenance),
                lorebooks,
                slice::provenance_name(settings.lorebooks_provenance),
                persona,
                slice::provenance_name(settings.persona_provenance),
                scene,
                slice::provenance_name(settings.scene_provenance),
                now.get(),
                revision - 1,
                settings.speaker_selection.map(slice::speaker_selection_name),
                slice::provenance_name(settings.speaker_selection_provenance),
                settings.companion_clock.as_ref().map(slice::encode).transpose()?,
                crate::conversation::conversation_vertical_slice::encode_model_settings(&settings.model_settings)?,
                crate::conversation::conversation_vertical_slice::background_asset(settings.background),
                    crate::conversation::conversation_vertical_slice::background_hidden(settings.background),
                Option::<String>::None,
                settings.disable_character_lorebooks,
                Option::<String>::None,
                slice::provenance_name(lettuce_conversations::SettingProvenance::LaunchInherited),
                settings.members_overridden,
                settings.muted_overridden,
                settings.member_models_overridden,
                settings.disable_character_notes,
                settings.companion_mode,
                settings.companion_pause,
            ],
        )
        .map_err(kernel::map_constraint)?;
    if changed == 0 {
        return Err(ConversationRepositoryError::Conflict);
    }
    Ok(())
}

fn memory_revision_ids(turn: &GenerationTurn) -> Vec<lettuce_types::MemoryRevisionId> {
    turn.memory
        .as_ref()
        .map(|memory| memory.revision_id)
        .into_iter()
        .collect()
}

pub(crate) fn load_turn(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
) -> Result<GenerationTurn, ConversationRepositoryError> {
    let sql = format!(
        "{} WHERE conversation_id = ?1 AND id = ?2",
        conversation_query::turn_select_sql()
    );
    transaction
        .query_row(
            &sql,
            params![conversation_id.to_string(), turn_id.to_string()],
            |row| {
                conversation_query::hydrate_turn_row(transaction, row)
                    .map_err(|_| rusqlite::Error::InvalidQuery)
            },
        )
        .optional()
        .map_err(slice::db)?
        .ok_or(ConversationRepositoryError::NotFound)
}

fn load_attempt(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    attempt_id: GenerationAttemptId,
) -> Result<GenerationAttempt, ConversationRepositoryError> {
    let (attempts, _) =
        conversation_query::hydrate_attempts(transaction, conversation_id, turn_id)?;
    attempts
        .into_iter()
        .find(|attempt| attempt.id == attempt_id)
        .ok_or(ConversationRepositoryError::NotFound)
}

/// The begin result carries the post-mutation conversation plus the turn and
/// its opening attempt, all read back from the rows that were just written.
fn begin_generation(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
) -> Result<BeginGeneration, ConversationRepositoryError> {
    let conversation =
        slice::hydrate_conversation(transaction, conversation_id, || {})?.conversation;
    let turn = load_turn(transaction, conversation_id, turn_id)?;
    let attempt =
        turn.attempts
            .first()
            .cloned()
            .ok_or_else(|| ConversationRepositoryError::Storage {
                reason: "begin generation: a required value is missing".to_owned(),
            })?;
    Ok(BeginGeneration {
        conversation,
        turn,
        attempt,
    })
}

fn replayed_turn(
    operation: &lettuce_conversations::OperationRecord,
) -> Result<GenerationTurnId, ConversationRepositoryError> {
    match operation.result {
        OperationResultRef::Turn(turn_id) => Ok(turn_id),
        _ => Err(ConversationRepositoryError::Storage {
            reason: "replayed turn: stored data failed a consistency check".to_owned(),
        }),
    }
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredSpeakerDetails {
    method: lettuce_conversations::SpeakerDecisionMethod,
    fallback: lettuce_conversations::SpeakerFallback,
    reference: Option<lettuce_conversations::SpeakerDecisionReference>,
    rationale_summary: Option<String>,
    decision_model: Option<lettuce_conversations::ModelSelectionSnapshot>,
    usage_event_id: Option<lettuce_types::UsageEventId>,
}

pub(crate) fn encode_speaker_details(
    decision: &SelectedSpeakerDecision,
) -> Result<String, ConversationRepositoryError> {
    slice::encode(&StoredSpeakerDetails {
        method: decision.method,
        fallback: decision.fallback,
        reference: decision.reference,
        rationale_summary: decision.rationale_summary.clone(),
        decision_model: decision.decision_model.clone(),
        usage_event_id: decision.usage_event_id,
    })
}

/// The group's current membership a group conversation follows, read in
/// the caller's transaction; none for a one-to-one chat or a group that no
/// longer exists.
pub(crate) fn group_membership_in(
    transaction: &Transaction<'_>,
    conversation: &lettuce_conversations::Conversation,
) -> Result<Option<lettuce_conversations::GroupMembership>, ConversationRepositoryError> {
    let ConversationKind::Group(details) = &conversation.kind else {
        return Ok(None);
    };
    let group_id = details.group.source_id.to_string();
    let exists: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM groups WHERE id = ?1)",
            [&group_id],
            |row| row.get(0),
        )
        .map_err(slice::db)?;
    if !exists {
        return Ok(None);
    }
    let mut statement = transaction
        .prepare(
            "SELECT character_id, muted FROM group_members WHERE group_id = ?1 ORDER BY ordinal",
        )
        .map_err(slice::db)?;
    let members = statement
        .query_map([&group_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0))
        })
        .map_err(slice::db)?
        .map(|row| {
            let (character_id, muted) = row.map_err(slice::db)?;
            Ok(lettuce_conversations::GroupMembershipMember {
                character_id: slice::parse_id(character_id)?,
                muted,
            })
        })
        .collect::<Result<Vec<_>, ConversationRepositoryError>>()?;
    Ok(Some(lettuce_conversations::GroupMembership { members }))
}

/// The participants a conversation uses now, read in the caller's
/// transaction (`lettuce_conversations::effective_participants`).
pub(crate) fn effective_participants_in(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<Vec<lettuce_conversations::ConversationParticipant>, ConversationRepositoryError> {
    let conversation = conversation_value(transaction, conversation_id)?;
    let membership = group_membership_in(transaction, &conversation)?;
    Ok(lettuce_conversations::effective_participants(
        &conversation,
        membership.as_ref(),
    ))
}

/// A group conversation keeps one enabled, unmuted character after a
/// participant change.
fn require_active_member_in(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<(), ConversationRepositoryError> {
    if slice::conversation_kind_name(transaction, conversation_id)? != "group" {
        return Ok(());
    }
    lettuce_conversations::require_active_member(&effective_participants_in(
        transaction,
        conversation_id,
    )?)
    .map_err(ConversationRepositoryError::Invalid)
}

fn validate_resolved_speaker(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    turn: &GenerationTurn,
    decision: &SelectedSpeakerDecision,
) -> Result<(), ConversationRepositoryError> {
    let effective = effective_participants_in(transaction, conversation_id)?;
    let Some(participant) = effective
        .iter()
        .find(|participant| participant.id == decision.participant_id)
    else {
        return Err(ConversationRepositoryError::Conflict);
    };
    if participant.role != lettuce_conversations::ParticipantRole::Character || !participant.enabled
    {
        return Err(ConversationRepositoryError::Conflict);
    }
    if decision.method != lettuce_conversations::SpeakerDecisionMethod::Explicit
        && participant.muted
    {
        return Err(ConversationRepositoryError::Conflict);
    }
    if turn.forced_speaker != Some(decision.participant_id) && turn.forced_speaker.is_some() {
        return Err(ConversationRepositoryError::Invalid(
            lettuce_conversations::ValidationError::InvalidReference {
                field: "resolve_group_speaker.forced_speaker",
            },
        ));
    }
    if matches!(turn.operation, GenerationOperation::Regenerate) && turn.forced_speaker.is_none() {
        let GenerationTarget::ExistingCandidate {
            message_id,
            prior_candidate_id,
        } = turn.target
        else {
            return Err(ConversationRepositoryError::Conflict);
        };
        let target_author: String = transaction
            .query_row(
                "SELECT author_participant_id FROM conversation_message_candidates WHERE conversation_id = ?1 AND id = ?2 AND message_id = ?3",
                params![
                    conversation_id.to_string(),
                    prior_candidate_id.to_string(),
                    message_id.to_string(),
                ],
                |row| row.get(0),
            )
            .optional()
            .map_err(slice::db)?
            .ok_or(ConversationRepositoryError::NotFound)?;
        let target_author: ConversationParticipantId = slice::parse_id(target_author)?;
        let author_speaks = effective
            .iter()
            .any(|participant| participant.id == target_author && participant.enabled);
        if author_speaks {
            turn.validate_regeneration_speaker(Some(target_author), Some(decision.participant_id))
                .map_err(ConversationRepositoryError::Invalid)?;
        }
    }
    Ok(())
}

pub(crate) fn allocate_timeline_ordinal(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<i64, ConversationRepositoryError> {
    transaction
        .query_row(
            "UPDATE conversations SET next_timeline_ordinal = next_timeline_ordinal + 1 WHERE id = ?1 RETURNING next_timeline_ordinal - 1",
            [conversation_id.to_string()],
            |row| row.get(0),
        )
        .map_err(kernel::map_constraint)
}

/// Writes an authored message, its first revision, and the media projection for
/// that revision, then advances the branch head onto it.
fn insert_authored_message(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
    message: &MessageDraft,
    parent_message_id: Option<MessageId>,
    now: TimestampMillis,
) -> Result<(MessageId, MessageRevisionId), ConversationRepositoryError> {
    let message_id = MessageId::new();
    let revision_id = MessageRevisionId::new();
    let ordinal = allocate_timeline_ordinal(transaction, conversation_id)?;
    let effective_at = message_effective_time(transaction, conversation_id, now)?;
    transaction
        .execute(
            "INSERT INTO conversation_messages (conversation_id, id, branch_id, parent_message_id, author_participant_id, role, timeline_ordinal, logical_time, effective_time, visibility, pinned, scene_edited, active_revision_id, active_candidate_id, revision, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?13, ?9, ?10, ?11, ?12, NULL, 1, ?8, ?8)",
            params![
                conversation_id.to_string(),
                message_id.to_string(),
                branch_id.to_string(),
                parent_message_id.map(|id| id.to_string()),
                message.author_participant_id.map(|id| id.to_string()),
                kernel::message_role_name(message.role),
                ordinal,
                now.get(),
                kernel::message_visibility_name(message.visibility),
                i64::from(message.pinned),
                i64::from(message.scene_edited),
                revision_id.to_string(),
                effective_at.get(),
            ],
        )
        .map_err(kernel::map_constraint)?;
    transaction
        .execute(
            "INSERT INTO conversation_message_revisions (conversation_id, id, message_id, branch_id, sequence, parts_json, authored_at, source_turn_id, provider_replay_artifact_id, provider_replay_retention) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, NULL, NULL, NULL)",
            params![
                conversation_id.to_string(),
                revision_id.to_string(),
                message_id.to_string(),
                branch_id.to_string(),
                slice::encode(&message.parts)?,
                now.get(),
            ],
        )
        .map_err(kernel::map_constraint)?;
    for (part_ordinal, part) in message.parts.iter().enumerate() {
        let MessagePart::MediaAsset { asset_id, role } = part else {
            continue;
        };
        transaction
            .execute(
                "INSERT INTO revision_media_refs (conversation_id, message_revision_id, part_ordinal, asset_id, media_role, state, created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'active', ?6)",
                params![
                    conversation_id.to_string(),
                    revision_id.to_string(),
                    i64::try_from(part_ordinal).map_err(|error| ConversationRepositoryError::Storage {
                        reason: error.to_string(),
                    })?,
                    asset_id.to_string(),
                    conversation_creator::media_role_name(*role),
                    now.get(),
                ],
            )
            .map_err(kernel::map_media_ref)?;
    }
    transaction
        .execute(
            "UPDATE conversation_branches SET head_message_id = ?1, updated_at = ?2 WHERE conversation_id = ?3 AND id = ?4",
            params![
                message_id.to_string(),
                now.get(),
                conversation_id.to_string(),
                branch_id.to_string(),
            ],
        )
        .map_err(kernel::map_constraint)?;
    Ok((message_id, revision_id))
}

/// Advances the turn revision, optionally applying a lifecycle transition in
/// the same statement. The column list stays narrow: the intent-immutability
/// trigger aborts an update that names an intent column, even unchanged.
fn advance_turn(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    turn_id: GenerationTurnId,
    status: Option<GenerationTurnStatus>,
    now: TimestampMillis,
) -> Result<(), ConversationRepositoryError> {
    let changed = match status {
        Some(status) => {
            let current: Option<String> = transaction
                .query_row(
                    "SELECT status FROM conversation_turns WHERE conversation_id = ?1 AND id = ?2",
                    params![conversation_id.to_string(), turn_id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(slice::db)?;
            let current = current.ok_or(ConversationRepositoryError::NotFound)?;
            require_transition(conversation_query::generation_status(&current)?, status)?;
            transaction
                .execute(
                "UPDATE conversation_turns SET status = ?3, revision = revision + 1, updated_at = ?4 WHERE conversation_id = ?1 AND id = ?2",
                params![
                    conversation_id.to_string(),
                    turn_id.to_string(),
                    kernel::generation_status_name(status),
                    now.get(),
                ],
            )
                .map_err(kernel::map_constraint)?
        }
        None => transaction
            .execute(
                "UPDATE conversation_turns SET revision = revision + 1, updated_at = ?3 WHERE conversation_id = ?1 AND id = ?2",
                params![
                    conversation_id.to_string(),
                    turn_id.to_string(),
                    now.get(),
                ],
            )
            .map_err(kernel::map_constraint)?,
    };
    if changed == 0 {
        return Err(ConversationRepositoryError::NotFound);
    }
    Ok(())
}

impl Database {
    /// Archive and restore are the same write with different endpoints, and
    /// the domain's own transition table decides which one is legal now.
    fn change_lifecycle(
        &self,
        conversation_id: ConversationId,
        expected_revision: Revision,
        operation: &OperationToken,
        kind: OperationKind,
        lifecycle: ConversationLifecycle,
        now: TimestampMillis,
    ) -> Result<
        lettuce_conversations::MutationCommit<lettuce_conversations::Conversation>,
        ConversationRepositoryError,
    > {
        kernel::run_mutation(
            self,
            conversation_id,
            kind,
            operation,
            now,
            |transaction, context| {
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    expected_revision,
                )?;
                if !conversation.lifecycle.can_transition_to(lifecycle) {
                    return Err(ConversationRepositoryError::Conflict);
                }
                transaction
                    .execute(
                        "UPDATE conversations SET lifecycle = ?2 WHERE id = ?1",
                        params![
                            context.conversation_id.to_string(),
                            slice::lifecycle_name(lifecycle),
                        ],
                    )
                    .map_err(kernel::map_constraint)?;
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                Ok(kernel::Staged {
                    value: conversation_value(transaction, context.conversation_id)?,
                    result: OperationResultRef::Conversation(context.conversation_id),
                    events: vec![kernel::StagedEvent {
                        conversation_revision: revision,
                        at: context.now,
                        event: ConversationOutboxEvent::ConversationLifecycleChanged {
                            conversation_id: context.conversation_id,
                            lifecycle,
                            at: context.now,
                        },
                    }],
                })
            },
            |transaction, _| {
                let value = conversation_value(transaction, conversation_id)?;
                if value.lifecycle != lifecycle {
                    return Err(ConversationRepositoryError::Conflict);
                }
                Ok(value)
            },
        )
    }

    /// Checkpoints address a turn directly, so the owning conversation is
    /// resolved before the mutation transaction opens.
    fn conversation_for_turn(
        &self,
        turn_id: GenerationTurnId,
    ) -> Result<ConversationId, ConversationRepositoryError> {
        let connection =
            self.connection()
                .map_err(|error| ConversationRepositoryError::Storage {
                    reason: error.to_string(),
                })?;
        let mut statement = connection
            .prepare("SELECT conversation_id FROM conversation_turns WHERE id = ?1 LIMIT 2")
            .map_err(slice::db)?;
        let mut owners = Vec::new();
        for row in statement
            .query_map([turn_id.to_string()], |row| row.get::<_, String>(0))
            .map_err(slice::db)?
        {
            owners.push(row.map_err(slice::db)?);
        }
        drop(statement);
        drop(connection);
        if owners.len() > 1 {
            return Err(ConversationRepositoryError::Storage {
                reason: "conversation for turn: stored data failed a consistency check".to_owned(),
            });
        }
        slice::parse_id(owners.pop().ok_or(ConversationRepositoryError::NotFound)?)
    }
}

fn restored_events(
    restored: bool,
    context: &kernel::MutationCtx,
    revision: Revision,
) -> Vec<kernel::StagedEvent> {
    if restored {
        vec![kernel::restored_event(
            context.conversation_id,
            revision,
            context.now,
        )]
    } else {
        Vec::new()
    }
}

/// Stores the scene image a finalized reply variant asks for; a variant that
/// asks for none leaves every other variant's follow-up as it is.
fn save_scene_follow_up(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
    candidate_id: MessageCandidateId,
    draft: Option<&lettuce_conversations::SceneFollowUpDraft>,
    now: TimestampMillis,
) -> Result<(), ConversationRepositoryError> {
    if let Some(draft) = draft {
        transaction
            .execute(
                "INSERT INTO scene_image_follow_ups (conversation_id, target_kind, target_id, candidate_id, message_id, prompt, mode, state, generation, attempt, created_at, updated_at, cast_json) VALUES (?1, 'candidate', ?2, ?2, ?3, ?4, ?5, 'pending', 0, 0, ?6, ?6, ?7)",
                params![
                    conversation_id.to_string(),
                    candidate_id.to_string(),
                    message_id.to_string(),
                    draft.prompt,
                    if draft.ask_first { "ask_first" } else { "auto" },
                    now.get(),
                    draft
                        .cast
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()
                        .map_err(|_| ConversationRepositoryError::Storage {
                            reason: "save scene follow-up: the cast could not be encoded".to_owned(),
                        })?,
                ],
            )
            .map_err(kernel::map_constraint)?;
    }
    Ok(())
}

pub(crate) fn choose_candidate_with_hook<F>(
    database: &Database,
    command: &ChooseCandidate,
    now: TimestampMillis,
    hook: F,
) -> Result<ChooseCandidateResult, ConversationRepositoryError>
where
    F: FnOnce(&Transaction<'_>, MessageId) -> Result<(), ConversationRepositoryError>,
{
    lettuce_conversations::ConversationMutation::Choose(command.clone())
        .validate()
        .map_err(ConversationRepositoryError::Invalid)?;
    kernel::run_mutation(
        database,
        command.conversation_id,
        OperationKind::ChooseCandidate,
        &command.operation,
        now,
        |transaction, context| {
            let conversation = kernel::cas_conversation(
                transaction,
                context.conversation_id,
                command.expected_revision,
            )?;
            kernel::require_writable(&conversation)?;
            let author: Option<String> = transaction
                .query_row(
                    "SELECT author_participant_id FROM conversation_message_candidates WHERE conversation_id = ?1 AND id = ?2 AND message_id = ?3",
                    params![
                        context.conversation_id.to_string(),
                        command.candidate_id.to_string(),
                        command.message_id.to_string(),
                    ],
                    |row| row.get(0),
                )
                .optional()
                .map_err(slice::db)?;
            let author = author.ok_or(ConversationRepositoryError::NotFound)?;
            require_no_live_turn_for_message(
                transaction,
                context.conversation_id,
                command.message_id,
            )?;
            if companion_message_locked(
                transaction,
                context.conversation_id,
                conversation_value(transaction, context.conversation_id)?.active_branch_id,
                command.message_id,
            )? {
                return Err(ConversationRepositoryError::Unsupported {
                    reason: lettuce_conversations::COMPANION_EDIT_ONLY_LAST,
                });
            }
            let state = message_state(transaction, context.conversation_id, command.message_id)?;
            if state.visibility == "tombstoned" {
                return Err(ConversationRepositoryError::Conflict);
            }
            let edit = latest_edit_of(
                transaction,
                context.conversation_id,
                command.message_id,
                command.candidate_id,
            )?;
            let chosen = edit.map_or(MediaOwner::Candidate(command.candidate_id), |id| {
                MediaOwner::Revision(id)
            });
            let retired = state.render_owner().filter(|owner| *owner != chosen);
            let (revision_id, candidate_id) = match chosen {
                MediaOwner::Revision(id) => (Some(id.to_string()), None),
                MediaOwner::Candidate(id) => (None, Some(id.to_string())),
            };
            let changed = transaction
                .execute(
                    "UPDATE conversation_messages SET active_candidate_id = ?3, active_revision_id = ?6, author_participant_id = ?4, revision = revision + 1, updated_at = ?5 WHERE conversation_id = ?1 AND id = ?2",
                    params![
                        context.conversation_id.to_string(),
                        command.message_id.to_string(),
                        candidate_id,
                        author,
                        context.now.get(),
                        revision_id,
                    ],
                )
                .map_err(kernel::map_constraint)?;
            if changed == 0 {
                return Err(ConversationRepositoryError::NotFound);
            }
            hook(transaction, command.message_id)?;
            let mut owned_deltas = Vec::new();
            if let Some(retired) = retired {
                set_owner_media_state(transaction, context.conversation_id, retired, "historical")?;
                let assets = owner_assets(transaction, context.conversation_id, retired)?;
                owned_deltas.push((
                    retired,
                    owner_deltas(&assets, retired, AssetReferenceState::Historical),
                ));
            }
            set_owner_media_state(transaction, context.conversation_id, chosen, "active")?;
            let assets = owner_assets(transaction, context.conversation_id, chosen)?;
            owned_deltas.insert(
                0,
                (
                    chosen,
                    owner_deltas(&assets, chosen, AssetReferenceState::Active),
                ),
            );
            let revision =
                kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
            let mut events = vec![kernel::StagedEvent {
                conversation_revision: revision,
                at: context.now,
                event: ConversationOutboxEvent::CandidateChosen {
                    conversation_id: context.conversation_id,
                    message_id: command.message_id,
                    candidate_id: command.candidate_id,
                    at: context.now,
                },
            }];
            for (owner, changes) in owned_deltas {
                if changes.is_empty() {
                    continue;
                }
                events.push(kernel::StagedEvent {
                    conversation_revision: revision,
                    at: context.now,
                    event: owner_event(context.conversation_id, owner, changes, context.now),
                });
            }
            Ok(kernel::Staged {
                value: load_message(transaction, context.conversation_id, command.message_id)?,
                result: OperationResultRef::Message(command.message_id),
                events,
            })
        },
        |transaction, operation| {
            replayed_message(operation, command.message_id)?;
            let recorded = recorded_events(transaction, command.conversation_id, operation)?
                .into_iter()
                .any(|event| {
                    matches!(
                        event,
                        ConversationOutboxEvent::CandidateChosen { candidate_id, .. }
                            if candidate_id == command.candidate_id
                    )
                });
            if !recorded {
                return Err(ConversationRepositoryError::Conflict);
            }
            load_message(transaction, command.conversation_id, command.message_id)
        },
    )
}

pub(crate) fn edit_message_with_hook<F>(
    database: &Database,
    command: &EditMessage,
    now: TimestampMillis,
    hook: F,
) -> Result<EditMessageResult, ConversationRepositoryError>
where
    F: FnOnce(&Transaction<'_>, MessageId) -> Result<(), ConversationRepositoryError>,
{
    lettuce_conversations::ConversationMutation::Edit(command.clone())
        .validate()
        .map_err(ConversationRepositoryError::Invalid)?;
    kernel::run_mutation(
        database,
        command.conversation_id,
        OperationKind::Edit,
        &command.operation,
        now,
        |transaction, context| {
            let conversation = kernel::cas_conversation(
                transaction,
                context.conversation_id,
                command.expected_revision,
            )?;
            kernel::require_writable(&conversation)?;
            if companion_message_locked(
                transaction,
                context.conversation_id,
                conversation_value(transaction, context.conversation_id)?.active_branch_id,
                command.message_id,
            )? {
                return Err(ConversationRepositoryError::Unsupported {
                    reason: lettuce_conversations::COMPANION_EDIT_ONLY_LAST,
                });
            }
            let written = write_edit(transaction, context, command)?;
            hook(transaction, command.message_id)?;
            let revision =
                kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
            let events = edit_events(context, revision, command.message_id, &written);
            Ok(kernel::Staged {
                value: edit_result(
                    transaction,
                    context.conversation_id,
                    command.message_id,
                    written.revision_id,
                    written
                        .owned_deltas
                        .into_iter()
                        .flat_map(|(_, changes)| changes)
                        .collect(),
                )?,
                result: OperationResultRef::Message(command.message_id),
                events,
            })
        },
        |transaction, operation| replayed_edit(transaction, command, operation),
    )
}

pub(crate) fn begin_send_with_hook<F>(
    database: &Database,
    command: &SendConversation,
    now: TimestampMillis,
    hook: F,
) -> Result<SendConversationResult, ConversationRepositoryError>
where
    F: FnOnce(
        &Transaction<'_>,
        GenerationTurnId,
        MessageId,
    ) -> Result<(), ConversationRepositoryError>,
{
    command
        .validate()
        .map_err(ConversationRepositoryError::Invalid)?;
    let turn_key = turn_key(OperationKind::Send, &command.operation)?;
    kernel::run_mutation(
        database,
        command.conversation_id,
        OperationKind::Send,
        &command.operation,
        now,
        |transaction, context| {
            let conversation = kernel::cas_conversation(
                transaction,
                context.conversation_id,
                command.expected_revision,
            )?;
            kernel::require_writable(&conversation)?;
            let restored = kernel::restore_for_user_write(transaction, &conversation)?;
            require_active_branch(transaction, context.conversation_id, command.branch_id)?;
            require_no_live_turn(transaction, context.conversation_id)?;
            require_speaker_shape(
                transaction,
                context.conversation_id,
                None,
                command.swap_roles,
            )?;
            let parent_message_id =
                branch_parent(transaction, context.conversation_id, command.branch_id)?;
            let (message_id, revision_id) = insert_authored_message(
                transaction,
                command.conversation_id,
                command.branch_id,
                &command.message,
                parent_message_id,
                context.now,
            )?;
            let turn_id = GenerationTurnId::new();
            insert_turn(
                transaction,
                &TurnDraft {
                    conversation_id: context.conversation_id,
                    turn_id,
                    branch_id: command.branch_id,
                    operation: GenerationOperation::Send,
                    input: GenerationInput::UserMessage { message_id },
                    target: GenerationTarget::NewAssistant {
                        message_id: MessageId::new(),
                        parent_message_id: Some(message_id),
                    },
                    idempotency_key: turn_key,
                    guidance: None,
                    model_override: None,
                    forced_speaker: None,
                    swap_roles: command.swap_roles,
                },
                context.now,
            )?;
            insert_first_attempt(transaction, context.conversation_id, turn_id)?;
            hook(transaction, turn_id, message_id)?;
            let revision =
                kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
            let value = begin_generation(transaction, context.conversation_id, turn_id)?;
            let mut events = restored_events(restored, context, revision);
            events.push(kernel::StagedEvent {
                conversation_revision: revision,
                at: context.now,
                event: lettuce_conversations::ConversationOutboxEvent::MessageCommitted {
                    conversation_id: context.conversation_id,
                    branch_id: command.branch_id,
                    message_id,
                    revision_id: Some(revision_id),
                    candidate_id: None,
                    at: context.now,
                },
            });
            Ok(kernel::Staged {
                value,
                result: OperationResultRef::Turn(turn_id),
                events,
            })
        },
        |transaction, operation| {
            begin_generation(
                transaction,
                command.conversation_id,
                replayed_turn(operation)?,
            )
        },
    )
}

pub(crate) fn begin_continue_with_hook<F>(
    database: &Database,
    command: &ContinueConversation,
    now: TimestampMillis,
    hook: F,
) -> Result<ContinueConversationResult, ConversationRepositoryError>
where
    F: FnOnce(&Transaction<'_>, GenerationTurnId) -> Result<(), ConversationRepositoryError>,
{
    let turn_key = turn_key(OperationKind::Continue, &command.operation)?;
    kernel::run_mutation(
        database,
        command.conversation_id,
        OperationKind::Continue,
        &command.operation,
        now,
        |transaction, context| {
            let conversation = kernel::cas_conversation(
                transaction,
                context.conversation_id,
                command.expected_revision,
            )?;
            kernel::require_writable(&conversation)?;
            let restored = kernel::restore_for_user_write(transaction, &conversation)?;
            require_active_branch(transaction, context.conversation_id, command.branch_id)?;
            require_no_live_turn(transaction, context.conversation_id)?;
            require_speaker_shape(
                transaction,
                context.conversation_id,
                command.forced_speaker,
                command.swap_roles,
            )?;
            let head_message_id =
                branch_parent(transaction, context.conversation_id, command.branch_id)?
                    .ok_or(ConversationRepositoryError::Conflict)?;
            let turn_id = GenerationTurnId::new();
            insert_turn(
                transaction,
                &TurnDraft {
                    conversation_id: context.conversation_id,
                    turn_id,
                    branch_id: command.branch_id,
                    operation: GenerationOperation::Continue,
                    input: GenerationInput::ExistingHead { head_message_id },
                    target: GenerationTarget::NewAssistant {
                        message_id: MessageId::new(),
                        parent_message_id: Some(head_message_id),
                    },
                    idempotency_key: turn_key,
                    guidance: None,
                    model_override: None,
                    forced_speaker: command.forced_speaker,
                    swap_roles: command.swap_roles,
                },
                context.now,
            )?;
            insert_first_attempt(transaction, context.conversation_id, turn_id)?;
            hook(transaction, turn_id)?;
            let revision =
                kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
            let value = begin_generation(transaction, context.conversation_id, turn_id)?;
            Ok(kernel::Staged {
                value,
                result: OperationResultRef::Turn(turn_id),
                events: restored_events(restored, context, revision),
            })
        },
        |transaction, operation| {
            begin_generation(
                transaction,
                command.conversation_id,
                replayed_turn(operation)?,
            )
        },
    )
}

/// Every port method is implemented here; the kernel owns the shared
/// transaction, idempotency and outbox order they all run through.
/// The tombstone `command` describes. With `guard_shared`, removing a
/// message another branch still shows is `Conflict`.
fn tombstone_staged(
    transaction: &Transaction<'_>,
    context: &kernel::MutationCtx,
    command: &TombstoneMessage,
    guard_shared: bool,
) -> Result<kernel::Staged<TombstoneResult>, ConversationRepositoryError> {
    let conversation = kernel::cas_conversation(
        transaction,
        context.conversation_id,
        command.expected_revision,
    )?;
    kernel::require_writable(&conversation)?;
    let state = message_state(transaction, context.conversation_id, command.message_id)?;
    if state.visibility == "tombstoned" {
        return Err(ConversationRepositoryError::Conflict);
    }
    require_no_live_turn_for_message(transaction, context.conversation_id, command.message_id)?;
    let descendants = match command.descendants {
        DescendantPolicy::Tombstone => branch_descendants(
            transaction,
            context.conversation_id,
            state.branch_id,
            command.message_id,
        )?,
        DescendantPolicy::Preserve | DescendantPolicy::Fork => Vec::new(),
    };
    if guard_shared {
        let mut ids = descendants.clone();
        ids.push(command.message_id);
        if conversation_query::any_on_other_branches(
            transaction,
            context.conversation_id,
            state.branch_id,
            &ids,
        )? {
            return Err(ConversationRepositoryError::Conflict);
        }
    }
    for descendant in &descendants {
        require_no_live_turn_for_message(transaction, context.conversation_id, *descendant)?;
    }
    // Memory progress taken over from elsewhere must not reach past the first deleted message.
    transaction
        .execute(
            "WITH RECURSIVE prefix(id) AS (
                 SELECT ?3 UNION ALL SELECT message.parent_message_id
                   FROM conversation_messages message JOIN prefix ON message.id = prefix.id
                  WHERE message.conversation_id = ?1 AND message.parent_message_id IS NOT NULL
             )
             UPDATE memory_synced_cursors
                SET window_end = min(window_end, (
                    SELECT count(*) FROM conversation_messages message
                      JOIN prefix ON message.id = prefix.id
                     WHERE message.conversation_id = ?1 AND message.id <> ?3
                       AND message.role IN ('user','assistant') AND message.visibility = 'visible'))
              WHERE conversation_id = ?1 AND branch_id = ?2",
            params![
                context.conversation_id.to_string(),
                state.branch_id.to_string(),
                command.message_id.to_string(),
            ],
        )
        .map_err(kernel::map_constraint)?;
    let mut owned_deltas = Vec::new();
    let mut affected_revision_ids = Vec::new();
    let mut scene_tombstoned = false;
    for message_id in std::iter::once(command.message_id).chain(descendants.clone()) {
        let affected = message_state(transaction, context.conversation_id, message_id)?;
        scene_tombstoned |= affected.role == "scene";
        transaction
            .execute(
                "UPDATE conversation_messages SET visibility = 'tombstoned', revision = revision + 1, updated_at = ?3 WHERE conversation_id = ?1 AND id = ?2",
                params![
                    context.conversation_id.to_string(),
                    message_id.to_string(),
                    context.now.get(),
                ],
            )
            .map_err(kernel::map_constraint)?;
        if let Some(revision_id) = affected.active_revision_id {
            affected_revision_ids.push(revision_id);
        }
        if let Some(owner) = affected.render_owner() {
            set_owner_media_state(transaction, context.conversation_id, owner, "historical")?;
            let assets = owner_assets(transaction, context.conversation_id, owner)?;
            if !assets.is_empty() {
                owned_deltas.push((
                    owner,
                    owner_deltas(&assets, owner, AssetReferenceState::Released),
                ));
            }
        }
    }
    retreat_branch_head(
        transaction,
        context.conversation_id,
        state.branch_id,
        context.now,
    )?;
    let forked_branch = match command.descendants {
        DescendantPolicy::Fork => {
            let parent_message_id = state
                .parent_message_id
                .ok_or(ConversationRepositoryError::Conflict)?;
            let parent = message_state(transaction, context.conversation_id, parent_message_id)?;
            let branch_id = ConversationBranchId::new();
            transaction
                .execute(
                    "INSERT INTO conversation_branches (conversation_id, id, parent_branch_id, fork_message_id, head_message_id, status, revision, created_at, updated_at, label, label_updated_at) VALUES (?1, ?2, ?3, ?4, NULL, 'active', 1, ?5, ?5, (SELECT title || ' (branch)' FROM conversations WHERE id = ?1), ?5)",
                    params![
                        context.conversation_id.to_string(),
                        branch_id.to_string(),
                        parent.branch_id.to_string(),
                        parent_message_id.to_string(),
                        context.now.get(),
                    ],
                )
                .map_err(kernel::map_constraint)?;
            crate::memory::memory_branch_adapter::seed_branch_space_in(
                transaction,
                context.conversation_id,
                parent.branch_id,
                branch_id,
                parent_message_id,
                false,
            )?;
            select_active_branch(transaction, context.conversation_id, branch_id)?;
            Some(load_branch(
                transaction,
                context.conversation_id,
                branch_id,
            )?)
        }
        DescendantPolicy::Preserve | DescendantPolicy::Tombstone => None,
    };
    let settings_revision = if scene_tombstoned {
        clear_scene_setting(transaction, context.conversation_id, context.now)?
    } else {
        None
    };
    let revision = kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
    let asset_reference_deltas: Vec<AssetReferenceDelta> = owned_deltas
        .iter()
        .flat_map(|(_, changes)| changes.iter().cloned())
        .collect();
    let value = TombstoneResult {
        conversation: conversation_value(transaction, context.conversation_id)?,
        message: load_message(transaction, context.conversation_id, command.message_id)?,
        descendant_count: u32::try_from(descendants.len()).map_err(|error| {
            ConversationRepositoryError::Storage {
                reason: error.to_string(),
            }
        })?,
        asset_reference_deltas: asset_reference_deltas.clone(),
        forked_branch: forked_branch.clone(),
    };
    value
        .validate_for_policy(command.descendants)
        .map_err(ConversationRepositoryError::Invalid)?;
    let mut events = vec![kernel::StagedEvent {
        conversation_revision: revision,
        at: context.now,
        event: ConversationOutboxEvent::MessageTombstoned {
            conversation_id: context.conversation_id,
            branch_id: state.branch_id,
            message_id: command.message_id,
            descendants: command.descendants,
            affected_message_ids: descendants,
            affected_revision_ids,
            asset_reference_deltas,
            at: context.now,
        },
    }];
    if let Some(branch) = &forked_branch {
        events.push(kernel::StagedEvent {
            conversation_revision: revision,
            at: context.now,
            event: ConversationOutboxEvent::BranchForked {
                conversation_id: context.conversation_id,
                branch_id: branch.id,
                at: context.now,
            },
        });
    }
    if let Some(settings_revision) = settings_revision {
        events.push(kernel::StagedEvent {
            conversation_revision: revision,
            at: context.now,
            event: ConversationOutboxEvent::SettingsChanged {
                conversation_id: context.conversation_id,
                settings_revision,
                at: context.now,
            },
        });
    }
    Ok(kernel::Staged {
        value,
        result: OperationResultRef::Message(command.message_id),
        events,
    })
}

fn tombstone_replayed(
    transaction: &Transaction<'_>,
    command: &TombstoneMessage,
    operation: &lettuce_conversations::OperationRecord,
) -> Result<TombstoneResult, ConversationRepositoryError> {
    replayed_message(operation, command.message_id)?;
    let message = load_message(transaction, command.conversation_id, command.message_id)?;
    if message.visibility != lettuce_conversations::MessageVisibility::Tombstoned {
        return Err(ConversationRepositoryError::Conflict);
    }
    let mut forked_branch = None;
    let mut descendant_count = 0;
    for event in recorded_events(transaction, command.conversation_id, operation)? {
        match event {
            ConversationOutboxEvent::MessageTombstoned {
                affected_message_ids,
                ..
            } => {
                descendant_count = u32::try_from(affected_message_ids.len()).map_err(|error| {
                    ConversationRepositoryError::Storage {
                        reason: error.to_string(),
                    }
                })?;
            }
            ConversationOutboxEvent::BranchForked { branch_id, .. } => {
                forked_branch = Some(load_branch(
                    transaction,
                    command.conversation_id,
                    branch_id,
                )?);
            }
            _ => {}
        }
    }
    Ok(TombstoneResult {
        conversation: conversation_value(transaction, command.conversation_id)?,
        message,
        descendant_count,
        asset_reference_deltas: recorded_deltas(transaction, command.conversation_id, operation)?,
        forked_branch,
    })
}

/// Tombstones `command` and runs `also` in the same transaction before it
/// commits; a replay runs neither. With `guard_shared`, removing a message
/// another branch still shows is `Conflict`.
pub(crate) fn tombstone_with<F>(
    database: &Database,
    command: &TombstoneMessage,
    now: TimestampMillis,
    guard_shared: bool,
    also: F,
) -> Result<TombstoneMessageResult, ConversationRepositoryError>
where
    F: FnOnce(&Transaction<'_>, &kernel::MutationCtx) -> Result<(), ConversationRepositoryError>,
{
    lettuce_conversations::ConversationMutation::Tombstone(command.clone())
        .validate()
        .map_err(ConversationRepositoryError::Invalid)?;
    kernel::run_mutation(
        database,
        command.conversation_id,
        OperationKind::Tombstone,
        &command.operation,
        now,
        |transaction, context| {
            let staged = tombstone_staged(transaction, context, command, guard_shared)?;
            also(transaction, context)?;
            Ok(staged)
        },
        |transaction, operation| tombstone_replayed(transaction, command, operation),
    )
}

pub(crate) fn shown_parts(
    item: &lettuce_conversations::TimelineItem,
) -> (Vec<MessagePart>, TimestampMillis) {
    match (&item.active_revision, &item.active_candidate) {
        (Some(revision), _) => (revision.parts.clone(), revision.authored_at),
        (None, Some(candidate)) => (candidate.parts.clone(), candidate.created_at),
        (None, None) => (Vec::new(), item.message.created_at),
    }
}

/// Deletes one message another branch shows by forking a branch at its
/// parent that holds the selected branch's later messages, without it.
fn branch_around_message(
    transaction: &Transaction<'_>,
    context: &kernel::MutationCtx,
    command: &TombstoneMessage,
) -> Result<kernel::Staged<DeleteMessageOutcome>, ConversationRepositoryError> {
    let conversation = kernel::cas_conversation(
        transaction,
        context.conversation_id,
        command.expected_revision,
    )?;
    kernel::require_writable(&conversation)?;
    require_no_live_turn(transaction, context.conversation_id)?;
    let state = message_state(transaction, context.conversation_id, command.message_id)?;
    if state.visibility == "tombstoned" {
        return Err(ConversationRepositoryError::Conflict);
    }
    let parent_id = state
        .parent_message_id
        .ok_or(ConversationRepositoryError::Unsupported {
            reason: "branch around message: a required value is missing",
        })?;
    let parent = message_state(transaction, context.conversation_id, parent_id)?;
    let active_branch_id =
        conversation_value(transaction, context.conversation_id)?.active_branch_id;
    if !conversation_query::on_branch_timeline(
        transaction,
        context.conversation_id,
        active_branch_id,
        command.message_id,
    )? {
        return Err(ConversationRepositoryError::Conflict);
    }
    let ordinal = conversation_query::message_ordinal(
        transaction,
        context.conversation_id,
        command.message_id,
    )?;
    let later = conversation_query::timeline_items_after(
        transaction,
        context.conversation_id,
        active_branch_id,
        ordinal,
    )?;
    let branch_id = ConversationBranchId::new();
    transaction
        .execute(
            "INSERT INTO conversation_branches (conversation_id, id, parent_branch_id, fork_message_id, head_message_id, status, revision, created_at, updated_at, label, label_updated_at) VALUES (?1, ?2, ?3, ?4, NULL, 'active', 1, ?5, ?5, (SELECT title || ' (branch)' FROM conversations WHERE id = ?1), ?5)",
            params![
                context.conversation_id.to_string(),
                branch_id.to_string(),
                parent.branch_id.to_string(),
                parent_id.to_string(),
                context.now.get(),
            ],
        )
        .map_err(kernel::map_constraint)?;
    crate::memory::memory_branch_adapter::seed_branch_space_in(
        transaction,
        context.conversation_id,
        parent.branch_id,
        branch_id,
        parent_id,
        false,
    )?;
    let mut events = Vec::with_capacity(later.len() + 1);
    let mut previous = parent_id;
    let mut copies = Vec::with_capacity(later.len());
    for item in &later {
        let (parts, authored_at) = shown_parts(item);
        let message_id = MessageId::new();
        let revision_id = MessageRevisionId::new();
        let new_ordinal = allocate_timeline_ordinal(transaction, context.conversation_id)?;
        transaction
            .execute(
                "INSERT INTO conversation_messages (conversation_id, id, branch_id, parent_message_id, author_participant_id, role, timeline_ordinal, logical_time, effective_time, visibility, pinned, scene_edited, active_revision_id, active_candidate_id, revision, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, NULL, 1, ?14, ?15)",
                params![
                    context.conversation_id.to_string(),
                    message_id.to_string(),
                    branch_id.to_string(),
                    previous.to_string(),
                    item.message.author_participant_id.map(|id| id.to_string()),
                    kernel::message_role_name(item.message.role),
                    new_ordinal,
                    item.message.logical_time.get(),
                    item.message.effective_time.get(),
                    kernel::message_visibility_name(item.message.visibility),
                    i64::from(item.message.pinned),
                    i64::from(item.message.scene_edited),
                    revision_id.to_string(),
                    item.message.created_at.get(),
                    context.now.get().max(item.message.created_at.get()),
                ],
            )
            .map_err(kernel::map_constraint)?;
        transaction
            .execute(
                "INSERT INTO conversation_message_revisions (conversation_id, id, message_id, branch_id, sequence, parts_json, authored_at, source_turn_id, provider_replay_artifact_id, provider_replay_retention, supersedes_candidate_id) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, NULL, NULL, NULL, NULL)",
                params![
                    context.conversation_id.to_string(),
                    revision_id.to_string(),
                    message_id.to_string(),
                    branch_id.to_string(),
                    slice::encode(&parts)?,
                    authored_at.get(),
                ],
            )
            .map_err(kernel::map_constraint)?;
        for (part_ordinal, part) in parts.iter().enumerate() {
            let MessagePart::MediaAsset { asset_id, role } = part else {
                continue;
            };
            transaction
                .execute(
                    "INSERT INTO revision_media_refs (conversation_id, message_revision_id, part_ordinal, asset_id, media_role, state, created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'active', ?6)",
                    params![
                        context.conversation_id.to_string(),
                        revision_id.to_string(),
                        i64::try_from(part_ordinal)
                            .map_err(|error| ConversationRepositoryError::Storage {
                                reason: error.to_string(),
                            })?,
                        asset_id.to_string(),
                        conversation_creator::media_role_name(*role),
                        context.now.get(),
                    ],
                )
                .map_err(kernel::map_constraint)?;
        }
        copies.push((message_id, revision_id));
        previous = message_id;
    }
    if let Some((head, _)) = copies.last() {
        transaction
            .execute(
                "UPDATE conversation_branches SET head_message_id = ?1, updated_at = ?2 WHERE conversation_id = ?3 AND id = ?4",
                params![
                    head.to_string(),
                    context.now.get(),
                    context.conversation_id.to_string(),
                    branch_id.to_string(),
                ],
            )
            .map_err(kernel::map_constraint)?;
    }
    select_active_branch(transaction, context.conversation_id, branch_id)?;
    let revision = kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
    events.push(kernel::StagedEvent {
        conversation_revision: revision,
        at: context.now,
        event: ConversationOutboxEvent::BranchForked {
            conversation_id: context.conversation_id,
            branch_id,
            at: context.now,
        },
    });
    for (message_id, revision_id) in copies {
        events.push(kernel::StagedEvent {
            conversation_revision: revision,
            at: context.now,
            event: ConversationOutboxEvent::MessageCommitted {
                conversation_id: context.conversation_id,
                branch_id,
                message_id,
                revision_id: Some(revision_id),
                candidate_id: None,
                at: context.now,
            },
        });
    }
    let value = BranchResult {
        branch: load_branch(transaction, context.conversation_id, branch_id)?,
        conversation: conversation_value(transaction, context.conversation_id)?,
    };
    value
        .validate()
        .map_err(ConversationRepositoryError::Invalid)?;
    Ok(kernel::Staged {
        value: DeleteMessageOutcome::Branched(value),
        result: OperationResultRef::Branch(branch_id),
        events,
    })
}

fn delete_message_with(
    database: &Database,
    command: &TombstoneMessage,
    now: TimestampMillis,
) -> Result<lettuce_conversations::DeleteMessageResult, ConversationRepositoryError> {
    if command.descendants != DescendantPolicy::Preserve {
        return Err(ConversationRepositoryError::Invalid(
            lettuce_conversations::ValidationError::InvalidValue {
                field: "delete_message.descendants",
            },
        ));
    }
    lettuce_conversations::ConversationMutation::Tombstone(command.clone())
        .validate()
        .map_err(ConversationRepositoryError::Invalid)?;
    kernel::run_mutation(
        database,
        command.conversation_id,
        OperationKind::Tombstone,
        &command.operation,
        now,
        |transaction, context| {
            let active_branch_id =
                conversation_value(transaction, context.conversation_id)?.active_branch_id;
            if companion_message_locked(
                transaction,
                context.conversation_id,
                active_branch_id,
                command.message_id,
            )? {
                return Err(ConversationRepositoryError::Unsupported {
                    reason: lettuce_conversations::COMPANION_DELETE_ONLY_LAST,
                });
            }
            let shared = conversation_query::any_on_other_branches(
                transaction,
                context.conversation_id,
                active_branch_id,
                &[command.message_id],
            )?;
            if shared {
                return branch_around_message(transaction, context, command);
            }
            let staged = tombstone_staged(transaction, context, command, false)?;
            Ok(kernel::Staged {
                value: DeleteMessageOutcome::Tombstoned(staged.value),
                result: staged.result,
                events: staged.events,
            })
        },
        |transaction, operation| match operation.result {
            OperationResultRef::Message(_) => Ok(DeleteMessageOutcome::Tombstoned(
                tombstone_replayed(transaction, command, operation)?,
            )),
            OperationResultRef::Branch(branch_id) => {
                let branch = load_branch(transaction, command.conversation_id, branch_id)?;
                Ok(DeleteMessageOutcome::Branched(BranchResult {
                    branch,
                    conversation: conversation_value(transaction, command.conversation_id)?,
                }))
            }
            _ => Err(ConversationRepositoryError::Storage {
                reason: "delete message with: stored data failed a consistency check".to_owned(),
            }),
        },
    )
}

/// Records `operation` as a delete-after that removed nothing after
/// `anchor_id`; a replay answers the conversation as it stands.
pub(crate) fn record_empty_suffix(
    database: &Database,
    conversation_id: ConversationId,
    anchor_id: MessageId,
    expected_revision: lettuce_types::Revision,
    operation: &lettuce_conversations::OperationToken,
    now: TimestampMillis,
) -> Result<
    lettuce_conversations::MutationCommit<lettuce_conversations::Conversation>,
    ConversationRepositoryError,
> {
    kernel::run_mutation(
        database,
        conversation_id,
        OperationKind::Tombstone,
        operation,
        now,
        |transaction, context| {
            let conversation =
                kernel::cas_conversation(transaction, context.conversation_id, expected_revision)?;
            kernel::require_writable(&conversation)?;
            message_state(transaction, context.conversation_id, anchor_id)?;
            Ok(kernel::Staged {
                value: conversation_value(transaction, context.conversation_id)?,
                result: OperationResultRef::Message(anchor_id),
                events: Vec::new(),
            })
        },
        |transaction, record| {
            if record.result != OperationResultRef::Message(anchor_id) {
                return Err(ConversationRepositoryError::Conflict);
            }
            conversation_value(transaction, conversation_id)
        },
    )
}

impl ConversationRepository for Database {
    fn artifact_store(&self) -> &dyn lettuce_conversations::ConversationArtifactStore {
        self
    }

    fn begin_send(
        &self,
        command: &SendConversation,
        now: TimestampMillis,
    ) -> Result<SendConversationResult, ConversationRepositoryError> {
        begin_send_with_hook(self, command, now, |_, _, _| Ok(()))
    }

    fn begin_continue(
        &self,
        command: &ContinueConversation,
        now: TimestampMillis,
    ) -> Result<ContinueConversationResult, ConversationRepositoryError> {
        begin_continue_with_hook(self, command, now, |_, _| Ok(()))
    }

    fn append_message(
        &self,
        command: &lettuce_conversations::AppendMessage,
        now: TimestampMillis,
    ) -> Result<lettuce_conversations::AppendUserMessageResult, ConversationRepositoryError> {
        command
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        kernel::run_mutation(
            self,
            command.conversation_id,
            OperationKind::AppendMessage,
            &command.operation,
            now,
            |transaction, context| {
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    command.expected_revision,
                )?;
                kernel::require_writable(&conversation)?;
                let restored = kernel::restore_for_user_write(transaction, &conversation)?;
                require_active_branch(transaction, context.conversation_id, command.branch_id)?;
                require_no_live_turn(transaction, context.conversation_id)?;
                let parent_message_id =
                    branch_parent(transaction, context.conversation_id, command.branch_id)?;
                let (message_id, revision_id) = insert_authored_message(
                    transaction,
                    command.conversation_id,
                    command.branch_id,
                    &command.message,
                    parent_message_id,
                    context.now,
                )?;
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                let mut events = restored_events(restored, context, revision);
                events.push(kernel::StagedEvent {
                    conversation_revision: revision,
                    at: context.now,
                    event: ConversationOutboxEvent::MessageCommitted {
                        conversation_id: context.conversation_id,
                        branch_id: command.branch_id,
                        message_id,
                        revision_id: Some(revision_id),
                        candidate_id: None,
                        at: context.now,
                    },
                });
                Ok(kernel::Staged {
                    value: load_message(transaction, context.conversation_id, message_id)?,
                    result: OperationResultRef::Message(message_id),
                    events,
                })
            },
            |transaction, operation| match operation.result {
                OperationResultRef::Message(message_id) => {
                    load_message(transaction, command.conversation_id, message_id)
                }
                _ => Err(ConversationRepositoryError::Conflict),
            },
        )
    }

    fn begin_regenerate(
        &self,
        command: &RegenerateCandidate,
        now: TimestampMillis,
    ) -> Result<RegenerateCandidateResult, ConversationRepositoryError> {
        lettuce_conversations::ConversationMutation::Regenerate(command.clone())
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        let turn_key = turn_key(OperationKind::Regenerate, &command.operation)?;
        kernel::run_mutation(
            self,
            command.conversation_id,
            OperationKind::Regenerate,
            &command.operation,
            now,
            |transaction, context| {
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    command.expected_revision,
                )?;
                kernel::require_writable(&conversation)?;
                let restored = kernel::restore_for_user_write(transaction, &conversation)?;
                require_active_branch(transaction, context.conversation_id, command.branch_id)?;
                require_no_live_turn(transaction, context.conversation_id)?;
                cas_turn(
                    transaction,
                    context.conversation_id,
                    command.turn_id,
                    command.expected_turn_revision,
                )?;
                let owned_candidate: bool = transaction
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM conversation_message_candidates WHERE conversation_id = ?1 AND id = ?2 AND message_id = ?3 AND turn_id = ?4)",
                        params![
                            context.conversation_id.to_string(),
                            command.active_candidate_id.to_string(),
                            command.message_id.to_string(),
                            command.turn_id.to_string(),
                        ],
                        |row| row.get(0),
                    )
                    .map_err(slice::db)?;
                if !owned_candidate {
                    return Err(ConversationRepositoryError::Conflict);
                }
                require_speaker_shape(
                    transaction,
                    context.conversation_id,
                    command.forced_speaker,
                    command.swap_roles,
                )?;
                let aggregate =
                    slice::hydrate_conversation(transaction, context.conversation_id, || {})?;
                let (item, _) = transaction
                    .query_row(
                        MESSAGE_SELECT_SQL,
                        params![
                            context.conversation_id.to_string(),
                            command.message_id.to_string(),
                        ],
                        |row| {
                            conversation_query::message_row(transaction, row)
                                .map_err(|_| rusqlite::Error::InvalidQuery)
                        },
                    )
                    .optional()
                    .map_err(slice::db)?
                    .ok_or(ConversationRepositoryError::NotFound)?;
                let head = branch_head(transaction, context.conversation_id, command.branch_id)?;
                command
                    .validate_target_context(
                        &item.message,
                        aggregate.conversation.active_branch_id,
                        head,
                        &aggregate.conversation.participants,
                        aggregate.conversation.kind.is_group(),
                    )
                    .map_err(ConversationRepositoryError::Invalid)?;
                if let lettuce_conversations::MessageRenderSource::Revision(edit) =
                    item.message.active_render_source
                    && item
                        .active_revision
                        .as_ref()
                        .filter(|revision| revision.id == edit)
                        .and_then(|revision| revision.supersedes_candidate_id)
                        != Some(command.active_candidate_id)
                {
                    return Err(invalid("regenerate.active_candidate"));
                }
                let turn_id = GenerationTurnId::new();
                insert_turn(
                    transaction,
                    &TurnDraft {
                        conversation_id: context.conversation_id,
                        turn_id,
                        branch_id: command.branch_id,
                        operation: GenerationOperation::Regenerate,
                        input: GenerationInput::ExistingCandidate {
                            message_id: command.message_id,
                            candidate_id: command.active_candidate_id,
                        },
                        target: GenerationTarget::ExistingCandidate {
                            message_id: command.message_id,
                            prior_candidate_id: command.active_candidate_id,
                        },
                        idempotency_key: turn_key,
                        guidance: command.guidance.clone(),
                        model_override: command
                            .model_override
                            .as_ref()
                            .map(slice::encode)
                            .transpose()?,
                        forced_speaker: command.forced_speaker,
                        swap_roles: command.swap_roles,
                    },
                    context.now,
                )?;
                insert_first_attempt(transaction, context.conversation_id, turn_id)?;
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                let value = begin_generation(transaction, context.conversation_id, turn_id)?;
                Ok(kernel::Staged {
                    value,
                    result: OperationResultRef::Turn(turn_id),
                    events: restored_events(restored, context, revision),
                })
            },
            |transaction, operation| {
                begin_generation(
                    transaction,
                    command.conversation_id,
                    replayed_turn(operation)?,
                )
            },
        )
    }

    fn begin_retry(
        &self,
        command: &RetryGeneration,
        now: TimestampMillis,
    ) -> Result<RetryGenerationResult, ConversationRepositoryError> {
        let turn_key = turn_key(OperationKind::Retry, &command.operation)?;
        kernel::run_mutation(
            self,
            command.conversation_id,
            OperationKind::Retry,
            &command.operation,
            now,
            |transaction, context| {
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    command.expected_revision,
                )?;
                kernel::require_writable(&conversation)?;
                let restored = kernel::restore_for_user_write(transaction, &conversation)?;
                require_active_branch(transaction, context.conversation_id, command.branch_id)?;
                require_no_live_turn(transaction, context.conversation_id)?;
                cas_turn(
                    transaction,
                    context.conversation_id,
                    command.turn_id,
                    command.expected_turn_revision,
                )?;
                let source: (String, String, String, Option<String>, Option<String>) = transaction
                    .query_row(
                        "SELECT status, branch_id, target_kind, target_parent_message_id, target_message_id FROM conversation_turns WHERE conversation_id = ?1 AND id = ?2",
                        params![
                            context.conversation_id.to_string(),
                            command.turn_id.to_string(),
                        ],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                    )
                    .optional()
                    .map_err(slice::db)?
                    .ok_or(ConversationRepositoryError::NotFound)?;
                let (status, branch_id, target_kind, target_parent_message_id, target_message_id) =
                    source;
                if branch_id != command.branch_id.to_string()
                    || !matches!(status.as_str(), "failed" | "cancelled")
                {
                    return Err(ConversationRepositoryError::Conflict);
                }
                if target_kind == "new_assistant" {
                    let head =
                        branch_parent(transaction, context.conversation_id, command.branch_id)?
                            .map(|id| id.to_string());
                    if head != target_parent_message_id {
                        return Err(ConversationRepositoryError::Conflict);
                    }
                } else if let Some(target_message_id) = target_message_id {
                    let target = message_state(
                        transaction,
                        context.conversation_id,
                        slice::parse_id(target_message_id)?,
                    )?;
                    if target.visibility == "tombstoned" {
                        return Err(ConversationRepositoryError::Conflict);
                    }
                }
                let forced_speaker: Option<String> = transaction
                    .query_row(
                        "SELECT forced_speaker_participant_id FROM conversation_turns WHERE conversation_id = ?1 AND id = ?2",
                        params![
                            context.conversation_id.to_string(),
                            command.turn_id.to_string(),
                        ],
                        |row| row.get(0),
                    )
                    .map_err(slice::db)?;
                if let Some(forced) = forced_speaker {
                    require_effective_forced_speaker(
                        transaction,
                        context.conversation_id,
                        slice::parse_id(forced)?,
                    )?;
                }
                let turn_id = GenerationTurnId::new();
                transaction
                    .execute(
                        "INSERT INTO conversation_turns (conversation_id, id, branch_id, operation, input_kind, user_message_id, head_message_id, candidate_message_id, candidate_id, idempotency_key, correlation_id, status, target_kind, target_message_id, target_parent_message_id, target_prior_candidate_id, retry_of_turn_id, guidance, requested_model_override_json, forced_speaker_participant_id, swap_roles, revision, created_at, updated_at) SELECT conversation_id, ?3, branch_id, operation, input_kind, user_message_id, head_message_id, candidate_message_id, candidate_id, ?4, correlation_id, 'created', target_kind, target_message_id, target_parent_message_id, target_prior_candidate_id, id, guidance, requested_model_override_json, forced_speaker_participant_id, swap_roles, 1, ?5, ?5 FROM conversation_turns WHERE conversation_id = ?1 AND id = ?2",
                        params![
                            context.conversation_id.to_string(),
                            command.turn_id.to_string(),
                            turn_id.to_string(),
                            turn_key,
                            context.now.get(),
                        ],
                    )
                    .map_err(kernel::map_constraint)?;
                insert_first_attempt(transaction, context.conversation_id, turn_id)?;
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                let value = begin_generation(transaction, context.conversation_id, turn_id)?;
                Ok(kernel::Staged {
                    value,
                    result: OperationResultRef::Turn(turn_id),
                    events: restored_events(restored, context, revision),
                })
            },
            |transaction, operation| {
                begin_generation(
                    transaction,
                    command.conversation_id,
                    replayed_turn(operation)?,
                )
            },
        )
    }

    fn latest_checkpoint_sequence(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
    ) -> Result<Option<u64>, ConversationRepositoryError> {
        let connection =
            self.connection()
                .map_err(|error| ConversationRepositoryError::Storage {
                    reason: error.to_string(),
                })?;
        let sequence: Option<Option<i64>> = connection
            .query_row(
                "SELECT MAX(checkpoint.sequence) FROM generation_attempts AS attempt LEFT JOIN generation_checkpoints AS checkpoint ON checkpoint.conversation_id = attempt.conversation_id AND checkpoint.turn_id = attempt.turn_id AND checkpoint.attempt_id = attempt.id WHERE attempt.turn_id = ?1 AND attempt.id = ?2 GROUP BY attempt.conversation_id, attempt.turn_id, attempt.id",
                params![turn_id.to_string(), attempt_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(slice::db)?;
        sequence
            .ok_or(ConversationRepositoryError::NotFound)?
            .map(u64::try_from)
            .transpose()
            .map_err(|error| ConversationRepositoryError::Storage {
                reason: error.to_string(),
            })
    }

    fn append_event(
        &self,
        turn_id: GenerationTurnId,
        expected_turn_revision: Revision,
        operation: &OperationToken,
        event: GenerationCheckpointEnvelope,
        now: TimestampMillis,
    ) -> Result<lettuce_conversations::AppendCheckpointResult, ConversationRepositoryError> {
        if event.turn_id != turn_id {
            return Err(invalid("checkpoint.turn_id"));
        }
        event
            .event
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        let conversation_id = self.conversation_for_turn(turn_id)?;
        kernel::run_mutation(
            self,
            conversation_id,
            OperationKind::Checkpoint,
            operation,
            now,
            |transaction, context| {
                require_settleable_conversation(transaction, context.conversation_id)?;
                cas_turn(
                    transaction,
                    context.conversation_id,
                    turn_id,
                    expected_turn_revision,
                )?;
                let attempt: Option<(Option<String>, String)> = transaction
                    .query_row(
                        "SELECT job_id, status FROM generation_attempts WHERE conversation_id = ?1 AND turn_id = ?2 AND id = ?3",
                        params![
                            context.conversation_id.to_string(),
                            turn_id.to_string(),
                            event.attempt_id.to_string(),
                        ],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(slice::db)?;
                let (attempt_job_id, attempt_status) =
                    attempt.ok_or(ConversationRepositoryError::NotFound)?;
                if matches!(
                    attempt_status.as_str(),
                    "succeeded" | "failed" | "cancelled" | "interrupted"
                ) {
                    return Err(ConversationRepositoryError::Conflict);
                }
                if attempt_job_id != event.job_id.map(|id| id.to_string()) {
                    return Err(ConversationRepositoryError::Conflict);
                }
                let stage = match event.event {
                    GenerationCheckpointEvent::Stage { status } => {
                        if !is_appendable_stage(status) {
                            return Err(ConversationRepositoryError::Conflict);
                        }
                        Some(status)
                    }
                    _ => None,
                };
                let sequence = i64::try_from(event.sequence).map_err(|error| {
                    ConversationRepositoryError::Storage {
                        reason: error.to_string(),
                    }
                })?;
                if sequence < 1 {
                    return Err(invalid("checkpoint.sequence"));
                }
                transaction
                    .execute(
                        "INSERT INTO generation_checkpoints (conversation_id, turn_id, attempt_id, sequence, job_id, correlation_id, event_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        params![
                            context.conversation_id.to_string(),
                            turn_id.to_string(),
                            event.attempt_id.to_string(),
                            sequence,
                            event.job_id.map(|id| id.to_string()),
                            event.correlation_id.map(|id| id.to_string()),
                            slice::encode(&event.event)?,
                            context.now.get(),
                        ],
                    )
                    .map_err(kernel::map_constraint)?;
                if let Some(stage) = stage {
                    advance_attempt_stage(
                        transaction,
                        context.conversation_id,
                        turn_id,
                        event.attempt_id,
                        stage,
                        context.now,
                    )?;
                }
                advance_turn(
                    transaction,
                    context.conversation_id,
                    turn_id,
                    stage,
                    context.now,
                )?;
                let value = load_turn(transaction, context.conversation_id, turn_id)?;
                Ok(kernel::Staged {
                    value,
                    result: OperationResultRef::Turn(turn_id),
                    events: Vec::new(),
                })
            },
            |transaction, operation| {
                let replayed = replayed_turn(operation)?;
                if replayed != turn_id {
                    return Err(ConversationRepositoryError::Conflict);
                }
                load_turn(transaction, conversation_id, replayed)
            },
        )
    }

    fn attach_attempt_job(
        &self,
        command: &AttachAttemptJob,
        now: TimestampMillis,
    ) -> Result<AttachAttemptJobResult, ConversationRepositoryError> {
        command
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        kernel::run_mutation(
            self,
            command.conversation_id,
            OperationKind::AttachJob,
            &command.operation,
            now,
            |transaction, context| {
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    command.expected_revision,
                )?;
                require_settleable(conversation.lifecycle)?;
                cas_turn(
                    transaction,
                    context.conversation_id,
                    command.turn_id,
                    command.expected_turn_revision,
                )?;
                let attached = transaction
                    .execute(
                        "UPDATE generation_attempts SET job_id = ?4 WHERE conversation_id = ?1 AND turn_id = ?2 AND id = ?3 AND job_id IS NULL AND status IN ('created', 'preparing')",
                        params![
                            context.conversation_id.to_string(),
                            command.turn_id.to_string(),
                            command.attempt_id.to_string(),
                            command.job_id.to_string(),
                        ],
                    )
                    .map_err(map_attach_constraint)?;
                if attached == 0 {
                    let current: Option<(Option<String>, String)> = transaction
                        .query_row(
                            "SELECT job_id, status FROM generation_attempts WHERE conversation_id = ?1 AND turn_id = ?2 AND id = ?3",
                            params![
                                context.conversation_id.to_string(),
                                command.turn_id.to_string(),
                                command.attempt_id.to_string(),
                            ],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()
                        .map_err(slice::db)?;
                    return match current {
                        None => Err(ConversationRepositoryError::NotFound),
                        Some((Some(_), _)) => Err(ConversationRepositoryError::JobAlreadyAttached),
                        Some((None, _)) => Err(ConversationRepositoryError::Conflict),
                    };
                }
                kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                let value = load_attempt(
                    transaction,
                    context.conversation_id,
                    command.turn_id,
                    command.attempt_id,
                )?;
                Ok(kernel::Staged {
                    value,
                    result: OperationResultRef::Turn(command.turn_id),
                    events: Vec::new(),
                })
            },
            |transaction, operation| {
                let replayed = replayed_turn(operation)?;
                if replayed != command.turn_id {
                    return Err(ConversationRepositoryError::Conflict);
                }
                let attempt = load_attempt(
                    transaction,
                    command.conversation_id,
                    replayed,
                    command.attempt_id,
                )?;
                if attempt.job_id != Some(command.job_id) {
                    return Err(ConversationRepositoryError::Conflict);
                }
                Ok(attempt)
            },
        )
    }

    fn prepare_generation(
        &self,
        command: &PrepareGeneration,
        now: TimestampMillis,
    ) -> Result<lettuce_conversations::MutationCommit<GenerationTurn>, ConversationRepositoryError>
    {
        command
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        kernel::run_mutation(
            self,
            command.conversation_id,
            OperationKind::PrepareGeneration,
            &command.operation,
            now,
            |transaction, context| {
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    command.expected_revision,
                )?;
                require_settleable(conversation.lifecycle)?;
                cas_turn(
                    transaction,
                    context.conversation_id,
                    command.turn_id,
                    command.expected_turn_revision,
                )?;
                let attempt: Option<(Option<String>, String)> = transaction
                    .query_row(
                        "SELECT job_id, status FROM generation_attempts WHERE conversation_id = ?1 AND turn_id = ?2 AND id = ?3",
                        params![
                            context.conversation_id.to_string(),
                            command.turn_id.to_string(),
                            command.attempt_id.to_string(),
                        ],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(slice::db)?;
                if attempt != Some((Some(command.job_id.to_string()), "preparing".to_owned())) {
                    return Err(ConversationRepositoryError::Conflict);
                }
                let prior = load_turn(transaction, context.conversation_id, command.turn_id)?;
                if !matches!(
                    prior.status,
                    GenerationTurnStatus::Preparing | GenerationTurnStatus::SelectingSpeaker
                ) {
                    return Err(ConversationRepositoryError::Conflict);
                }
                if is_group(transaction, context.conversation_id)? {
                    if prior.selected_speaker.is_none()
                        && prior.forced_speaker.is_none()
                        && !matches!(prior.target, GenerationTarget::ExistingCandidate { .. })
                    {
                        return Err(ConversationRepositoryError::Conflict);
                    }
                    resolve_candidate_author(transaction, context.conversation_id, &prior)?;
                }
                verify_current_snapshot(transaction, &command.model.snapshot_ref)?;
                transaction
                    .execute(
                        "INSERT OR IGNORE INTO conversation_snapshot_refs (conversation_id, artifact_id) VALUES (?1, ?2)",
                        params![
                            context.conversation_id.to_string(),
                            command.model.snapshot_ref.artifact_id.to_string()
                        ],
                    )
                    .map_err(slice::db)?;
                let recorded = prior.resolved_model.is_some();
                let unchanged = prior.resolved_model.as_ref() == Some(&command.model)
                    && prior.prompt == command.attributions.prompt
                    && prior.lorebooks == command.attributions.lorebooks
                    && prior.memory == command.attributions.memory;
                if !(recorded && unchanged) {
                    let model = slice::encode(&command.model)?;
                    let prompt_id = command
                        .attributions
                        .prompt
                        .as_ref()
                        .map(|prompt| prompt.document_id.to_string());
                    let prompt_name = command
                        .attributions
                        .prompt
                        .as_ref()
                        .map(|prompt| prompt.name.as_str());
                    let prompt_revision = command
                        .attributions
                        .prompt
                        .as_ref()
                        .map(|prompt| i64::try_from(prompt.revision.get()))
                        .transpose()
                        .map_err(|error| ConversationRepositoryError::Storage {
                            reason: error.to_string(),
                        })?;
                    let prompt_entries = command
                        .attributions
                        .prompt
                        .as_ref()
                        .map(|prompt| slice::encode(&prompt.selected_entry_ids))
                        .transpose()?;
                    let memory_revision = command
                        .attributions
                        .memory
                        .as_ref()
                        .map(|memory| memory.revision_id.to_string());
                    let sql = if recorded {
                        "UPDATE conversation_turns SET resolved_model_json = ?3, prompt_document_id = ?4, prompt_revision = ?5, prompt_entry_ids_json = ?6, memory_revision_id = ?7, prompt_name = ?8 WHERE conversation_id = ?1 AND id = ?2 AND resolved_model_json IS NOT NULL"
                    } else {
                        "UPDATE conversation_turns SET resolved_model_json = ?3, prompt_document_id = ?4, prompt_revision = ?5, prompt_entry_ids_json = ?6, memory_revision_id = ?7, prompt_name = ?8 WHERE conversation_id = ?1 AND id = ?2 AND resolved_model_json IS NULL AND prompt_document_id IS NULL AND prompt_revision IS NULL AND prompt_entry_ids_json IS NULL AND memory_revision_id IS NULL AND NOT EXISTS (SELECT 1 FROM turn_lorebooks WHERE conversation_id = ?1 AND turn_id = ?2)"
                    };
                    let changed = transaction
                        .execute(
                            sql,
                            params![
                                context.conversation_id.to_string(),
                                command.turn_id.to_string(),
                                model,
                                prompt_id,
                                prompt_revision,
                                prompt_entries,
                                memory_revision,
                                prompt_name,
                            ],
                        )
                        .map_err(kernel::map_constraint)?;
                    if changed != 1 {
                        return Err(ConversationRepositoryError::Conflict);
                    }
                    if recorded {
                        transaction
                            .execute(
                                "DELETE FROM turn_lorebooks WHERE conversation_id = ?1 AND turn_id = ?2",
                                params![
                                    context.conversation_id.to_string(),
                                    command.turn_id.to_string()
                                ],
                            )
                            .map_err(slice::db)?;
                    }
                    for (ordinal, lorebook) in command.attributions.lorebooks.iter().enumerate() {
                        transaction
                            .execute(
                                "INSERT INTO turn_lorebooks (conversation_id, turn_id, lorebook_id, revision, ordinal, activated_entry_ids_json, lorebook_name) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                                params![
                                    context.conversation_id.to_string(),
                                    command.turn_id.to_string(),
                                    lorebook.lorebook_id.to_string(),
                                    i64::try_from(lorebook.revision.get())
                                        .map_err(|error| ConversationRepositoryError::Storage {
                                            reason: error.to_string(),
                                        })?,
                                    i64::try_from(ordinal)
                                        .map_err(|error| ConversationRepositoryError::Storage {
                                            reason: error.to_string(),
                                        })?,
                                    slice::encode(&lorebook.activated_entry_ids)?,
                                    lorebook.name,
                                ],
                            )
                            .map_err(kernel::map_constraint)?;
                    }
                }
                advance_attempt_stage(
                    transaction,
                    context.conversation_id,
                    command.turn_id,
                    command.attempt_id,
                    GenerationTurnStatus::ContextPrepared,
                    context.now,
                )?;
                advance_turn(
                    transaction,
                    context.conversation_id,
                    command.turn_id,
                    Some(GenerationTurnStatus::ContextPrepared),
                    context.now,
                )?;
                kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                let value = load_turn(transaction, context.conversation_id, command.turn_id)?;
                Ok(kernel::Staged {
                    value,
                    result: OperationResultRef::Turn(command.turn_id),
                    events: Vec::new(),
                })
            },
            |transaction, operation| {
                let replayed = replayed_turn(operation)?;
                if replayed != command.turn_id {
                    return Err(ConversationRepositoryError::Conflict);
                }
                let turn = load_turn(transaction, command.conversation_id, replayed)?;
                let attempt = turn
                    .attempts
                    .iter()
                    .find(|attempt| attempt.id == command.attempt_id);
                if attempt.is_none_or(|attempt| attempt.job_id != Some(command.job_id))
                    || turn.resolved_model.as_ref() != Some(&command.model)
                    || turn.prompt != command.attributions.prompt
                    || turn.lorebooks != command.attributions.lorebooks
                    || turn.memory != command.attributions.memory
                {
                    return Err(ConversationRepositoryError::Conflict);
                }
                Ok(turn)
            },
        )
    }

    fn finalize_generation(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        expected_conversation_revision: Revision,
        expected_turn_revision: Revision,
        operation: &OperationToken,
        draft: FinalizationDraft,
        usage_event_id: UsageEventId,
        now: TimestampMillis,
    ) -> Result<GenerationFinalizationResult, ConversationRepositoryError> {
        self.finalize_generation_with_hook(
            turn_id,
            attempt_id,
            expected_conversation_revision,
            expected_turn_revision,
            operation,
            draft,
            usage_event_id,
            now,
            |_, _, _| Ok(()),
        )
    }

    fn fail_generation(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        expected_conversation_revision: Revision,
        expected_turn_revision: Revision,
        operation: &OperationToken,
        failure: GenerationFailureCode,
        usage_event_id: UsageEventId,
        now: TimestampMillis,
    ) -> Result<GenerationFailureResult, ConversationRepositoryError> {
        let conversation_id = self.conversation_for_turn(turn_id)?;
        kernel::run_mutation(
            self,
            conversation_id,
            OperationKind::Fail,
            operation,
            now,
            |transaction, context| {
                let turn = settle_preamble(
                    transaction,
                    context,
                    turn_id,
                    attempt_id,
                    expected_conversation_revision,
                    expected_turn_revision,
                )?;
                require_transition(turn.status, GenerationTurnStatus::Failed)?;
                settle_attempt_terminal(
                    transaction,
                    context.conversation_id,
                    turn_id,
                    attempt_id,
                    AttemptSettlement {
                        outcome: GenerationAttemptStatus::Failed,
                        failure: Some(failure),
                        usage_event_id,
                    },
                    context.now,
                )?;
                fail_turn(
                    transaction,
                    context.conversation_id,
                    turn_id,
                    failure,
                    context.now,
                )?;
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                let settled = load_turn(transaction, context.conversation_id, turn_id)?;
                let events = vec![kernel::StagedEvent {
                    conversation_revision: revision,
                    at: context.now,
                    event: ConversationOutboxEvent::TurnFailed {
                        conversation_id: context.conversation_id,
                        branch_id: settled.branch_id,
                        turn_id,
                        attempt_id,
                        usage_event_id,
                        used_memory_revision_ids: memory_revision_ids(&settled),
                        at: context.now,
                    },
                }];
                Ok(kernel::Staged {
                    value: GenerationFailure {
                        turn: settled,
                        failure,
                        usage_event_id,
                    },
                    result: OperationResultRef::Turn(turn_id),
                    events,
                })
            },
            |transaction, operation| {
                let turn = replayed_settlement(transaction, conversation_id, operation, turn_id)?;
                if turn.failure != Some(failure) {
                    return Err(ConversationRepositoryError::Conflict);
                }
                Ok(GenerationFailure {
                    turn,
                    failure,
                    usage_event_id,
                })
            },
        )
    }

    fn interrupt_generation(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        expected_conversation_revision: Revision,
        expected_turn_revision: Revision,
        operation: &OperationToken,
        usage_event_id: UsageEventId,
        now: TimestampMillis,
    ) -> Result<GenerationInterruptionResult, ConversationRepositoryError> {
        let conversation_id = self.conversation_for_turn(turn_id)?;
        kernel::run_mutation(
            self,
            conversation_id,
            OperationKind::Interrupt,
            operation,
            now,
            |transaction, context| {
                let turn = settle_preamble(
                    transaction,
                    context,
                    turn_id,
                    attempt_id,
                    expected_conversation_revision,
                    expected_turn_revision,
                )?;
                require_transition(turn.status, GenerationTurnStatus::Interrupted)?;
                settle_attempt_terminal(
                    transaction,
                    context.conversation_id,
                    turn_id,
                    attempt_id,
                    AttemptSettlement {
                        outcome: GenerationAttemptStatus::Interrupted,
                        failure: None,
                        usage_event_id,
                    },
                    context.now,
                )?;
                advance_turn(
                    transaction,
                    context.conversation_id,
                    turn_id,
                    Some(GenerationTurnStatus::Interrupted),
                    context.now,
                )?;
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                let settled = load_turn(transaction, context.conversation_id, turn_id)?;
                Ok(kernel::Staged {
                    value: settled.clone(),
                    result: OperationResultRef::Turn(turn_id),
                    events: vec![kernel::StagedEvent {
                        conversation_revision: revision,
                        at: context.now,
                        event: ConversationOutboxEvent::TurnInterrupted {
                            conversation_id: context.conversation_id,
                            branch_id: settled.branch_id,
                            turn_id,
                            attempt_id,
                            usage_event_id,
                            used_memory_revision_ids: memory_revision_ids(&settled),
                            at: context.now,
                        },
                    }],
                })
            },
            |transaction, operation| {
                let turn = replayed_settlement(transaction, conversation_id, operation, turn_id)?;
                let recorded = recorded_events(transaction, conversation_id, operation)?;
                if !matches!(
                    recorded.as_slice(),
                    [ConversationOutboxEvent::TurnInterrupted {
                        conversation_id: event_conversation_id,
                        branch_id,
                        turn_id: event_turn_id,
                        attempt_id: event_attempt_id,
                        usage_event_id: event_usage_event_id,
                        ..
                    }] if *event_conversation_id == conversation_id
                        && *branch_id == turn.branch_id
                        && *event_turn_id == turn_id
                        && *event_attempt_id == attempt_id
                        && *event_usage_event_id == usage_event_id
                ) {
                    return Err(ConversationRepositoryError::Conflict);
                }
                Ok(turn)
            },
        )
    }

    /// Cancellation is two mutations under one operation kind. The request and
    /// the settlement carry different tokens by contract, so the operations
    /// `UNIQUE (conversation, kind, key)` still separates them.
    fn request_cancellation(
        &self,
        command: &CancelGeneration,
        now: TimestampMillis,
    ) -> Result<RequestCancellationResult, ConversationRepositoryError> {
        command
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        kernel::run_mutation(
            self,
            command.conversation_id,
            OperationKind::Cancel,
            &command.operation,
            now,
            |transaction, context| {
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    command.expected_revision,
                )?;
                require_settleable(conversation.lifecycle)?;
                cas_turn(
                    transaction,
                    context.conversation_id,
                    command.turn_id,
                    command.expected_turn_revision,
                )?;
                let turn = load_turn(transaction, context.conversation_id, command.turn_id)?;
                require_transition(turn.status, GenerationTurnStatus::CancellationRequested)?;
                require_live_attempt(
                    transaction,
                    context.conversation_id,
                    command.turn_id,
                    command.attempt_id,
                )?;
                advance_turn(
                    transaction,
                    context.conversation_id,
                    command.turn_id,
                    Some(GenerationTurnStatus::CancellationRequested),
                    context.now,
                )?;
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                let events = vec![kernel::StagedEvent {
                    conversation_revision: revision,
                    at: context.now,
                    event: ConversationOutboxEvent::TurnCancellationRequested {
                        conversation_id: context.conversation_id,
                        branch_id: turn.branch_id,
                        turn_id: command.turn_id,
                        attempt_id: command.attempt_id,
                        at: context.now,
                    },
                }];
                Ok(kernel::Staged {
                    value: load_turn(transaction, context.conversation_id, command.turn_id)?,
                    result: OperationResultRef::Turn(command.turn_id),
                    events,
                })
            },
            |transaction, operation| {
                let turn = replayed_settlement(
                    transaction,
                    command.conversation_id,
                    operation,
                    command.turn_id,
                )?;
                if !matches!(
                    turn.status,
                    GenerationTurnStatus::CancellationRequested | GenerationTurnStatus::Cancelled
                ) {
                    return Err(ConversationRepositoryError::Conflict);
                }
                Ok(turn)
            },
        )
    }

    /// Only `cancellation_requested` and `created` settle here. Migration 0008
    /// also permits finalizing, interrupted and recovering to reach cancelled,
    /// but those edges are reserved: interrupted and recovering settle through
    /// fail or recover, and finalizing's cancel arrives with a later slice.
    fn settle_cancellation(
        &self,
        command: &SettleCancellation,
        now: TimestampMillis,
    ) -> Result<SettleCancellationResult, ConversationRepositoryError> {
        command
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        kernel::run_mutation(
            self,
            command.conversation_id,
            OperationKind::Cancel,
            &command.operation,
            now,
            |transaction, context| {
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    command.expected_revision,
                )?;
                require_settleable(conversation.lifecycle)?;
                cas_turn(
                    transaction,
                    context.conversation_id,
                    command.turn_id,
                    command.expected_turn_revision,
                )?;
                let turn = load_turn(transaction, context.conversation_id, command.turn_id)?;
                if !matches!(
                    turn.status,
                    GenerationTurnStatus::CancellationRequested | GenerationTurnStatus::Created
                ) {
                    return Err(ConversationRepositoryError::Conflict);
                }
                require_live_attempt(
                    transaction,
                    context.conversation_id,
                    command.turn_id,
                    command.attempt_id,
                )?;
                require_no_other_live_attempt(
                    transaction,
                    context.conversation_id,
                    command.turn_id,
                    command.attempt_id,
                )?;
                settle_attempt_terminal(
                    transaction,
                    context.conversation_id,
                    command.turn_id,
                    command.attempt_id,
                    AttemptSettlement {
                        outcome: GenerationAttemptStatus::Cancelled,
                        failure: None,
                        usage_event_id: command.usage_event_id,
                    },
                    context.now,
                )?;
                advance_turn(
                    transaction,
                    context.conversation_id,
                    command.turn_id,
                    Some(GenerationTurnStatus::Cancelled),
                    context.now,
                )?;
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                let settled = load_turn(transaction, context.conversation_id, command.turn_id)?;
                let events = vec![kernel::StagedEvent {
                    conversation_revision: revision,
                    at: context.now,
                    event: ConversationOutboxEvent::TurnCancelled {
                        conversation_id: context.conversation_id,
                        branch_id: settled.branch_id,
                        turn_id: command.turn_id,
                        attempt_id: command.attempt_id,
                        usage_event_id: command.usage_event_id,
                        used_memory_revision_ids: memory_revision_ids(&settled),
                        at: context.now,
                    },
                }];
                Ok(kernel::Staged {
                    value: GenerationCancellation {
                        turn: settled,
                        attempt_id: command.attempt_id,
                        usage_event_id: command.usage_event_id,
                    },
                    result: OperationResultRef::Turn(command.turn_id),
                    events,
                })
            },
            |transaction, operation| {
                let turn = replayed_settlement(
                    transaction,
                    command.conversation_id,
                    operation,
                    command.turn_id,
                )?;
                if turn.status != GenerationTurnStatus::Cancelled {
                    return Err(ConversationRepositoryError::Conflict);
                }
                let settled = turn
                    .attempts
                    .iter()
                    .find(|attempt| attempt.id == command.attempt_id)
                    .ok_or(ConversationRepositoryError::Conflict)?;
                if settled.status != GenerationAttemptStatus::Cancelled
                    || settled.usage_event_id != Some(command.usage_event_id)
                {
                    return Err(ConversationRepositoryError::Conflict);
                }
                Ok(GenerationCancellation {
                    turn,
                    attempt_id: command.attempt_id,
                    usage_event_id: command.usage_event_id,
                })
            },
        )
    }

    fn recover_generation(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        expected_conversation_revision: Revision,
        expected_turn_revision: Revision,
        operation: &OperationToken,
        now: TimestampMillis,
    ) -> Result<GenerationRecoveryResult, ConversationRepositoryError> {
        let conversation_id = self.conversation_for_turn(turn_id)?;
        kernel::run_mutation(
            self,
            conversation_id,
            OperationKind::Recover,
            operation,
            now,
            |transaction, context| {
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    expected_conversation_revision,
                )?;
                require_settleable(conversation.lifecycle)?;
                cas_turn(
                    transaction,
                    context.conversation_id,
                    turn_id,
                    expected_turn_revision,
                )?;
                let interrupted = load_turn(transaction, context.conversation_id, turn_id)?;
                if interrupted.status != GenerationTurnStatus::Interrupted {
                    return Err(ConversationRepositoryError::Conflict);
                }
                let previous = interrupted.attempts.last().cloned().ok_or_else(|| {
                    ConversationRepositoryError::Storage {
                        reason: "recover generation: a required value is missing".to_owned(),
                    }
                })?;
                if previous.id != attempt_id
                    || previous.status != GenerationAttemptStatus::Interrupted
                {
                    return Err(ConversationRepositoryError::Conflict);
                }
                let ordinal = previous.ordinal.checked_add(1).ok_or_else(|| {
                    ConversationRepositoryError::Storage {
                        reason: "recover generation: a required value is missing".to_owned(),
                    }
                })?;
                insert_attempt(
                    transaction,
                    context.conversation_id,
                    turn_id,
                    ordinal,
                    Some(previous.id),
                )?;
                advance_turn(
                    transaction,
                    context.conversation_id,
                    turn_id,
                    Some(GenerationTurnStatus::Recovering),
                    context.now,
                )?;
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                let value = recovery_value(transaction, context.conversation_id, turn_id)?;
                value
                    .validate_against(&previous, &interrupted)
                    .map_err(ConversationRepositoryError::Invalid)?;
                let child_attempt_id = value.attempt.id;
                Ok(kernel::Staged {
                    value,
                    result: OperationResultRef::Turn(turn_id),
                    events: vec![kernel::StagedEvent {
                        conversation_revision: revision,
                        at: context.now,
                        event: ConversationOutboxEvent::TurnRecovering {
                            conversation_id: context.conversation_id,
                            branch_id: interrupted.branch_id,
                            turn_id,
                            previous_attempt_id: previous.id,
                            attempt_id: child_attempt_id,
                            at: context.now,
                        },
                    }],
                })
            },
            |transaction, operation| {
                let replayed = replayed_turn(operation)?;
                if replayed != turn_id {
                    return Err(ConversationRepositoryError::Conflict);
                }
                let turn = load_turn(transaction, conversation_id, turn_id)?;
                let recorded = recorded_events(transaction, conversation_id, operation)?;
                let event_attempt_id = match recorded.as_slice() {
                    [
                        ConversationOutboxEvent::TurnRecovering {
                            conversation_id: event_conversation_id,
                            branch_id,
                            turn_id: event_turn_id,
                            previous_attempt_id: event_previous_attempt_id,
                            attempt_id: event_attempt_id,
                            ..
                        },
                    ] if *event_conversation_id == conversation_id
                        && *branch_id == turn.branch_id
                        && *event_turn_id == turn_id
                        && *event_previous_attempt_id == attempt_id =>
                    {
                        *event_attempt_id
                    }
                    _ => return Err(ConversationRepositoryError::Conflict),
                };
                let attempt =
                    load_attempt(transaction, conversation_id, turn_id, event_attempt_id)?;
                Ok(GenerationRecovery { turn, attempt })
            },
        )
    }

    fn resolve_group_speaker(
        &self,
        command: &ResolveGroupSpeaker,
        now: TimestampMillis,
    ) -> Result<ResolveGroupSpeakerResult, ConversationRepositoryError> {
        command
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        kernel::run_mutation(
            self,
            command.conversation_id,
            OperationKind::ResolveSpeaker,
            &command.operation,
            now,
            |transaction, context| {
                require_settleable_conversation(transaction, context.conversation_id)?;
                if !is_group(transaction, context.conversation_id)? {
                    return Err(ConversationRepositoryError::Conflict);
                }
                cas_turn(
                    transaction,
                    context.conversation_id,
                    command.turn_id,
                    command.expected_turn_revision,
                )?;
                let turn = load_turn(transaction, context.conversation_id, command.turn_id)?;
                if turn.status != GenerationTurnStatus::SelectingSpeaker
                    || turn.selected_speaker.is_some()
                {
                    return Err(ConversationRepositoryError::Conflict);
                }
                validate_resolved_speaker(
                    transaction,
                    context.conversation_id,
                    &turn,
                    &command.selected_speaker,
                )?;
                let details = encode_speaker_details(&command.selected_speaker)?;
                let expected_revision = slice::sql_revision(command.expected_turn_revision)?;
                let changed = transaction
                    .execute(
                        "UPDATE conversation_turns SET selected_speaker_participant_id = ?3, selected_speaker_details_json = ?4, revision = revision + 1, updated_at = ?5 WHERE conversation_id = ?1 AND id = ?2 AND revision = ?6 AND status = 'selecting_speaker' AND selected_speaker_participant_id IS NULL AND selected_speaker_details_json IS NULL",
                        params![
                            context.conversation_id.to_string(),
                            command.turn_id.to_string(),
                            command.selected_speaker.participant_id.to_string(),
                            details,
                            context.now.get(),
                            expected_revision,
                        ],
                    )
                    .map_err(kernel::map_constraint)?;
                if changed == 0 {
                    return Err(ConversationRepositoryError::Conflict);
                }
                let value = load_turn(transaction, context.conversation_id, command.turn_id)?;
                Ok(kernel::Staged {
                    value,
                    result: OperationResultRef::Turn(command.turn_id),
                    events: Vec::new(),
                })
            },
            |transaction, operation| {
                let replayed = replayed_turn(operation)?;
                if replayed != command.turn_id {
                    return Err(ConversationRepositoryError::Conflict);
                }
                let turn = load_turn(transaction, command.conversation_id, command.turn_id)?;
                if turn.selected_speaker.as_ref() != Some(&command.selected_speaker) {
                    return Err(ConversationRepositoryError::Conflict);
                }
                Ok(turn)
            },
        )
    }

    fn choose_candidate(
        &self,
        command: &ChooseCandidate,
        now: TimestampMillis,
    ) -> Result<ChooseCandidateResult, ConversationRepositoryError> {
        choose_candidate_with_hook(self, command, now, |_, _| Ok(()))
    }

    fn fork_branch(
        &self,
        command: &ForkBranch,
        now: TimestampMillis,
    ) -> Result<ForkBranchResult, ConversationRepositoryError> {
        lettuce_conversations::ConversationMutation::Fork(command.clone())
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        kernel::run_mutation(
            self,
            command.conversation_id,
            OperationKind::Fork,
            &command.operation,
            now,
            |transaction, context| {
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    command.expected_revision,
                )?;
                kernel::require_writable(&conversation)?;
                require_no_live_turn(transaction, context.conversation_id)?;
                let source = load_branch(
                    transaction,
                    context.conversation_id,
                    command.source_branch_id,
                )?;
                if source.status != lettuce_conversations::BranchStatus::Active {
                    return Err(ConversationRepositoryError::Conflict);
                }
                let (fork_message_id, parent_branch_id) = match command.at_message_id {
                    Some(message_id) => {
                        let state =
                            message_state(transaction, context.conversation_id, message_id)?;
                        if state.branch_id != command.source_branch_id {
                            let owner =
                                load_branch(transaction, context.conversation_id, state.branch_id)?;
                            if owner.status != lettuce_conversations::BranchStatus::Tombstoned
                                || !conversation_query::on_branch_timeline(
                                    transaction,
                                    context.conversation_id,
                                    command.source_branch_id,
                                    message_id,
                                )?
                            {
                                return Err(ConversationRepositoryError::Conflict);
                            }
                        }
                        (message_id, state.branch_id)
                    }
                    None => (
                        source
                            .head_message_id
                            .ok_or(ConversationRepositoryError::Conflict)?,
                        command.source_branch_id,
                    ),
                };
                let branch_id = ConversationBranchId::new();
                transaction
                    .execute(
                        "INSERT INTO conversation_branches (conversation_id, id, parent_branch_id, fork_message_id, head_message_id, status, revision, created_at, updated_at, label, label_updated_at) VALUES (?1, ?2, ?3, ?4, NULL, 'active', 1, ?5, ?5, (SELECT title || ' (branch)' FROM conversations WHERE id = ?1), ?5)",
                        params![
                            context.conversation_id.to_string(),
                            branch_id.to_string(),
                            parent_branch_id.to_string(),
                            fork_message_id.to_string(),
                            context.now.get(),
                        ],
                    )
                    .map_err(kernel::map_constraint)?;
                crate::memory::memory_branch_adapter::seed_branch_space_in(
                    transaction,
                    context.conversation_id,
                    command.source_branch_id,
                    branch_id,
                    fork_message_id,
                    false,
                )?;
                if parent_branch_id != command.source_branch_id {
                    crate::memory::memory_branch_adapter::pin_seeded_summary_in(
                        transaction,
                        context.conversation_id,
                        branch_id,
                    )?;
                }
                select_active_branch(transaction, context.conversation_id, branch_id)?;
                // The companion emotion follows the active branch tail at read time
                // (companion_message_effects), so a fork needs no state re-pointing.
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                let value = BranchResult {
                    branch: load_branch(transaction, context.conversation_id, branch_id)?,
                    conversation: conversation_value(transaction, context.conversation_id)?,
                };
                value
                    .validate()
                    .map_err(ConversationRepositoryError::Invalid)?;
                Ok(kernel::Staged {
                    value,
                    result: OperationResultRef::Branch(branch_id),
                    events: vec![kernel::StagedEvent {
                        conversation_revision: revision,
                        at: context.now,
                        event: ConversationOutboxEvent::BranchForked {
                            conversation_id: context.conversation_id,
                            branch_id,
                            at: context.now,
                        },
                    }],
                })
            },
            |transaction, operation| {
                let OperationResultRef::Branch(branch_id) = operation.result else {
                    return Err(ConversationRepositoryError::Storage {
                        reason: "fork branch: stored data failed a consistency check".to_owned(),
                    });
                };
                let branch = load_branch(transaction, command.conversation_id, branch_id)?;
                if branch.parent_branch_id != Some(command.source_branch_id) {
                    return Err(ConversationRepositoryError::Conflict);
                }
                Ok(BranchResult {
                    branch,
                    conversation: conversation_value(transaction, command.conversation_id)?,
                })
            },
        )
    }

    fn rename_branch(
        &self,
        command: &lettuce_conversations::RenameBranch,
        now: TimestampMillis,
    ) -> Result<lettuce_conversations::MutationCommit<BranchResult>, ConversationRepositoryError>
    {
        command
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        kernel::run_mutation(
            self,
            command.conversation_id,
            OperationKind::RenameBranch,
            &command.operation,
            now,
            |transaction, context| {
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    command.expected_revision,
                )?;
                kernel::require_writable(&conversation)?;
                let branch = load_branch(transaction, context.conversation_id, command.branch_id)?;
                if branch.status == lettuce_conversations::BranchStatus::Tombstoned {
                    return Err(ConversationRepositoryError::Conflict);
                }
                let label = command.label.trim();
                let event = if branch.parent_branch_id.is_none() {
                    let rename = RenameConversation {
                        conversation_id: command.conversation_id,
                        expected_revision: command.expected_revision,
                        operation: command.operation.clone(),
                        title: label.to_owned(),
                    };
                    rename
                        .validate()
                        .map_err(ConversationRepositoryError::Invalid)?;
                    transaction
                        .execute(
                            "UPDATE conversations SET title = ?2 WHERE id = ?1",
                            params![context.conversation_id.to_string(), label],
                        )
                        .map_err(kernel::map_constraint)?;
                    ConversationOutboxEvent::TitleChanged {
                        conversation_id: context.conversation_id,
                        title: label.to_owned(),
                        at: context.now,
                    }
                } else {
                    let label = if label.is_empty() {
                        crate::conversation::conversation_history_writer::default_branch_label_in(
                            transaction,
                            context.conversation_id,
                        )?
                    } else {
                        label.to_owned()
                    };
                    transaction.execute(
                        "UPDATE conversation_branches SET label = ?3, label_updated_at = ?4, updated_at = max(updated_at, ?4), revision = revision + 1 WHERE conversation_id = ?1 AND id = ?2",
                        params![context.conversation_id.to_string(), command.branch_id.to_string(), label, context.now.get()],
                    ).map_err(kernel::map_constraint)?;
                    ConversationOutboxEvent::BranchLabelChanged {
                        conversation_id: context.conversation_id,
                        branch_id: command.branch_id,
                        label,
                        at: context.now,
                    }
                };
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                Ok(kernel::Staged {
                    value: BranchResult {
                        branch: load_branch(
                            transaction,
                            context.conversation_id,
                            command.branch_id,
                        )?,
                        conversation: conversation_value(transaction, context.conversation_id)?,
                    },
                    result: OperationResultRef::Branch(command.branch_id),
                    events: vec![kernel::StagedEvent {
                        conversation_revision: revision,
                        at: context.now,
                        event,
                    }],
                })
            },
            |transaction, operation| {
                if operation.result != OperationResultRef::Branch(command.branch_id) {
                    return Err(ConversationRepositoryError::Conflict);
                }
                Ok(BranchResult {
                    branch: load_branch(transaction, command.conversation_id, command.branch_id)?,
                    conversation: conversation_value(transaction, command.conversation_id)?,
                })
            },
        )
    }

    fn delete_branch(
        &self,
        command: &lettuce_conversations::DeleteBranch,
        now: TimestampMillis,
    ) -> Result<lettuce_conversations::MutationCommit<BranchResult>, ConversationRepositoryError>
    {
        command
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        kernel::run_mutation(
            self,
            command.conversation_id,
            OperationKind::DeleteBranch,
            &command.operation,
            now,
            |transaction, context| {
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    command.expected_revision,
                )?;
                kernel::require_writable(&conversation)?;
                let branch = load_branch(transaction, context.conversation_id, command.branch_id)?;
                let current = conversation_value(transaction, context.conversation_id)?;
                if branch.parent_branch_id.is_none()
                    || current.active_branch_id == command.branch_id
                {
                    return Err(ConversationRepositoryError::Dependency);
                }
                if branch.status == lettuce_conversations::BranchStatus::Tombstoned {
                    return Err(ConversationRepositoryError::Conflict);
                }
                let busy: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM conversation_turns WHERE conversation_id = ?1 AND branch_id = ?2 AND status NOT IN ('succeeded','failed','cancelled','interrupted'))",
                    params![context.conversation_id.to_string(),command.branch_id.to_string()], |row| row.get(0),
                ).map_err(slice::db)?;
                if busy {
                    return Err(ConversationRepositoryError::Busy);
                }
                crate::memory::memory_branch_adapter::materialise_inherited_summaries_in(
                    transaction,
                    context.conversation_id,
                    command.branch_id,
                )?;
                crate::purge::purge_branch_memory_in(
                    transaction,
                    context.conversation_id,
                    command.branch_id,
                    context.now,
                )
                .map_err(|error| match error {
                    crate::purge::PurgeError::Busy => ConversationRepositoryError::Busy,
                    _ => ConversationRepositoryError::Storage {
                        reason: "delete branch: a stored value is not recognised".to_owned(),
                    },
                })?;
                let messages = {
                    let mut statement = transaction.prepare("SELECT id FROM conversation_messages WHERE conversation_id = ?1 AND branch_id = ?2 AND visibility <> 'tombstoned' ORDER BY timeline_ordinal").map_err(slice::db)?;
                    statement
                        .query_map(
                            params![
                                context.conversation_id.to_string(),
                                command.branch_id.to_string()
                            ],
                            |row| row.get::<_, String>(0),
                        )
                        .map_err(slice::db)?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(slice::db)?
                };
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                let mut events = Vec::new();
                for id in messages {
                    let message_id =
                        id.parse()
                            .map_err(|error| ConversationRepositoryError::Storage {
                                reason: format!("{error}"),
                            })?;
                    if conversation_query::any_on_other_branches(
                        transaction,
                        context.conversation_id,
                        command.branch_id,
                        &[message_id],
                    )? {
                        continue;
                    }
                    let affected = message_state(transaction, context.conversation_id, message_id)?;
                    transaction.execute("UPDATE conversation_messages SET visibility = 'tombstoned', revision = revision + 1, updated_at = ?3 WHERE conversation_id = ?1 AND id = ?2",params![context.conversation_id.to_string(),message_id.to_string(),context.now.get()]).map_err(kernel::map_constraint)?;
                    let mut deltas = Vec::new();
                    if let Some(owner) = affected.render_owner() {
                        set_owner_media_state(
                            transaction,
                            context.conversation_id,
                            owner,
                            "historical",
                        )?;
                        deltas = owner_deltas(
                            &owner_assets(transaction, context.conversation_id, owner)?,
                            owner,
                            AssetReferenceState::Released,
                        );
                    }
                    events.push(kernel::StagedEvent {
                        conversation_revision: revision,
                        at: context.now,
                        event: ConversationOutboxEvent::MessageTombstoned {
                            conversation_id: context.conversation_id,
                            branch_id: command.branch_id,
                            message_id,
                            descendants: DescendantPolicy::Preserve,
                            affected_message_ids: Vec::new(),
                            affected_revision_ids: affected
                                .active_revision_id
                                .into_iter()
                                .collect(),
                            asset_reference_deltas: deltas,
                            at: context.now,
                        },
                    });
                }
                retreat_branch_head(
                    transaction,
                    context.conversation_id,
                    command.branch_id,
                    context.now,
                )?;
                transaction.execute("UPDATE conversation_branches SET status = 'tombstoned', revision = revision + 1, updated_at = max(updated_at,?3) WHERE conversation_id = ?1 AND id = ?2",params![context.conversation_id.to_string(),command.branch_id.to_string(),context.now.get()]).map_err(kernel::map_constraint)?;
                events.push(kernel::StagedEvent {
                    conversation_revision: revision,
                    at: context.now,
                    event: ConversationOutboxEvent::BranchDeleted {
                        conversation_id: context.conversation_id,
                        branch_id: command.branch_id,
                        at: context.now,
                    },
                });
                Ok(kernel::Staged {
                    value: BranchResult {
                        branch: load_branch(
                            transaction,
                            context.conversation_id,
                            command.branch_id,
                        )?,
                        conversation: conversation_value(transaction, context.conversation_id)?,
                    },
                    result: OperationResultRef::Branch(command.branch_id),
                    events,
                })
            },
            |transaction, operation| {
                if operation.result != OperationResultRef::Branch(command.branch_id) {
                    return Err(ConversationRepositoryError::Conflict);
                }
                Ok(BranchResult {
                    branch: load_branch(transaction, command.conversation_id, command.branch_id)?,
                    conversation: conversation_value(transaction, command.conversation_id)?,
                })
            },
        )
    }

    fn select_branch(
        &self,
        command: &SelectBranch,
        now: TimestampMillis,
    ) -> Result<SelectBranchResult, ConversationRepositoryError> {
        lettuce_conversations::ConversationMutation::SelectBranch(command.clone())
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        kernel::run_mutation(
            self,
            command.conversation_id,
            OperationKind::SelectBranch,
            &command.operation,
            now,
            |transaction, context| {
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    command.expected_revision,
                )?;
                kernel::require_writable(&conversation)?;
                require_no_live_turn(transaction, context.conversation_id)?;
                let branch = load_branch(transaction, context.conversation_id, command.branch_id)?;
                if branch.status != lettuce_conversations::BranchStatus::Active {
                    return Err(ConversationRepositoryError::Conflict);
                }
                select_active_branch(transaction, context.conversation_id, command.branch_id)?;
                // The companion emotion follows the active branch tail at read time
                // (companion_message_effects), so selecting a branch needs no state
                // re-pointing.
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                Ok(kernel::Staged {
                    value: conversation_value(transaction, context.conversation_id)?,
                    result: OperationResultRef::Conversation(context.conversation_id),
                    events: vec![kernel::StagedEvent {
                        conversation_revision: revision,
                        at: context.now,
                        event: ConversationOutboxEvent::BranchSelected {
                            conversation_id: context.conversation_id,
                            branch_id: command.branch_id,
                            at: context.now,
                        },
                    }],
                })
            },
            |transaction, operation| {
                let selected = recorded_events(transaction, command.conversation_id, operation)?
                    .into_iter()
                    .any(|event| {
                        matches!(
                            event,
                            ConversationOutboxEvent::BranchSelected { branch_id, .. }
                                if branch_id == command.branch_id
                        )
                    });
                if !selected {
                    return Err(ConversationRepositoryError::Conflict);
                }
                conversation_value(transaction, command.conversation_id)
            },
        )
    }

    fn edit_message(
        &self,
        command: &EditMessage,
        now: TimestampMillis,
    ) -> Result<EditMessageResult, ConversationRepositoryError> {
        edit_message_with_hook(self, command, now, |_, _| Ok(()))
    }

    fn attach_scene_media(
        &self,
        command: &lettuce_conversations::AttachSceneMedia,
        now: TimestampMillis,
    ) -> Result<EditMessageResult, ConversationRepositoryError> {
        kernel::run_mutation(
            self,
            command.conversation_id,
            OperationKind::Edit,
            &command.operation,
            now,
            |transaction, context| {
                let current: i64 = transaction
                    .query_row(
                        "SELECT revision FROM conversations WHERE id = ?1",
                        [context.conversation_id.to_string()],
                        |row| row.get(0),
                    )
                    .map_err(slice::db)?;
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    Revision::new(u64::try_from(current).map_err(|error| {
                        ConversationRepositoryError::Storage {
                            reason: error.to_string(),
                        }
                    })?),
                )?;
                kernel::require_writable(&conversation)?;
                let (written, awaiting_turn) =
                    write_candidate_media(transaction, context, command)?;
                transaction.execute("UPDATE scene_image_follow_ups SET state = ?4, failure = NULL, updated_at = max(updated_at, ?5) WHERE conversation_id = ?1 AND target_kind = ?2 AND target_id = ?3 AND state IN ('approved', 'running', 'awaiting_turn')", params![context.conversation_id.to_string(), command.target.kind(), command.target.id(), if awaiting_turn { "awaiting_turn" } else { "done" }, context.now.get()]).map_err(slice::db)?;
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                let events = edit_events(context, revision, command.message_id, &written);
                Ok(kernel::Staged {
                    value: edit_result(
                        transaction,
                        context.conversation_id,
                        command.message_id,
                        written.revision_id,
                        written
                            .owned_deltas
                            .into_iter()
                            .flat_map(|(_, changes)| changes)
                            .collect(),
                    )?,
                    result: OperationResultRef::Message(command.message_id),
                    events,
                })
            },
            |transaction, operation| {
                replayed_message(operation, command.message_id)?;
                let mut recorded = None;
                for event in recorded_events(transaction, command.conversation_id, operation)? {
                    if let ConversationOutboxEvent::MessageRevised {
                        message_id,
                        revision_id,
                        ..
                    } = event
                        && message_id == command.message_id
                    {
                        recorded = Some(revision_id);
                    }
                }
                let revision_id = recorded.ok_or(ConversationRepositoryError::Conflict)?;
                let deltas = recorded_deltas(transaction, command.conversation_id, operation)?;
                edit_result(
                    transaction,
                    command.conversation_id,
                    command.message_id,
                    revision_id,
                    deltas,
                )
            },
        )
    }

    fn select_scene(
        &self,
        selection: lettuce_conversations::PreparedSceneSelection,
        now: TimestampMillis,
    ) -> Result<EditMessageResult, ConversationRepositoryError> {
        let command = selection.edit().clone();
        kernel::run_mutation(
            self,
            command.conversation_id,
            OperationKind::Edit,
            &command.operation,
            now,
            |transaction, context| {
                let (edit, settings) = selection.into_parts();
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    edit.expected_revision,
                )?;
                kernel::require_writable(&conversation)?;
                if !matches!(
                    conversation_kind(transaction, context.conversation_id)?,
                    ConversationKind::Direct(_)
                ) || message_state(transaction, context.conversation_id, edit.message_id)?.role
                    != "scene"
                {
                    return Err(invalid("scene_selection.message"));
                }
                let written = write_edit(transaction, context, &edit)?;
                let (settings_command, drafts) = settings.into_parts();
                let next = write_settings_update(transaction, context, &settings_command, drafts)?;
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                let mut events = edit_events(context, revision, edit.message_id, &written);
                events.push(kernel::StagedEvent {
                    conversation_revision: revision,
                    at: context.now,
                    event: ConversationOutboxEvent::SettingsChanged {
                        conversation_id: context.conversation_id,
                        settings_revision: next.revision,
                        at: context.now,
                    },
                });
                Ok(kernel::Staged {
                    value: edit_result(
                        transaction,
                        context.conversation_id,
                        edit.message_id,
                        written.revision_id,
                        written
                            .owned_deltas
                            .into_iter()
                            .flat_map(|(_, changes)| changes)
                            .collect(),
                    )?,
                    result: OperationResultRef::Message(edit.message_id),
                    events,
                })
            },
            |transaction, operation| replayed_edit(transaction, &command, operation),
        )
    }

    fn update_message_flags(
        &self,
        command: &UpdateMessageFlags,
        now: TimestampMillis,
    ) -> Result<UpdateMessageFlagsResult, ConversationRepositoryError> {
        lettuce_conversations::ConversationMutation::Flags(command.clone())
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        kernel::run_mutation(
            self,
            command.conversation_id,
            OperationKind::Flags,
            &command.operation,
            now,
            |transaction, context| {
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    command.expected_revision,
                )?;
                kernel::require_writable(&conversation)?;
                let state =
                    message_state(transaction, context.conversation_id, command.message_id)?;
                if state.visibility == "tombstoned" {
                    return Err(ConversationRepositoryError::Conflict);
                }
                transaction
                    .execute(
                        "UPDATE conversation_messages SET pinned = COALESCE(?3, pinned), visibility = COALESCE(?4, visibility), revision = revision + 1, updated_at = ?5 WHERE conversation_id = ?1 AND id = ?2",
                        params![
                            context.conversation_id.to_string(),
                            command.message_id.to_string(),
                            command.pinned.map(i64::from),
                            command.visibility.map(kernel::message_visibility_name),
                            context.now.get(),
                        ],
                    )
                    .map_err(kernel::map_constraint)?;
                let message =
                    load_message(transaction, context.conversation_id, command.message_id)?;
                command
                    .validate_result(&message)
                    .map_err(ConversationRepositoryError::Invalid)?;
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                Ok(kernel::Staged {
                    result: OperationResultRef::Message(command.message_id),
                    events: vec![kernel::StagedEvent {
                        conversation_revision: revision,
                        at: context.now,
                        event: ConversationOutboxEvent::MessageFlagsChanged {
                            conversation_id: context.conversation_id,
                            message_id: command.message_id,
                            pinned: message.pinned,
                            visibility: message.visibility,
                            at: context.now,
                        },
                    }],
                    value: message,
                })
            },
            |transaction, operation| {
                replayed_message(operation, command.message_id)?;
                load_message(transaction, command.conversation_id, command.message_id)
            },
        )
    }

    fn tombstone_message(
        &self,
        command: &TombstoneMessage,
        now: TimestampMillis,
    ) -> Result<TombstoneMessageResult, ConversationRepositoryError> {
        tombstone_with(self, command, now, false, |_, _| Ok(()))
    }

    fn delete_message(
        &self,
        command: &TombstoneMessage,
        now: TimestampMillis,
    ) -> Result<lettuce_conversations::DeleteMessageResult, ConversationRepositoryError> {
        delete_message_with(self, command, now)
    }

    /// Archiving only hides the conversation from lists: an in-flight
    /// generation settles normally and the conversation stays usable, a user
    /// write restoring it.
    fn archive(
        &self,
        command: &ArchiveConversation,
        now: TimestampMillis,
    ) -> Result<ArchiveConversationResult, ConversationRepositoryError> {
        lettuce_conversations::ConversationMutation::Archive(command.clone())
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        self.change_lifecycle(
            command.conversation_id,
            command.expected_revision,
            &command.operation,
            OperationKind::Archive,
            ConversationLifecycle::Archived,
            now,
        )
    }

    fn restore(
        &self,
        command: &RestoreConversation,
        now: TimestampMillis,
    ) -> Result<RestoreConversationResult, ConversationRepositoryError> {
        lettuce_conversations::ConversationMutation::Restore(command.clone())
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        self.change_lifecycle(
            command.conversation_id,
            command.expected_revision,
            &command.operation,
            OperationKind::Restore,
            ConversationLifecycle::Active,
            now,
        )
    }

    fn rename(
        &self,
        command: &RenameConversation,
        now: TimestampMillis,
    ) -> Result<RenameConversationResult, ConversationRepositoryError> {
        lettuce_conversations::ConversationMutation::Rename(command.clone())
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        kernel::run_mutation(
            self,
            command.conversation_id,
            OperationKind::Rename,
            &command.operation,
            now,
            |transaction, context| {
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    command.expected_revision,
                )?;
                kernel::require_writable(&conversation)?;
                transaction
                    .execute(
                        "UPDATE conversations SET title = ?2 WHERE id = ?1",
                        params![context.conversation_id.to_string(), command.title],
                    )
                    .map_err(kernel::map_constraint)?;
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                Ok(kernel::Staged {
                    value: conversation_value(transaction, context.conversation_id)?,
                    result: OperationResultRef::Conversation(context.conversation_id),
                    events: vec![kernel::StagedEvent {
                        conversation_revision: revision,
                        at: context.now,
                        event: ConversationOutboxEvent::TitleChanged {
                            conversation_id: context.conversation_id,
                            title: command.title.clone(),
                            at: context.now,
                        },
                    }],
                })
            },
            |transaction, operation| {
                let recorded = recorded_events(transaction, command.conversation_id, operation)?;
                if !matches!(
                    recorded.as_slice(),
                    [ConversationOutboxEvent::TitleChanged {
                        conversation_id,
                        title,
                        ..
                    }] if *conversation_id == command.conversation_id && title == &command.title
                ) {
                    return Err(ConversationRepositoryError::Conflict);
                }
                conversation_value(transaction, command.conversation_id)
            },
        )
    }

    fn update_participant_policy(
        &self,
        command: &UpdateParticipantPolicy,
        now: TimestampMillis,
    ) -> Result<ParticipantPolicyResult, ConversationRepositoryError> {
        lettuce_conversations::ConversationMutation::ParticipantPolicy(command.clone())
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        kernel::run_mutation(
            self,
            command.conversation_id,
            OperationKind::ParticipantPolicy,
            &command.operation,
            now,
            |transaction, context| {
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    command.expected_revision,
                )?;
                kernel::require_writable(&conversation)?;
                let current = conversation_value(transaction, context.conversation_id)?;
                command
                    .validate_against_participants(&current.participants)
                    .map_err(ConversationRepositoryError::Invalid)?;
                let changes = command.changes();
                for change in &changes {
                    write_participant_change(
                        transaction,
                        context.conversation_id,
                        change,
                        context.now,
                    )?;
                }
                let settings_revision = take_participant_overrides(
                    transaction,
                    context.conversation_id,
                    &current,
                    command.overrides,
                    context.now,
                )?;
                require_active_member_in(transaction, context.conversation_id)?;
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                let mut events = changes
                    .iter()
                    .map(|change| kernel::StagedEvent {
                        conversation_revision: revision,
                        at: context.now,
                        event: ConversationOutboxEvent::ParticipantPolicyChanged {
                            conversation_id: context.conversation_id,
                            participant_id: change.participant_id,
                            at: context.now,
                        },
                    })
                    .collect::<Vec<_>>();
                if let Some(settings_revision) = settings_revision {
                    events.push(kernel::StagedEvent {
                        conversation_revision: revision,
                        at: context.now,
                        event: ConversationOutboxEvent::SettingsChanged {
                            conversation_id: context.conversation_id,
                            settings_revision,
                            at: context.now,
                        },
                    });
                }
                Ok(kernel::Staged {
                    value: conversation_value(transaction, context.conversation_id)?,
                    result: OperationResultRef::Conversation(context.conversation_id),
                    events,
                })
            },
            |transaction, operation| {
                let changed = recorded_events(transaction, command.conversation_id, operation)?
                    .into_iter()
                    .any(|event| {
                        matches!(
                            event,
                            ConversationOutboxEvent::ParticipantPolicyChanged { participant_id, .. }
                                if participant_id == command.participant_id
                        )
                    });
                if !changed {
                    return Err(ConversationRepositoryError::Conflict);
                }
                conversation_value(transaction, command.conversation_id)
            },
        )
    }

    /// A character already in the conversation keeps its row and is enabled
    /// again; a new one gets the next ordinal, its member snapshot and no
    /// model of its own.
    fn add_participant(
        &self,
        add: lettuce_conversations::PreparedParticipantAdd,
        now: TimestampMillis,
    ) -> Result<ParticipantPolicyResult, ConversationRepositoryError> {
        add.command()
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        let conversation_id = add.command().conversation_id;
        let participant_id = add.command().participant_id;
        let operation = add.command().operation.clone();
        kernel::run_mutation(
            self,
            conversation_id,
            OperationKind::ParticipantAdd,
            &operation,
            now,
            move |transaction, context| {
                let (command, drafts) = add.into_parts();
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    command.expected_revision,
                )?;
                kernel::require_writable(&conversation)?;
                let current = conversation_value(transaction, context.conversation_id)?;
                if !current.kind.is_group() {
                    return Err(ConversationRepositoryError::Invalid(
                        lettuce_conversations::ValidationError::InvalidReference {
                            field: "participant_add.conversation",
                        },
                    ));
                }
                let members_owned = current
                    .current_settings
                    .as_ref()
                    .is_some_and(|settings| settings.members_overridden);
                if command.override_members && !members_owned {
                    let membership = group_membership_in(transaction, &current)?;
                    for participant in
                        lettuce_conversations::effective_participants(&current, membership.as_ref())
                    {
                        if participant.role != lettuce_conversations::ParticipantRole::Character
                            || participant.id == command.participant_id
                        {
                            continue;
                        }
                        write_participant_change(
                            transaction,
                            context.conversation_id,
                            &lettuce_conversations::ParticipantPolicyChange {
                                participant_id: participant.id,
                                enabled: Some(participant.enabled),
                                muted: None,
                                model_override: None,
                            },
                            context.now,
                        )?;
                    }
                }
                let existing = current.participants.iter().find(|participant| {
                    participant.source
                        == lettuce_conversations::ParticipantSource::Character(command.character_id)
                });
                match (existing, &command.member) {
                    (Some(participant), None) if participant.id == command.participant_id => {
                        transaction
                            .execute(
                                "UPDATE conversation_participants SET enabled = 1, revision = revision + 1, updated_at = ?3 WHERE conversation_id = ?1 AND id = ?2",
                                params![
                                    context.conversation_id.to_string(),
                                    participant.id.to_string(),
                                    context.now.get(),
                                ],
                            )
                            .map_err(kernel::map_constraint)?;
                    }
                    (None, Some(member)) => {
                        for draft in drafts {
                            let reference =
                                conversation_artifact_adapter::stage_snapshot_in_transaction(
                                    transaction,
                                    draft,
                                    context.now,
                                )
                                .map_err(ConversationRepositoryError::ArtifactReference)?;
                            attach_snapshot_ref(
                                transaction,
                                context.conversation_id,
                                reference.artifact_id,
                            )?;
                        }
                        for reference in
                            lettuce_conversations::group_member_snapshot_references(member)
                        {
                            verify_current_snapshot(transaction, reference)?;
                            attach_snapshot_ref(
                                transaction,
                                context.conversation_id,
                                reference.artifact_id,
                            )?;
                        }
                        let ordinal =
                            i64::try_from(current.participants.len()).map_err(|error| {
                                ConversationRepositoryError::Storage {
                                    reason: error.to_string(),
                                }
                            })?;
                        transaction
                            .execute(
                                "INSERT INTO conversation_participants (conversation_id, id, role, ordinal, source_kind, source_id, enabled, muted, display_name, authored_description, model_selection_json, member_snapshot_json, revision, created_at, updated_at) VALUES (?1, ?2, 'character', ?3, 'character', ?4, 1, ?5, ?6, NULL, ?7, ?8, 1, ?9, ?9)",
                                params![
                                    context.conversation_id.to_string(),
                                    command.participant_id.to_string(),
                                    ordinal,
                                    command.character_id.to_string(),
                                    i64::from(command.muted),
                                    command.display_name,
                                    slice::encode(&SnapshotSelection::<
                                        lettuce_conversations::ModelSelectionSnapshot,
                                    >::Disabled)?,
                                    slice::encode(member)?,
                                    context.now.get(),
                                ],
                            )
                            .map_err(kernel::map_constraint)?;
                    }
                    _ => return Err(ConversationRepositoryError::Conflict),
                }
                let settings_revision = take_participant_overrides(
                    transaction,
                    context.conversation_id,
                    &current,
                    lettuce_conversations::ParticipantOverrides {
                        members: command.override_members,
                        muted: false,
                        member_models: false,
                    },
                    context.now,
                )?;
                require_active_member_in(transaction, context.conversation_id)?;
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                let mut events = vec![kernel::StagedEvent {
                    conversation_revision: revision,
                    at: context.now,
                    event: ConversationOutboxEvent::ParticipantPolicyChanged {
                        conversation_id: context.conversation_id,
                        participant_id: command.participant_id,
                        at: context.now,
                    },
                }];
                if let Some(settings_revision) = settings_revision {
                    events.push(kernel::StagedEvent {
                        conversation_revision: revision,
                        at: context.now,
                        event: ConversationOutboxEvent::SettingsChanged {
                            conversation_id: context.conversation_id,
                            settings_revision,
                            at: context.now,
                        },
                    });
                }
                Ok(kernel::Staged {
                    value: conversation_value(transaction, context.conversation_id)?,
                    result: OperationResultRef::Conversation(context.conversation_id),
                    events,
                })
            },
            move |transaction, operation| {
                let added = recorded_events(transaction, conversation_id, operation)?
                    .into_iter()
                    .any(|event| {
                        matches!(
                            event,
                            ConversationOutboxEvent::ParticipantPolicyChanged { participant_id: id, .. }
                                if id == participant_id
                        )
                    });
                if !added {
                    return Err(ConversationRepositoryError::Conflict);
                }
                conversation_value(transaction, conversation_id)
            },
        )
    }

    /// Settings carry their own compare-and-swap and no conversation revision,
    /// so this mutation reads the lifecycle instead of swapping the aggregate.
    fn update_settings(
        &self,
        update: PreparedConversationSettingsUpdate,
        now: TimestampMillis,
    ) -> Result<SettingsResult, ConversationRepositoryError> {
        let conversation_id = update.command().conversation_id;
        let operation = update.command().operation.clone();
        kernel::run_mutation(
            self,
            conversation_id,
            OperationKind::Settings,
            &operation,
            now,
            move |transaction, context| {
                let (command, drafts) = update.into_parts();
                let next = write_settings_update(transaction, context, &command, drafts)?;
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                Ok(kernel::Staged {
                    value: conversation_value(transaction, context.conversation_id)?,
                    result: OperationResultRef::Conversation(context.conversation_id),
                    events: vec![kernel::StagedEvent {
                        conversation_revision: revision,
                        at: context.now,
                        event: ConversationOutboxEvent::SettingsChanged {
                            conversation_id: context.conversation_id,
                            settings_revision: next.revision,
                            at: context.now,
                        },
                    }],
                })
            },
            |transaction, operation| {
                let recorded = recorded_events(transaction, conversation_id, operation)?
                    .into_iter()
                    .any(|event| matches!(event, ConversationOutboxEvent::SettingsChanged { .. }));
                if !recorded {
                    return Err(ConversationRepositoryError::Conflict);
                }
                conversation_value(transaction, conversation_id)
            },
        )
    }
}

impl Database {
    #[expect(
        clippy::too_many_arguments,
        reason = "the finalization inputs plus the hook"
    )]
    pub(crate) fn finalize_generation_with_hook<F>(
        &self,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        expected_conversation_revision: Revision,
        expected_turn_revision: Revision,
        operation: &OperationToken,
        draft: FinalizationDraft,
        usage_event_id: UsageEventId,
        now: TimestampMillis,
        hook: F,
    ) -> Result<GenerationFinalizationResult, ConversationRepositoryError>
    where
        F: FnOnce(
            &Transaction<'_>,
            GenerationTurnId,
            MessageId,
        ) -> Result<(), ConversationRepositoryError>,
    {
        validate_finalization_draft(&draft)?;
        let conversation_id = self.conversation_for_turn(turn_id)?;
        kernel::run_mutation(
            self,
            conversation_id,
            OperationKind::Finalize,
            operation,
            now,
            |transaction, context| {
                let conversation = kernel::cas_conversation(
                    transaction,
                    context.conversation_id,
                    expected_conversation_revision,
                )?;
                require_settleable(conversation.lifecycle)?;
                cas_turn(
                    transaction,
                    context.conversation_id,
                    turn_id,
                    expected_turn_revision,
                )?;
                if let Some(reference) = &draft.replay {
                    conversation_artifact_adapter::verify_replay_in_transaction(
                        transaction,
                        reference,
                    )
                    .map_err(ConversationRepositoryError::ArtifactReference)?;
                }
                let turn = load_turn(transaction, context.conversation_id, turn_id)?;
                if !matches!(
                    turn.status,
                    GenerationTurnStatus::Running
                        | GenerationTurnStatus::CancellationRequested
                        | GenerationTurnStatus::Finalizing
                ) {
                    return Err(ConversationRepositoryError::Conflict);
                }
                require_live_attempt(transaction, context.conversation_id, turn_id, attempt_id)?;
                require_no_other_live_attempt(
                    transaction,
                    context.conversation_id,
                    turn_id,
                    attempt_id,
                )?;
                let author = resolve_candidate_author(transaction, context.conversation_id, &turn)?;
                let candidate_id = MessageCandidateId::new();
                let (message_id, prior_candidate_id) = match turn.target {
                    GenerationTarget::NewAssistant {
                        message_id,
                        parent_message_id,
                    } => {
                        insert_assistant_message(
                            transaction,
                            context.conversation_id,
                            turn.branch_id,
                            message_id,
                            parent_message_id,
                            author,
                            candidate_id,
                            context.now,
                        )?;
                        (message_id, None)
                    }
                    GenerationTarget::ExistingCandidate {
                        message_id,
                        prior_candidate_id,
                    } => {
                        let target =
                            message_state(transaction, context.conversation_id, message_id)?;
                        if target.visibility == "tombstoned" {
                            return Err(ConversationRepositoryError::Conflict);
                        }
                        (message_id, Some(prior_candidate_id))
                    }
                };
                insert_candidate(
                    transaction,
                    context.conversation_id,
                    turn.branch_id,
                    &draft,
                    CandidateIdentity {
                        candidate_id,
                        message_id,
                        turn_id,
                        attempt_id,
                        author,
                    },
                    context.now,
                )?;
                save_scene_follow_up(
                    transaction,
                    context.conversation_id,
                    message_id,
                    candidate_id,
                    draft.scene_follow_up.as_ref(),
                    context.now,
                )?;
                let mut retired_revision = None;
                if let Some(prior_candidate_id) = prior_candidate_id {
                    transaction
                        .execute(
                            "UPDATE candidate_media_refs SET state = 'historical' WHERE conversation_id = ?1 AND candidate_id = ?2 AND state = 'active'",
                            params![
                                context.conversation_id.to_string(),
                                prior_candidate_id.to_string(),
                            ],
                        )
                        .map_err(kernel::map_constraint)?;
                    let edited = message_state(transaction, context.conversation_id, message_id)?
                        .active_revision_id;
                    if let Some(revision_id) = edited {
                        let owner = MediaOwner::Revision(revision_id);
                        set_owner_media_state(
                            transaction,
                            context.conversation_id,
                            owner,
                            "historical",
                        )?;
                        let assets = owner_assets(transaction, context.conversation_id, owner)?;
                        retired_revision = Some((
                            owner,
                            owner_deltas(&assets, owner, AssetReferenceState::Historical),
                        ));
                    }
                    let flipped = transaction
                        .execute(
                            "UPDATE conversation_messages SET active_candidate_id = ?3, active_revision_id = NULL, author_participant_id = ?4, revision = revision + 1, updated_at = ?5 WHERE conversation_id = ?1 AND id = ?2 AND (active_candidate_id = ?6 OR (active_candidate_id IS NULL AND EXISTS (SELECT 1 FROM conversation_message_revisions AS edit WHERE edit.conversation_id = ?1 AND edit.message_id = ?2 AND edit.id = conversation_messages.active_revision_id AND edit.supersedes_candidate_id = ?6)))",
                            params![
                                context.conversation_id.to_string(),
                                message_id.to_string(),
                                candidate_id.to_string(),
                                author.to_string(),
                                context.now.get(),
                                prior_candidate_id.to_string(),
                            ],
                        )
                        .map_err(kernel::map_constraint)?;
                    if flipped == 0 {
                        return Err(ConversationRepositoryError::Conflict);
                    }
                } else {
                    let parent = match turn.target {
                        GenerationTarget::NewAssistant {
                            parent_message_id, ..
                        } => parent_message_id,
                        GenerationTarget::ExistingCandidate { .. } => {
                            return Err(ConversationRepositoryError::Storage {
                                reason:
                                    "finalize generation: stored data failed a consistency check"
                                        .to_owned(),
                            });
                        }
                    };
                    let advanced = transaction
                        .execute(
                            "UPDATE conversation_branches SET head_message_id = ?1, updated_at = ?2 WHERE conversation_id = ?3 AND id = ?4 AND COALESCE(head_message_id, fork_message_id) IS ?5",
                            params![
                                message_id.to_string(),
                                context.now.get(),
                                context.conversation_id.to_string(),
                                turn.branch_id.to_string(),
                                parent.map(|id| id.to_string()),
                            ],
                        )
                        .map_err(kernel::map_constraint)?;
                    if advanced == 0 {
                        return Err(ConversationRepositoryError::Conflict);
                    }
                }
                // After the message shows its new author: a group logs the message under who wrote it.
                hook(transaction, turn_id, message_id)?;
                settle_attempt_terminal(
                    transaction,
                    context.conversation_id,
                    turn_id,
                    attempt_id,
                    AttemptSettlement {
                        outcome: GenerationAttemptStatus::Succeeded,
                        failure: None,
                        usage_event_id,
                    },
                    context.now,
                )?;
                if turn.status != GenerationTurnStatus::Finalizing {
                    advance_turn(
                        transaction,
                        context.conversation_id,
                        turn_id,
                        Some(GenerationTurnStatus::Finalizing),
                        context.now,
                    )?;
                }
                succeed_turn(
                    transaction,
                    context.conversation_id,
                    turn_id,
                    candidate_id,
                    context.now,
                )?;
                let revision =
                    kernel::bump_conversation(transaction, context.conversation_id, context.now)?;
                let mut owned_deltas = vec![(
                    candidate_id,
                    candidate_deltas(transaction, context.conversation_id, candidate_id)?,
                )];
                if let Some(prior_candidate_id) = prior_candidate_id {
                    owned_deltas.push((
                        prior_candidate_id,
                        candidate_deltas(transaction, context.conversation_id, prior_candidate_id)?,
                    ));
                }
                let value = finalization_value(
                    transaction,
                    context.conversation_id,
                    turn_id,
                    candidate_id,
                    usage_event_id,
                    owned_deltas
                        .iter()
                        .flat_map(|(_, deltas)| deltas.iter().cloned())
                        .chain(
                            retired_revision
                                .iter()
                                .flat_map(|(_, deltas)| deltas.iter().cloned()),
                        )
                        .collect(),
                )?;
                let mut events = vec![kernel::StagedEvent {
                    conversation_revision: revision,
                    at: context.now,
                    event: ConversationOutboxEvent::TurnFinalized {
                        conversation_id: context.conversation_id,
                        branch_id: turn.branch_id,
                        turn_id,
                        attempt_id,
                        message_id,
                        candidate_id,
                        revision_id: None,
                        effective_time: context.now,
                        usage_event_id,
                        used_memory_revision_ids: memory_revision_ids(&turn),
                    },
                }];
                if prior_candidate_id.is_none() {
                    events.push(kernel::StagedEvent {
                        conversation_revision: revision,
                        at: context.now,
                        event: ConversationOutboxEvent::MessageCommitted {
                            conversation_id: context.conversation_id,
                            branch_id: turn.branch_id,
                            message_id,
                            revision_id: None,
                            candidate_id: Some(candidate_id),
                            at: context.now,
                        },
                    });
                }
                for (owner, changes) in owned_deltas {
                    if changes.is_empty() {
                        continue;
                    }
                    events.push(kernel::StagedEvent {
                        conversation_revision: revision,
                        at: context.now,
                        event: ConversationOutboxEvent::AssetReferencesChanged {
                            conversation_id: context.conversation_id,
                            message_revision_id: None,
                            candidate_id: Some(owner),
                            changes,
                            at: context.now,
                        },
                    });
                }
                if let Some((owner, changes)) = retired_revision
                    && !changes.is_empty()
                {
                    events.push(kernel::StagedEvent {
                        conversation_revision: revision,
                        at: context.now,
                        event: owner_event(context.conversation_id, owner, changes, context.now),
                    });
                }
                Ok(kernel::Staged {
                    value,
                    result: OperationResultRef::Candidate(candidate_id),
                    events,
                })
            },
            |transaction, operation| {
                let OperationResultRef::Candidate(candidate_id) = operation.result else {
                    return Err(ConversationRepositoryError::Storage {
                        reason: "finalize generation: stored data failed a consistency check"
                            .to_owned(),
                    });
                };
                let deltas = recorded_deltas(transaction, conversation_id, operation)?;
                let value = finalization_value(
                    transaction,
                    conversation_id,
                    turn_id,
                    candidate_id,
                    usage_event_id,
                    deltas,
                )?;
                if value.turn.id != turn_id {
                    return Err(ConversationRepositoryError::Conflict);
                }
                let settled = value
                    .turn
                    .attempts
                    .iter()
                    .find(|attempt| attempt.id == value.candidate.attempt_id)
                    .ok_or_else(|| ConversationRepositoryError::Storage {
                        reason: "finalize generation: a required value is missing".to_owned(),
                    })?;
                if settled.usage_event_id != Some(usage_event_id) {
                    return Err(ConversationRepositoryError::Conflict);
                }
                Ok(value)
            },
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use lettuce_conversations::{
        ArtifactCodec, ArtifactRetention, CharacterLaunchSnapshot, ContinueConversation,
        ConversationCreator, ConversationKind, ConversationOutboxRecord,
        ConversationParticipantDraft, ConversationReader, CreateConversationPlan,
        DirectConversationDetails, GroupChatModeSnapshot, GroupConversationDetails,
        GroupLaunchSnapshot, GroupMemberLaunchSnapshot, GroupParticipantPolicyDocument,
        GroupParticipantPolicySnapshot, GroupSpeakerSelectionSnapshot, InitialTimelineDraft,
        MessageDraft, MessageRole, MessageVisibility, ModelSelectionSnapshot, ParticipantRole,
        ParticipantSource, PreparedConversationLaunch, PreparedConversationSettingsUpdate,
        ProtectedArtifactBytes, ProtectedSnapshotRef, SnapshotArtifactDraft, SnapshotSelection,
        SnapshotSource,
    };
    use lettuce_conversations::{
        ConversationQuery, CurrentConversationSettingsPatch, PatchValue, RenameConversation,
        ResolveGroupSpeaker, RestoreConversation, SelectBranch, SelectedSpeakerDecision,
        SpeakerDecisionMethod, SpeakerFallback, TombstoneMessage, UpdateConversationSettings,
        UpdateMessageFlags, UpdateParticipantPolicy,
    };
    use lettuce_types::{
        AssetId, CharacterId, ContentHash, GroupId, JobId, MediaBlobId, MessageCandidateId,
        ModelProfileId, PageLimit, PageRequest, SnapshotArtifactId, UsageEventId,
    };

    pub(crate) struct Fixture {
        pub(crate) database: std::rc::Rc<Database>,
        pub(crate) conversation_id: ConversationId,
        pub(crate) branch_id: ConversationBranchId,
        user_participant: ConversationParticipantId,
        characters: Vec<ConversationParticipantId>,
        revision: Revision,
    }

    fn token(key: &str, digest: &str) -> OperationToken {
        OperationToken {
            key: lettuce_jobs::IdempotencyKey::new(key).expect("key"),
            request_digest: ContentHash::parse(digest.repeat(32)).expect("digest"),
        }
    }

    fn artifact(
        source: SnapshotSource,
        payload: &[u8],
    ) -> (ProtectedSnapshotRef, SnapshotArtifactDraft) {
        let bytes = ProtectedArtifactBytes::new(payload.to_vec()).expect("bytes");
        let reference = ProtectedSnapshotRef {
            source,
            source_revision: Revision::INITIAL,
            artifact_id: SnapshotArtifactId::new(),
            digest: bytes.digest(),
            schema_version: 1,
            byte_size: bytes.len() as u64,
        };
        let draft = SnapshotArtifactDraft {
            source,
            source_revision: reference.source_revision,
            artifact_id: reference.artifact_id,
            digest: reference.digest.clone(),
            schema_version: reference.schema_version,
            byte_size: reference.byte_size,
            codec: ArtifactCodec::Json,
            retention: ArtifactRetention::Conversation,
            bytes,
        };
        (reference, draft)
    }

    fn participant(
        id: ConversationParticipantId,
        role: ParticipantRole,
        ordinal: u32,
        source: ParticipantSource,
        name: &str,
    ) -> ConversationParticipantDraft {
        ConversationParticipantDraft {
            id,
            role,
            ordinal,
            source,
            enabled: true,
            muted: false,
            display_name: name.into(),
            authored_description: None,
            model_selection: SnapshotSelection::Disabled,
        }
    }

    fn model_snapshot() -> ModelSelectionSnapshot {
        let source_id = ModelProfileId::new();
        let (reference, _) = artifact(SnapshotSource::Model(source_id), b"model");
        ModelSelectionSnapshot {
            snapshot_ref: reference,
            source_id,
            source_revision: Revision::INITIAL,
            provider_account_id: lettuce_types::ProviderAccountId::new(),
            provider_account_revision: Revision::INITIAL,
            provider_protocol: lettuce_models::ProviderProtocol::OpenAiCompatible,
            external_model_id: "test-model".into(),
            display_name: "Test Model".into(),
            context_length: None,
            max_output_tokens: None,
        }
    }

    fn launch(
        database: &Database,
        plan: CreateConversationPlan,
        drafts: Vec<SnapshotArtifactDraft>,
    ) -> Revision {
        let launch = PreparedConversationLaunch::new(plan, drafts).expect("prepared launch");
        ConversationCreator::create(database, launch, TimestampMillis::new(10))
            .expect("create")
            .value
            .conversation
            .revision
    }

    fn direct_fixture() -> Fixture {
        direct_fixture_on(std::rc::Rc::new(
            Database::open_in_memory().expect("database"),
        ))
    }

    fn direct_fixture_on(database: std::rc::Rc<Database>) -> Fixture {
        direct_fixture_for(database, CharacterId::new())
    }

    pub(crate) fn direct_fixture_for(
        database: std::rc::Rc<Database>,
        character_id: CharacterId,
    ) -> Fixture {
        let conversation_id = ConversationId::new();
        let (character_ref, character_draft) =
            artifact(SnapshotSource::Character(character_id), b"character");
        let user_participant = ConversationParticipantId::new();
        let character_participant = ConversationParticipantId::new();
        let plan = CreateConversationPlan {
            current_settings: None,
            conversation_id,
            title: "Direct".into(),
            kind: ConversationKind::Direct(DirectConversationDetails {
                format_version: 1,
                character: CharacterLaunchSnapshot {
                    snapshot_ref: character_ref,
                    source_id: character_id,
                    source_revision: Revision::INITIAL,
                    name: "Ada".into(),
                    nickname: None,
                },
                persona: SnapshotSelection::Disabled,
                scene: SnapshotSelection::Disabled,
                starter: SnapshotSelection::Disabled,
                prompt: SnapshotSelection::Disabled,
                lorebooks: SnapshotSelection::Explicit(Vec::new()),
                model: SnapshotSelection::Disabled,
                memory: SnapshotSelection::Disabled,
                voice: SnapshotSelection::Disabled,
            }),
            participants: vec![
                participant(
                    user_participant,
                    ParticipantRole::User,
                    0,
                    ParticipantSource::User,
                    "User",
                ),
                participant(
                    character_participant,
                    ParticipantRole::Character,
                    1,
                    ParticipantSource::Character(character_id),
                    "Ada",
                ),
            ],
            initial_timeline: InitialTimelineDraft {
                format_version: 1,
                entries: Vec::new(),
            },
            operation: token("create-direct", "ab"),
        };
        let revision = launch(&database, plan, vec![character_draft]);
        let branch_id = ConversationReader::get(database.as_ref(), conversation_id)
            .expect("aggregate")
            .conversation
            .active_branch_id;
        Fixture {
            database,
            conversation_id,
            branch_id,
            user_participant,
            characters: vec![character_participant],
            revision,
        }
    }

    fn group_fixture() -> Fixture {
        group_fixture_on(std::rc::Rc::new(
            Database::open_in_memory().expect("database"),
        ))
    }

    #[test]
    fn character_delete_uses_disabled_conversation_participants() {
        character_delete_participant_override(false, true);
    }

    #[test]
    fn character_delete_uses_retained_conversation_participants() {
        character_delete_participant_override(true, false);
    }

    fn character_delete_participant_override(enabled: bool, in_group: bool) {
        let group = GroupId::new();
        let database = std::rc::Rc::new(Database::open_in_memory().expect("database"));
        let fixture = group_fixture_for(database.clone(), group);
        group_selecting_turn(&fixture, "participant-override");
        let character: CharacterId;
        {
            let connection = database.connection().expect("connection");
            character = connection.query_row("SELECT source_id FROM conversation_participants WHERE conversation_id=?1 AND id=?2", params![fixture.conversation_id.to_string(), fixture.characters[0].to_string()], |row| row.get::<_, String>(0)).expect("source").parse().expect("id");
            connection.execute("INSERT INTO characters(id,status,name,normalized_name,profile_json,provenance_json,defaults_json,interaction_mode,memory_policy,voice_autoplay,presentation_json,revision,created_at,updated_at) VALUES (?1,'active','First','first','{}','{}','{}','roleplay','manual',0,'{}',1,1,1)", [character.to_string()]).expect("character");
            connection.execute("INSERT INTO groups(id,status,name,normalized_name,chat_mode,persona_selection_kind,speaker_selection,memory_policy,disable_character_lorebooks,presentation_json,revision,created_at,updated_at) VALUES (?1,'active','Group','group','conversation','inherit','round_robin','manual',0,'{}',1,1,1)", [group.to_string()]).expect("group");
            if in_group {
                connection.execute("INSERT INTO group_members(group_id,character_id,ordinal,muted) VALUES (?1,?2,0,0)", params![group.to_string(), character.to_string()]).expect("member");
            }
            connection.execute("UPDATE conversation_participants SET enabled=?3 WHERE conversation_id=?1 AND id=?2", params![fixture.conversation_id.to_string(), fixture.characters[0].to_string(), enabled]).expect("override");
        }
        let work = database
            .character_delete_conversations(character, Revision::INITIAL, "delete", "digest")
            .expect("work")
            .expect("not replay");
        assert_eq!(
            work.group_conversations,
            if enabled {
                vec![fixture.conversation_id]
            } else {
                Vec::new()
            }
        );
    }

    #[test]
    fn persona_purge_keeps_all_dependent_rows_identical_across_devices() {
        let root =
            std::env::temp_dir().join(format!("slice5-persona-replicas-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).expect("directory");
        let first = root.join("first.sqlite3");
        let second = root.join("second.sqlite3");
        let persona = lettuce_types::PersonaId::new();
        {
            let database = std::rc::Rc::new(Database::open(&first).expect("database"));
            let fixture = group_fixture_on(database.clone());
            let connection = database.connection().expect("lock");
            connection.execute("INSERT INTO personas(id,status,title,normalized_title,description,revision,created_at,updated_at) VALUES (?1,'active','Persona','persona','Description',1,1,1)", [persona.to_string()]).expect("persona");
            connection.execute("UPDATE persona_defaults SET default_persona_id=?1,revision=revision+1,updated_at=1", [persona.to_string()]).expect("default");
            connection.execute("INSERT INTO groups(id,status,name,normalized_name,chat_mode,persona_selection_kind,persona_id,speaker_selection,memory_policy,disable_character_lorebooks,presentation_json,revision,created_at,updated_at) VALUES (?1,'active','Group','group','conversation','explicit',?2,'round_robin','manual',0,'{}',1,1,1)", params![GroupId::new().to_string(), persona.to_string()]).expect("group");
            let snapshot =
                serde_json::json!({"format_version":1,"value":{"source_id":persona.to_string()}})
                    .to_string();
            connection.execute("INSERT INTO conversation_settings(conversation_id,revision,author_note_provenance,memory_provenance,model_provenance,voice_provenance,prompt_provenance,lorebooks_provenance,persona_json,persona_provenance,scene_provenance,created_at,updated_at) VALUES (?1,1,'launch_inherited','launch_inherited','launch_inherited','launch_inherited','launch_inherited','launch_inherited',?2,'current_override','launch_inherited',10,10)", params![fixture.conversation_id.to_string(), snapshot]).expect("override");
        }
        std::fs::copy(&first, &second).expect("replicate");
        let apply = |path: &std::path::Path, now| {
            let database = Database::open(path).expect("database");
            database
                .purge_library_operation(
                    crate::LibraryKind::Persona,
                    &persona.to_string(),
                    Revision::INITIAL,
                    "delete",
                    "digest",
                    TimestampMillis::new(now),
                )
                .expect("purge");
            let connection = database.connection().expect("lock");
            [
                "persona_defaults",
                "groups",
                "conversations",
                "conversation_settings",
            ]
            .map(|table| {
                let mut statement = connection
                    .prepare(&format!("SELECT * FROM {table}"))
                    .expect("query");
                let columns = statement.column_count();
                statement
                    .query_map([], |row| {
                        (0..columns)
                            .map(|index| row.get::<_, rusqlite::types::Value>(index))
                            .collect::<rusqlite::Result<Vec<_>>>()
                    })
                    .expect("rows")
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .expect("values")
            })
        };
        assert_eq!(apply(&first, 40), apply(&second, 50));
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn group_purge_and_receipt_roll_back_together_then_replay_after_reopen() {
        let root = std::env::temp_dir().join(format!("slice5-group-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).expect("directory");
        let path = root.join("library.sqlite3");
        let database = std::rc::Rc::new(Database::open(&path).expect("database"));
        let group = GroupId::new();
        let fixture = group_fixture_for(database.clone(), group);
        let presentation =
            crate::encode_versioned(&lettuce_characters::ChatAppearanceV1::default(), 1)
                .expect("presentation");
        database.connection().expect("connection").execute(
            "INSERT INTO groups(id,status,name,normalized_name,chat_mode,persona_selection_kind,persona_id,speaker_selection,memory_policy,disable_character_lorebooks,group_conversation_prompt_id,group_roleplay_prompt_id,presentation_json,background_asset_id,background_blob_kind,starting_scene_id,revision,created_at,updated_at) VALUES (?1,'active','Group','group','conversation','inherit',NULL,'round_robin','manual',0,NULL,NULL,?2,NULL,'image',NULL,1,1,1)",
            params![group.to_string(), presentation],
        ).expect("group");
        database.connection().expect("connection").execute_batch(
            "CREATE TEMP TRIGGER fail_group_receipt BEFORE INSERT ON api_operation_receipts BEGIN SELECT RAISE(ABORT,'fault'); END;",
        ).expect("fault");
        assert!(matches!(
            database.purge_library_operation(
                crate::LibraryKind::Group,
                &group.to_string(),
                Revision::INITIAL,
                "delete",
                "digest",
                TimestampMillis::new(20)
            ),
            Err(crate::PurgeError::Storage { .. })
        ));
        assert!(ConversationReader::get(database.as_ref(), fixture.conversation_id).is_ok());
        assert!(
            lettuce_characters::GroupRepository::get(database.as_ref(), group)
                .expect("group")
                .is_some()
        );
        assert!(
            database
                .lookup_api_operation("group_delete", "delete")
                .expect("receipt")
                .is_none()
        );
        database
            .connection()
            .expect("connection")
            .execute_batch("DROP TRIGGER fail_group_receipt")
            .expect("clear fault");
        assert_eq!(
            database.purge_library_operation(
                crate::LibraryKind::Group,
                &group.to_string(),
                Revision::new(2),
                "stale",
                "digest",
                TimestampMillis::new(20)
            ),
            Err(crate::PurgeError::Conflict)
        );
        database
            .purge_library_operation(
                crate::LibraryKind::Group,
                &group.to_string(),
                Revision::INITIAL,
                "delete",
                "digest",
                TimestampMillis::new(20),
            )
            .expect("delete");
        assert!(matches!(
            ConversationReader::get(database.as_ref(), fixture.conversation_id),
            Err(ConversationRepositoryError::NotFound)
        ));
        drop(fixture);
        drop(database);
        let database = Database::open(&path).expect("reopen");
        database
            .purge_library_operation(
                crate::LibraryKind::Group,
                &group.to_string(),
                Revision::INITIAL,
                "delete",
                "digest",
                TimestampMillis::new(21),
            )
            .expect("replay");
        assert_eq!(
            database.purge_library_operation(
                crate::LibraryKind::Group,
                &group.to_string(),
                Revision::INITIAL,
                "delete",
                "changed",
                TimestampMillis::new(21)
            ),
            Err(crate::PurgeError::Conflict)
        );
        drop(database);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn group_purge_process_exit_keeps_the_group_chat_and_receipt_atomic() {
        let root =
            std::env::temp_dir().join(format!("slice5-group-crash-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).expect("directory");
        let path = root.join("library.sqlite3");
        let database = std::rc::Rc::new(Database::open(&path).expect("database"));
        let group = GroupId::new();
        let fixture = group_fixture_for(database.clone(), group);
        let chat = fixture.conversation_id;
        let presentation =
            crate::encode_versioned(&lettuce_characters::ChatAppearanceV1::default(), 1)
                .expect("presentation");
        database.connection().expect("lock").execute("INSERT INTO groups(id,status,name,normalized_name,chat_mode,persona_selection_kind,speaker_selection,memory_policy,disable_character_lorebooks,presentation_json,background_blob_kind,revision,created_at,updated_at) VALUES (?1,'active','Group','group','conversation','inherit','round_robin','manual',0,?2,'image',1,1,1)", params![group.to_string(), presentation]).expect("group");
        drop(fixture);
        drop(database);
        let output = std::process::Command::new(std::env::current_exe().expect("executable"))
            .args([
                "--exact",
                "conversation::conversation_mutations::tests::group_purge_crash_child",
            ])
            .env("LETTUCE_GROUP_PURGE_CRASH_DATABASE", &path)
            .env("LETTUCE_GROUP_PURGE_CRASH_ID", group.to_string())
            .output()
            .expect("child");
        assert_eq!(
            output.status.code(),
            Some(77),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let database = Database::open(&path).expect("reopen");
        assert!(
            lettuce_characters::GroupRepository::get(&database, group)
                .expect("group")
                .is_some()
        );
        assert!(ConversationReader::get(&database, chat).is_ok());
        assert!(
            database
                .lookup_api_operation("group_delete", "crash")
                .expect("receipt")
                .is_none()
        );
        database
            .purge_library_operation(
                crate::LibraryKind::Group,
                &group.to_string(),
                Revision::INITIAL,
                "crash",
                "digest",
                TimestampMillis::new(20),
            )
            .expect("retry");
        drop(database);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn group_purge_crash_child() {
        let Some(path) = std::env::var_os("LETTUCE_GROUP_PURGE_CRASH_DATABASE") else {
            return;
        };
        let group: GroupId = std::env::var("LETTUCE_GROUP_PURGE_CRASH_ID")
            .expect("id")
            .parse()
            .expect("group id");
        let database = Database::open(path).expect("database");
        {
            let connection = database.connection().expect("lock");
            connection
                .create_scalar_function(
                    "crash_group_purge",
                    0,
                    rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                    |_| -> rusqlite::Result<i64> {
                        std::process::exit(77);
                    },
                )
                .expect("crash function");
            connection.execute_batch("CREATE TEMP TRIGGER crash_group_receipt BEFORE INSERT ON api_operation_receipts BEGIN SELECT crash_group_purge(); END;").expect("crash trigger");
        }
        database
            .purge_library_operation(
                crate::LibraryKind::Group,
                &group.to_string(),
                Revision::INITIAL,
                "crash",
                "digest",
                TimestampMillis::new(20),
            )
            .expect("purge");
        panic!("crash hook was not reached");
    }

    fn group_fixture_on(database: std::rc::Rc<Database>) -> Fixture {
        group_fixture_for(database, GroupId::new())
    }

    fn group_fixture_for(database: std::rc::Rc<Database>, group_id: GroupId) -> Fixture {
        let conversation_id = ConversationId::new();
        let first_character = CharacterId::new();
        let second_character = CharacterId::new();
        let (group_ref, group_draft) = artifact(SnapshotSource::Group(group_id), b"group");
        let (first_ref, first_draft) =
            artifact(SnapshotSource::Character(first_character), b"first");
        let (second_ref, second_draft) =
            artifact(SnapshotSource::Character(second_character), b"second");
        let user_participant = ConversationParticipantId::new();
        let first_participant = ConversationParticipantId::new();
        let second_participant = ConversationParticipantId::new();
        let member = |snapshot_ref: ProtectedSnapshotRef,
                      source_id: CharacterId,
                      name: &str,
                      ordinal: u32| GroupMemberLaunchSnapshot {
            character: CharacterLaunchSnapshot {
                snapshot_ref,
                source_id,
                source_revision: Revision::INITIAL,
                name: name.into(),
                nickname: None,
            },
            ordinal,
            enabled: true,
            muted: false,
            model_override: SnapshotSelection::Disabled,
            lorebooks: SnapshotSelection::Explicit(Vec::new()),
            prompt: SnapshotSelection::Disabled,
        };
        let policy = |participant_id: ConversationParticipantId| GroupParticipantPolicySnapshot {
            participant_id,
            enabled: true,
            muted: false,
            model_override: SnapshotSelection::Disabled,
        };
        let plan = CreateConversationPlan {
            current_settings: None,
            conversation_id,
            title: "Group".into(),
            kind: ConversationKind::Group(GroupConversationDetails {
                format_version: 1,
                group: GroupLaunchSnapshot {
                    snapshot_ref: group_ref,
                    source_id: group_id,
                    source_revision: Revision::INITIAL,
                    name: "Cast".into(),
                    members: vec![
                        member(first_ref, first_character, "First", 0),
                        member(second_ref, second_character, "Second", 1),
                    ],
                    chat_mode: GroupChatModeSnapshot::Conversation,
                    speaker_selection: GroupSpeakerSelectionSnapshot::RoundRobin,
                    speaker_selection_model: None,
                    memory: SnapshotSelection::Disabled,
                    disable_character_lorebook: false,
                    persona: SnapshotSelection::Disabled,
                    scene: SnapshotSelection::Disabled,
                    prompt: SnapshotSelection::Disabled,
                    lorebooks: SnapshotSelection::Explicit(Vec::new()),
                    model: SnapshotSelection::Disabled,
                },
                initial_participant_policy: GroupParticipantPolicyDocument {
                    members: vec![policy(first_participant), policy(second_participant)],
                    revision: Revision::INITIAL,
                    created_at: TimestampMillis::new(10),
                    updated_at: TimestampMillis::new(10),
                },
            }),
            participants: vec![
                participant(
                    user_participant,
                    ParticipantRole::User,
                    0,
                    ParticipantSource::User,
                    "User",
                ),
                participant(
                    first_participant,
                    ParticipantRole::Character,
                    1,
                    ParticipantSource::Character(first_character),
                    "First",
                ),
                participant(
                    second_participant,
                    ParticipantRole::Character,
                    2,
                    ParticipantSource::Character(second_character),
                    "Second",
                ),
            ],
            initial_timeline: InitialTimelineDraft {
                format_version: 1,
                entries: Vec::new(),
            },
            operation: token("create-group", "ab"),
        };
        let revision = launch(
            &database,
            plan,
            vec![group_draft, first_draft, second_draft],
        );
        let branch_id = ConversationReader::get(database.as_ref(), conversation_id)
            .expect("aggregate")
            .conversation
            .active_branch_id;
        Fixture {
            database,
            conversation_id,
            branch_id,
            user_participant,
            characters: vec![first_participant, second_participant],
            revision,
        }
    }

    fn send_command(
        fixture: &Fixture,
        key: &str,
        digest: &str,
        parts: Vec<MessagePart>,
    ) -> SendConversation {
        SendConversation {
            conversation_id: fixture.conversation_id,
            branch_id: fixture.branch_id,
            expected_revision: fixture.revision,
            operation: token(key, digest),
            message: MessageDraft {
                role: MessageRole::User,
                author_participant_id: Some(fixture.user_participant),
                parts,
                visibility: MessageVisibility::Visible,
                pinned: false,
                scene_edited: false,
            },
            swap_roles: false,
        }
    }

    fn speaker_decision(
        participant_id: ConversationParticipantId,
        method: SpeakerDecisionMethod,
    ) -> SelectedSpeakerDecision {
        SelectedSpeakerDecision {
            participant_id,
            method,
            fallback: SpeakerFallback::None,
            reference: None,
            rationale_summary: None,
            decision_model: None,
            usage_event_id: None,
        }
    }

    fn resolve_speaker_command(
        fixture: &Fixture,
        turn_id: GenerationTurnId,
        expected_turn_revision: Revision,
        participant_id: ConversationParticipantId,
        method: SpeakerDecisionMethod,
        key: &str,
    ) -> ResolveGroupSpeaker {
        ResolveGroupSpeaker {
            conversation_id: fixture.conversation_id,
            turn_id,
            expected_turn_revision,
            operation: token(key, "cd"),
            selected_speaker: speaker_decision(participant_id, method),
        }
    }

    fn group_selecting_turn(fixture: &Fixture, key: &str) -> (GenerationTurn, Revision) {
        let started = fixture
            .database
            .begin_send(
                &send_command(fixture, key, "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("group send");
        let revision = drive(
            fixture,
            started.value.turn.id,
            started.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::SelectingSpeaker,
            ],
            &format!("drive-{key}"),
            21,
        );
        (started.value.turn, revision)
    }

    fn text(value: &str) -> Vec<MessagePart> {
        vec![MessagePart::Text { text: value.into() }]
    }

    fn stage_media_asset(database: &Database, seed: &str) -> AssetId {
        let asset_id = AssetId::new();
        let blob_id = MediaBlobId::new();
        let connection = database.connection().expect("connection");
        connection
            .execute(
                "INSERT INTO media_blobs (id, content_hash, kind, mime_type, byte_size, width, height, duration_ms, validation_version, state, created_at, updated_at) VALUES (?1, ?2, 'image', 'image/png', 4, NULL, NULL, NULL, 1, 'ready', 1, 1)",
                params![blob_id.to_string(), seed.repeat(32)],
            )
            .expect("blob");
        connection
            .execute(
                "INSERT INTO media_assets (id, blob_id, blob_kind, kind, origin, retention, expires_at, provenance_json, revision, created_at, updated_at) VALUES (?1, ?2, 'image', 'message_image', 'upload', 'persistent', NULL, '{\"format_version\":1}', 1, 1, 1)",
                params![asset_id.to_string(), blob_id.to_string()],
            )
            .expect("asset");
        asset_id
    }

    fn next_checkpoint_sequence(
        fixture: &Fixture,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
    ) -> u64 {
        let value: i64 = fixture
            .database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT COALESCE(max(sequence), 0) + 1 FROM generation_checkpoints WHERE conversation_id = ?1 AND turn_id = ?2 AND attempt_id = ?3",
                params![
                    fixture.conversation_id.to_string(),
                    turn_id.to_string(),
                    attempt_id.to_string(),
                ],
                |row| row.get(0),
            )
            .expect("sequence");
        u64::try_from(value).expect("sequence")
    }

    fn attempt_job(
        fixture: &Fixture,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
    ) -> Option<JobId> {
        fixture
            .database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT job_id FROM generation_attempts WHERE conversation_id = ?1 AND turn_id = ?2 AND id = ?3",
                params![
                    fixture.conversation_id.to_string(),
                    turn_id.to_string(),
                    attempt_id.to_string(),
                ],
                |row| row.get::<_, Option<String>>(0),
            )
            .expect("attempt")
            .map(|value| value.parse().expect("job id"))
    }

    /// Walks a live turn through real stage checkpoints, continuing the
    /// attempt's own sequence and carrying whatever job it has attached.
    fn drive(
        fixture: &Fixture,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        stages: &[GenerationTurnStatus],
        key: &str,
        now: i64,
    ) -> Revision {
        let mut revision = turn_revision(fixture, turn_id);
        let job_id = attempt_job(fixture, turn_id, attempt_id);
        for status in stages {
            let sequence = next_checkpoint_sequence(fixture, turn_id, attempt_id);
            revision = fixture
                .database
                .append_event(
                    turn_id,
                    revision,
                    &token(&format!("{key}-{sequence}"), "cd"),
                    GenerationCheckpointEnvelope {
                        turn_id,
                        attempt_id,
                        job_id,
                        correlation_id: None,
                        sequence,
                        event: GenerationCheckpointEvent::Stage { status: *status },
                    },
                    TimestampMillis::new(now + i64::try_from(sequence).expect("sequence")),
                )
                .expect("stage checkpoint")
                .value
                .revision;
        }
        revision
    }

    fn settle_failed(fixture: &Fixture, turn: &GenerationTurn, now: i64) {
        let attempt_id = turn.attempts.first().expect("attempt").id;
        let revision = drive(
            fixture,
            turn.id,
            attempt_id,
            &[GenerationTurnStatus::Preparing],
            &format!("drive-fail-{}", turn.id),
            now,
        );
        fixture
            .database
            .fail_generation(
                turn.id,
                attempt_id,
                conversation_revision(fixture),
                revision,
                &token(&format!("fail-{}", turn.id), "cd"),
                GenerationFailureCode::Internal,
                UsageEventId::new(),
                TimestampMillis::new(now + 50),
            )
            .expect("fail");
    }

    fn settle_cancelled(fixture: &Fixture, turn: &GenerationTurn, now: i64) {
        let attempt_id = turn.attempts.first().expect("attempt").id;
        let requested = fixture
            .database
            .request_cancellation(
                &CancelGeneration {
                    conversation_id: fixture.conversation_id,
                    turn_id: turn.id,
                    attempt_id,
                    expected_revision: conversation_revision(fixture),
                    expected_turn_revision: turn_revision(fixture, turn.id),
                    operation: token(&format!("cancel-{}", turn.id), "cd"),
                },
                TimestampMillis::new(now),
            )
            .expect("request cancellation");
        fixture
            .database
            .settle_cancellation(
                &SettleCancellation {
                    conversation_id: fixture.conversation_id,
                    turn_id: turn.id,
                    attempt_id,
                    expected_revision: conversation_revision(fixture),
                    expected_turn_revision: requested.value.revision,
                    operation: token(&format!("settle-{}", turn.id), "cd"),
                    usage_event_id: UsageEventId::new(),
                },
                TimestampMillis::new(now + 1),
            )
            .expect("settle cancellation");
    }

    fn finalization_draft(parts: Vec<MessagePart>, ordinal: u16) -> FinalizationDraft {
        FinalizationDraft {
            parts,
            ordinal,
            model: model_snapshot(),
            replay: None,
            outcome: GenerationCheckpointEvent::Completed,
            scene_follow_up: None,
        }
    }

    /// Stores the model snapshots `model_snapshot` references but never
    /// persists, so the fixture exports like a live conversation.
    pub(crate) fn store_fixture_model_snapshots(database: &Database) {
        let graph = lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(database)
            .expect("export graph");
        let mut connection = database.connection().expect("connection");
        let transaction = connection.transaction().expect("transaction");
        for descriptor in
            lettuce_transfer::provider_backup_artifact_requirements(&graph).expect("artifacts")
        {
            if let lettuce_conversations::TrustedArtifactDescriptor::Snapshot(reference) =
                &descriptor
                && matches!(reference.source, SnapshotSource::Model(_))
            {
                let _ =
                    crate::conversation::conversation_artifact_adapter::insert_trusted_artifact_in(
                        &transaction,
                        &descriptor,
                        b"model",
                        TimestampMillis::new(1),
                    );
            }
        }
        transaction.commit().expect("commit");
    }

    fn recorded_usage(
        fixture: &Fixture,
        turn_id: GenerationTurnId,
        attempt_id: GenerationAttemptId,
        at: i64,
    ) -> UsageEventId {
        lettuce_usage::UsageLedger::record(
            fixture.database.as_ref(),
            lettuce_conversations::UsageRecord {
                snapshot: None,
                turn_id,
                attempt_id,
                outcome: lettuce_conversations::UsageOutcome::Succeeded,
                usage: lettuce_conversations::UsageCounters::Unavailable(
                    lettuce_conversations::UsageUnavailableReason::ProviderOmitted,
                ),
                model_profile_id: None,
                model_revision: None,
                provider_account_id: None,
                provider_account_revision: None,
                recorded_at: TimestampMillis::new(at),
            },
        )
        .expect("record usage")
        .id
    }

    /// Drives a live turn to running and finalizes it through the real port.
    fn settle_succeeded(
        fixture: &Fixture,
        turn: &GenerationTurn,
        now: i64,
    ) -> (MessageId, MessageCandidateId) {
        let attempt_id = turn.attempts.first().expect("attempt").id;
        let revision = drive(
            fixture,
            turn.id,
            attempt_id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            &format!("drive-ok-{}", turn.id),
            now,
        );

        let finalized = fixture
            .database
            .finalize_generation(
                turn.id,
                attempt_id,
                conversation_revision(fixture),
                revision,
                &token(&format!("finalize-{}", turn.id), "cd"),
                finalization_draft(text("generated"), 0),
                recorded_usage(fixture, turn.id, attempt_id, now + 50),
                TimestampMillis::new(now + 50),
            )
            .expect("finalize");
        (
            finalized.value.assistant_message.id,
            finalized.value.candidate.id,
        )
    }

    fn scalar<T: rusqlite::types::FromSql>(database: &Database, sql: &str, id: &str) -> T {
        database
            .connection()
            .expect("connection")
            .query_row(sql, [id], |row| row.get(0))
            .expect("scalar")
    }

    fn conversation_revision(fixture: &Fixture) -> Revision {
        ConversationReader::get(fixture.database.as_ref(), fixture.conversation_id)
            .expect("aggregate")
            .conversation
            .revision
    }

    fn turn_status(fixture: &Fixture, turn_id: GenerationTurnId) -> GenerationTurnStatus {
        let value: String = fixture
            .database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT status FROM conversation_turns WHERE conversation_id = ?1 AND id = ?2",
                params![fixture.conversation_id.to_string(), turn_id.to_string()],
                |row| row.get(0),
            )
            .expect("turn status");
        conversation_query::generation_status(&value).expect("status")
    }

    fn turn_revision(fixture: &Fixture, turn_id: GenerationTurnId) -> Revision {
        let value: i64 = fixture
            .database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT revision FROM conversation_turns WHERE conversation_id = ?1 AND id = ?2",
                params![fixture.conversation_id.to_string(), turn_id.to_string()],
                |row| row.get(0),
            )
            .expect("turn revision");
        Revision::new(u64::try_from(value).expect("revision"))
    }

    fn turn_intent(fixture: &Fixture, turn_id: GenerationTurnId) -> Vec<Option<String>> {
        fixture
            .database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT branch_id, operation, input_kind, user_message_id, head_message_id, candidate_message_id, candidate_id, target_kind, target_message_id, target_parent_message_id, target_prior_candidate_id, guidance, requested_model_override_json, forced_speaker_participant_id, CAST(swap_roles AS TEXT) FROM conversation_turns WHERE conversation_id = ?1 AND id = ?2",
                params![fixture.conversation_id.to_string(), turn_id.to_string()],
                |row| (0..15).map(|index| row.get(index)).collect(),
            )
            .expect("turn intent")
    }

    #[test]
    fn send_commits_the_user_message_and_opens_one_attempt() {
        let fixture = direct_fixture();
        let asset_id = stage_media_asset(&fixture.database, "ab");
        let parts = vec![
            MessagePart::Text {
                text: "hello".into(),
            },
            MessagePart::MediaAsset {
                asset_id,
                role: lettuce_conversations::MediaAssetRole::Inline,
            },
        ];
        let command = send_command(&fixture, "send-one", "cd", parts);
        let result = fixture
            .database
            .begin_send(&command, TimestampMillis::new(20))
            .expect("send");

        assert_eq!(result.value.turn.operation, GenerationOperation::Send);
        assert_eq!(result.value.turn.status, GenerationTurnStatus::Created);
        assert_eq!(result.value.turn.revision, Revision::INITIAL);
        assert_eq!(result.value.turn.attempts.len(), 1);
        assert_eq!(result.value.attempt.ordinal, 0);
        assert_eq!(result.value.attempt.parent_attempt_id, None);
        assert_eq!(result.value.attempt.job_id, None);
        assert_eq!(
            result.value.attempt.job_idempotency_key,
            attempt_job_idempotency_key(result.value.turn.id, result.value.attempt.id)
        );
        assert_eq!(result.value.conversation.revision, Revision::new(2));
        assert_eq!(result.operation.kind, OperationKind::Send);

        let GenerationInput::UserMessage { message_id } = result.value.turn.input else {
            panic!("expected a user-message input");
        };
        let GenerationTarget::NewAssistant {
            message_id: target_message_id,
            parent_message_id,
        } = result.value.turn.target
        else {
            panic!("expected a new assistant target");
        };
        assert_eq!(parent_message_id, Some(message_id));
        assert_ne!(target_message_id, message_id);
        let target_exists: bool = scalar(
            &fixture.database,
            "SELECT EXISTS(SELECT 1 FROM conversation_messages WHERE id = ?1)",
            &target_message_id.to_string(),
        );
        assert!(!target_exists);

        assert_eq!(result.outbox.len(), 1);
        assert_eq!(result.outbox[0].sequence, 2);
        assert_eq!(result.outbox[0].conversation_revision, Revision::new(2));
        let lettuce_conversations::ConversationOutboxEvent::MessageCommitted {
            message_id: committed,
            revision_id,
            candidate_id,
            ..
        } = &result.outbox[0].event
        else {
            panic!("expected a message-committed event");
        };
        assert_eq!(*committed, message_id);
        assert!(revision_id.is_some());
        assert_eq!(*candidate_id, None);

        let stored_key: String = scalar(
            &fixture.database,
            "SELECT idempotency_key FROM conversation_turns WHERE id = ?1",
            &result.value.turn.id.to_string(),
        );
        assert_eq!(stored_key, "send.send-one");
        let ordinal: i64 = scalar(
            &fixture.database,
            "SELECT timeline_ordinal FROM conversation_messages WHERE id = ?1",
            &message_id.to_string(),
        );
        assert_eq!(ordinal, 1);
        let next_ordinal: i64 = scalar(
            &fixture.database,
            "SELECT next_timeline_ordinal FROM conversations WHERE id = ?1",
            &fixture.conversation_id.to_string(),
        );
        assert_eq!(next_ordinal, 2);
        let head: Option<String> = scalar(
            &fixture.database,
            "SELECT head_message_id FROM conversation_branches WHERE id = ?1",
            &fixture.branch_id.to_string(),
        );
        assert_eq!(head, Some(message_id.to_string()));
        let media_refs: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM revision_media_refs WHERE conversation_id = ?1 AND part_ordinal = 1 AND state = 'active'",
            &fixture.conversation_id.to_string(),
        );
        assert_eq!(media_refs, 1);

        let timeline = ConversationReader::timeline_page(
            fixture.database.as_ref(),
            fixture.conversation_id,
            fixture.branch_id,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(20),
            },
        )
        .expect("timeline");
        assert_eq!(timeline.items.len(), 1);
        assert_eq!(timeline.items[0].message.id, message_id);
        assert_eq!(
            timeline.items[0]
                .active_revision
                .as_ref()
                .expect("revision")
                .parts,
            command.message.parts
        );
    }

    #[test]
    fn advance_turn_rejects_illegal_transition_without_sql_trigger() {
        let fixture = direct_fixture();
        let started = fixture
            .database
            .begin_send(
                &send_command(&fixture, "illegal-transition", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let turn_id = started.value.turn.id;
        let before_revision = turn_revision(&fixture, turn_id);
        let mut connection = fixture.database.connection().expect("connection");
        let transaction = connection.transaction().expect("transaction");
        transaction
            .execute_batch("DROP TRIGGER conversation_turn_status_transition")
            .expect("drop transition trigger");

        let error = advance_turn(
            &transaction,
            fixture.conversation_id,
            turn_id,
            Some(GenerationTurnStatus::Running),
            TimestampMillis::new(21),
        )
        .expect_err("created cannot advance directly to running");

        assert_eq!(error, ConversationRepositoryError::Conflict);
        let (status, revision): (String, i64) = transaction
            .query_row(
                "SELECT status, revision FROM conversation_turns WHERE conversation_id = ?1 AND id = ?2",
                params![fixture.conversation_id.to_string(), turn_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("turn state");
        assert_eq!(status, "created");
        assert_eq!(
            revision,
            i64::try_from(before_revision.get()).expect("revision")
        );
    }

    #[test]
    fn send_hook_failure_rolls_back_message_turn_attempt_and_operation() {
        let fixture = direct_fixture();
        let command = send_command(&fixture, "send-hook-failure", "cd", text("hello"));
        let result = begin_send_with_hook(
            fixture.database.as_ref(),
            &command,
            TimestampMillis::new(20),
            |_, _, _| {
                Err(ConversationRepositoryError::Storage {
                    reason: "injected failure".to_owned(),
                })
            },
        );
        assert!(matches!(
            result,
            Err(ConversationRepositoryError::Storage { .. })
        ));
        assert_eq!(conversation_revision(&fixture), Revision::INITIAL);

        let connection = fixture.database.connection().expect("connection");
        for (table, expected) in [
            ("conversation_messages", 0),
            ("conversation_message_revisions", 0),
            ("conversation_turns", 0),
            ("generation_attempts", 0),
            ("conversation_operations", 1),
            ("conversation_outbox", 1),
        ] {
            let count: i64 = connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count");
            assert_eq!(count, expected, "unexpected rows in {table}");
        }
    }

    #[test]
    fn a_send_naming_a_missing_asset_is_an_invalid_media_reference_and_writes_no_message() {
        let fixture = direct_fixture();
        let command = send_command(
            &fixture,
            "send-missing-asset",
            "cd",
            vec![MessagePart::MediaAsset {
                asset_id: AssetId::new(),
                role: lettuce_conversations::MediaAssetRole::Attachment,
            }],
        );
        let result = begin_send_with_hook(
            fixture.database.as_ref(),
            &command,
            TimestampMillis::new(20),
            |_, _, _| Ok(()),
        );
        assert_eq!(
            result,
            Err(ConversationRepositoryError::Invalid(
                lettuce_conversations::ValidationError::InvalidReference { field: "media" }
            ))
        );
        let connection = fixture.database.connection().expect("connection");
        for table in [
            "conversation_messages",
            "conversation_message_revisions",
            "revision_media_refs",
            "conversation_turns",
        ] {
            let count: i64 = connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count");
            assert_eq!(count, 0, "unexpected rows in {table}");
        }
    }

    #[test]
    fn send_replays_on_its_token_and_conflicts_on_a_changed_digest() {
        let fixture = direct_fixture();
        let command = send_command(&fixture, "send-replay", "cd", text("hello"));
        let first = fixture
            .database
            .begin_send(&command, TimestampMillis::new(20))
            .expect("send");
        let replay = fixture
            .database
            .begin_send(&command, TimestampMillis::new(30))
            .expect("replay");
        assert_eq!(replay.operation, first.operation);
        assert_eq!(replay.outbox, first.outbox);
        assert_eq!(replay.value.turn.id, first.value.turn.id);
        let messages: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM conversation_messages WHERE conversation_id = ?1",
            &fixture.conversation_id.to_string(),
        );
        assert_eq!(messages, 1);
        assert_eq!(conversation_revision(&fixture), Revision::new(2));

        let mut changed = send_command(&fixture, "send-replay", "ef", text("hello"));
        changed.expected_revision = Revision::new(2);
        assert_eq!(
            fixture
                .database
                .begin_send(&changed, TimestampMillis::new(40)),
            Err(ConversationRepositoryError::Conflict)
        );
    }

    #[test]
    fn send_rejects_stale_revisions_foreign_branches_and_tombstoned_conversations() {
        let fixture = direct_fixture();
        let mut stale = send_command(&fixture, "send-stale", "cd", text("hello"));
        stale.expected_revision = Revision::new(9);
        assert_eq!(
            fixture
                .database
                .begin_send(&stale, TimestampMillis::new(20)),
            Err(ConversationRepositoryError::StaleRevision {
                expected: Revision::new(9),
                actual: Revision::INITIAL,
            })
        );

        let mut foreign = send_command(&fixture, "send-branch", "cd", text("hello"));
        foreign.branch_id = ConversationBranchId::new();
        assert_eq!(
            fixture
                .database
                .begin_send(&foreign, TimestampMillis::new(21)),
            Err(ConversationRepositoryError::Conflict)
        );

        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversations SET lifecycle = 'archived' WHERE id = ?1",
                [fixture.conversation_id.to_string()],
            )
            .expect("archive");
        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversations SET lifecycle = 'tombstoned' WHERE id = ?1",
                [fixture.conversation_id.to_string()],
            )
            .expect("tombstone");
        let tombstoned = send_command(&fixture, "send-tombstoned", "cd", text("hello"));
        assert_eq!(
            fixture
                .database
                .begin_send(&tombstoned, TimestampMillis::new(22)),
            Err(ConversationRepositoryError::Conflict)
        );
        let turns: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM conversation_turns WHERE conversation_id = ?1",
            &fixture.conversation_id.to_string(),
        );
        assert_eq!(turns, 0);
    }

    #[test]
    fn a_conversation_holds_at_most_one_live_turn() {
        let mut fixture = direct_fixture();
        let first = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-live-one", "cd", text("first")),
                TimestampMillis::new(20),
            )
            .expect("first send");
        fixture.revision = first.value.conversation.revision;

        assert_eq!(
            fixture.database.begin_send(
                &send_command(&fixture, "send-live-two", "cd", text("second")),
                TimestampMillis::new(21)
            ),
            Err(ConversationRepositoryError::Conflict)
        );

        settle_failed(&fixture, &first.value.turn, 22);
        fixture.revision = conversation_revision(&fixture);
        let second = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-live-two", "cd", text("second")),
                TimestampMillis::new(23),
            )
            .expect("second send");
        assert_ne!(second.value.turn.id, first.value.turn.id);
        let ordinals: Vec<i64> = fixture
            .database
            .connection()
            .expect("connection")
            .prepare("SELECT timeline_ordinal FROM conversation_messages WHERE conversation_id = ?1 ORDER BY timeline_ordinal")
            .expect("statement")
            .query_map([fixture.conversation_id.to_string()], |row| row.get(0))
            .expect("ordinals")
            .collect::<rusqlite::Result<_>>()
            .expect("ordinals");
        assert_eq!(ordinals, vec![1, 2]);
    }

    #[test]
    fn continue_requires_a_branch_head() {
        let mut fixture = direct_fixture();
        let empty = ContinueConversation {
            conversation_id: fixture.conversation_id,
            branch_id: fixture.branch_id,
            expected_revision: fixture.revision,
            forced_speaker: None,
            swap_roles: false,
            operation: token("continue-empty", "cd"),
        };
        assert_eq!(
            fixture
                .database
                .begin_continue(&empty, TimestampMillis::new(20)),
            Err(ConversationRepositoryError::Conflict)
        );

        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-before-continue", "cd", text("hello")),
                TimestampMillis::new(21),
            )
            .expect("send");
        settle_failed(&fixture, &send.value.turn, 22);
        fixture.revision = conversation_revision(&fixture);
        let command = ContinueConversation {
            conversation_id: fixture.conversation_id,
            branch_id: fixture.branch_id,
            expected_revision: fixture.revision,
            forced_speaker: None,
            swap_roles: false,
            operation: token("continue-head", "cd"),
        };
        let result = fixture
            .database
            .begin_continue(&command, TimestampMillis::new(23))
            .expect("continue");
        let GenerationInput::UserMessage { message_id } = send.value.turn.input else {
            panic!("expected a user-message input");
        };
        assert_eq!(
            result.value.turn.input,
            GenerationInput::ExistingHead {
                head_message_id: message_id
            }
        );
        assert_eq!(result.value.turn.operation, GenerationOperation::Continue);
        assert_eq!(result.value.turn.guidance, None);
        assert_eq!(result.value.turn.requested_model_override, None);
        assert!(result.outbox.is_empty());
        let messages: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM conversation_messages WHERE conversation_id = ?1",
            &fixture.conversation_id.to_string(),
        );
        assert_eq!(messages, 1);
    }

    #[test]
    fn regenerate_enforces_the_target_candidate_context() {
        let mut fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-before-regenerate", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let (message_id, candidate_id) = settle_succeeded(&fixture, &send.value.turn, 21);
        fixture.revision = conversation_revision(&fixture);
        let source_revision = turn_revision(&fixture, send.value.turn.id);

        let mut command = RegenerateCandidate {
            conversation_id: fixture.conversation_id,
            branch_id: fixture.branch_id,
            message_id,
            turn_id: send.value.turn.id,
            expected_revision: fixture.revision,
            expected_turn_revision: source_revision,
            operation: token("regenerate-wrong", "cd"),
            active_candidate_id: MessageCandidateId::new(),
            guidance: Some("more detail".into()),
            model_override: Some(model_snapshot()),
            forced_speaker: None,
            swap_roles: false,
        };
        assert_eq!(
            fixture
                .database
                .begin_regenerate(&command, TimestampMillis::new(22)),
            Err(ConversationRepositoryError::Conflict),
            "an unknown candidate is not owned by the source turn"
        );

        command.operation = token("regenerate-blank", "cd");
        command.active_candidate_id = candidate_id;
        command.guidance = Some("   ".into());
        assert!(matches!(
            fixture
                .database
                .begin_regenerate(&command, TimestampMillis::new(22)),
            Err(ConversationRepositoryError::Invalid(_))
        ));
        command.guidance = Some("more detail".into());

        command.operation = token("regenerate-speaker", "cd");
        command.forced_speaker = Some(fixture.characters[0]);
        assert_eq!(
            fixture
                .database
                .begin_regenerate(&command, TimestampMillis::new(22)),
            Err(invalid("generation_turn.direct_speaker"))
        );
        command.forced_speaker = None;

        command.operation = token("regenerate-ok", "cd");
        let result = fixture
            .database
            .begin_regenerate(&command, TimestampMillis::new(23))
            .expect("regenerate");
        assert_eq!(result.value.turn.operation, GenerationOperation::Regenerate);
        assert_eq!(
            result.value.turn.input,
            GenerationInput::ExistingCandidate {
                message_id,
                candidate_id
            }
        );
        assert_eq!(
            result.value.turn.target,
            GenerationTarget::ExistingCandidate {
                message_id,
                prior_candidate_id: candidate_id
            }
        );
        assert_eq!(result.value.turn.guidance.as_deref(), Some("more detail"));
        assert_eq!(
            result.value.turn.requested_model_override,
            command.model_override
        );
        assert!(result.outbox.is_empty());
        assert_eq!(
            turn_revision(&fixture, send.value.turn.id),
            source_revision,
            "the source turn is untouched"
        );

        let stale = RegenerateCandidate {
            expected_revision: result.value.conversation.revision,
            operation: token("regenerate-stale", "cd"),
            ..command
        };
        assert_eq!(
            fixture
                .database
                .begin_regenerate(&stale, TimestampMillis::new(24)),
            Err(ConversationRepositoryError::Conflict),
            "the regenerate turn is still live"
        );
    }

    #[test]
    fn retry_copies_the_source_intent_and_refuses_a_settled_success() {
        let mut fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "shared-key", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        settle_failed(&fixture, &send.value.turn, 21);
        fixture.revision = conversation_revision(&fixture);
        let command = RetryGeneration {
            conversation_id: fixture.conversation_id,
            branch_id: fixture.branch_id,
            turn_id: send.value.turn.id,
            expected_revision: fixture.revision,
            expected_turn_revision: turn_revision(&fixture, send.value.turn.id),
            operation: token("shared-key", "cd"),
        };
        let result = fixture
            .database
            .begin_retry(&command, TimestampMillis::new(22))
            .expect("retry");
        assert_eq!(result.value.turn.retry_of_turn_id, Some(send.value.turn.id));
        assert_eq!(result.value.turn.status, GenerationTurnStatus::Created);
        assert_eq!(result.value.turn.attempts.len(), 1);
        assert_eq!(
            turn_intent(&fixture, result.value.turn.id),
            turn_intent(&fixture, send.value.turn.id),
            "retry copies every intent column verbatim"
        );
        let keys: Vec<String> = fixture
            .database
            .connection()
            .expect("connection")
            .prepare("SELECT idempotency_key FROM conversation_turns WHERE conversation_id = ?1 ORDER BY idempotency_key")
            .expect("statement")
            .query_map([fixture.conversation_id.to_string()], |row| row.get(0))
            .expect("keys")
            .collect::<rusqlite::Result<_>>()
            .expect("keys");
        assert_eq!(
            keys,
            vec!["retry.shared-key".to_owned(), "send.shared-key".to_owned()]
        );

        settle_failed(&fixture, &result.value.turn, 23);
        let succeeded_send = fixture
            .database
            .begin_send(
                &SendConversation {
                    expected_revision: conversation_revision(&fixture),
                    operation: token("send-after-retry", "cd"),
                    ..send_command(&fixture, "unused", "cd", text("again"))
                },
                TimestampMillis::new(24),
            )
            .expect("second send");
        settle_succeeded(&fixture, &succeeded_send.value.turn, 25);
        let refused = RetryGeneration {
            conversation_id: fixture.conversation_id,
            branch_id: fixture.branch_id,
            turn_id: succeeded_send.value.turn.id,
            expected_revision: conversation_revision(&fixture),
            expected_turn_revision: turn_revision(&fixture, succeeded_send.value.turn.id),
            operation: token("retry-succeeded", "cd"),
        };
        assert_eq!(
            fixture
                .database
                .begin_retry(&refused, TimestampMillis::new(26)),
            Err(ConversationRepositoryError::Conflict)
        );
    }

    #[test]
    fn checkpoints_are_contiguous_and_drive_legal_transitions() {
        let fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-checkpoints", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let turn_id = send.value.turn.id;
        let attempt_id = send.value.attempt.id;
        assert_eq!(
            fixture
                .database
                .latest_checkpoint_sequence(turn_id, attempt_id)
                .expect("empty checkpoint sequence"),
            None
        );
        assert_eq!(
            fixture
                .database
                .latest_checkpoint_sequence(turn_id, GenerationAttemptId::new()),
            Err(ConversationRepositoryError::NotFound)
        );
        let envelope =
            |sequence: u64, event: GenerationCheckpointEvent| GenerationCheckpointEnvelope {
                turn_id,
                attempt_id,
                job_id: None,
                correlation_id: None,
                sequence,
                event,
            };

        let first = fixture
            .database
            .append_event(
                turn_id,
                Revision::INITIAL,
                &token("checkpoint-one", "cd"),
                envelope(
                    1,
                    GenerationCheckpointEvent::Stage {
                        status: GenerationTurnStatus::Preparing,
                    },
                ),
                TimestampMillis::new(21),
            )
            .expect("first checkpoint");
        assert_eq!(first.value.status, GenerationTurnStatus::Preparing);
        assert_eq!(first.value.revision, Revision::new(2));
        assert!(first.outbox.is_empty());
        assert_eq!(
            conversation_revision(&fixture),
            Revision::new(2),
            "checkpoints never bump the conversation revision"
        );

        let second = fixture
            .database
            .append_event(
                turn_id,
                Revision::new(2),
                &token("checkpoint-two", "cd"),
                envelope(2, GenerationCheckpointEvent::Progress { emitted_parts: 3 }),
                TimestampMillis::new(22),
            )
            .expect("second checkpoint");
        assert_eq!(second.value.status, GenerationTurnStatus::Preparing);
        assert_eq!(second.value.revision, Revision::new(3));
        assert_eq!(
            fixture
                .database
                .latest_checkpoint_sequence(turn_id, attempt_id)
                .expect("latest checkpoint sequence"),
            Some(2)
        );

        assert_eq!(
            fixture.database.append_event(
                turn_id,
                Revision::new(3),
                &token("checkpoint-gap", "cd"),
                envelope(4, GenerationCheckpointEvent::Progress { emitted_parts: 4 }),
                TimestampMillis::new(23),
            ),
            Err(ConversationRepositoryError::Conflict)
        );
        assert_eq!(
            fixture.database.append_event(
                turn_id,
                Revision::new(3),
                &token("checkpoint-illegal", "cd"),
                envelope(
                    3,
                    GenerationCheckpointEvent::Stage {
                        status: GenerationTurnStatus::Running,
                    },
                ),
                TimestampMillis::new(24),
            ),
            Err(ConversationRepositoryError::Conflict)
        );
        assert_eq!(turn_revision(&fixture, turn_id), Revision::new(3));
        assert_eq!(
            fixture.database.append_event(
                turn_id,
                Revision::new(3),
                &token("checkpoint-cancel", "cd"),
                envelope(
                    3,
                    GenerationCheckpointEvent::Stage {
                        status: GenerationTurnStatus::CancellationRequested,
                    },
                ),
                TimestampMillis::new(24),
            ),
            Err(ConversationRepositoryError::Conflict),
            "cancellation belongs to the cancellation mutations"
        );
        let checkpoints: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM generation_checkpoints WHERE turn_id = ?1",
            &turn_id.to_string(),
        );
        assert_eq!(checkpoints, 2);

        let mut sequence = 2;
        let mut revision = 3;
        for status in [
            GenerationTurnStatus::SelectingSpeaker,
            GenerationTurnStatus::ContextPrepared,
            GenerationTurnStatus::Running,
            GenerationTurnStatus::Finalizing,
        ] {
            sequence += 1;
            revision += 1;
            let step = fixture
                .database
                .append_event(
                    turn_id,
                    Revision::new(revision - 1),
                    &token(&format!("checkpoint-stage-{sequence}"), "cd"),
                    envelope(sequence, GenerationCheckpointEvent::Stage { status }),
                    TimestampMillis::new(24 + i64::try_from(sequence).expect("sequence")),
                )
                .expect("stage checkpoint");
            assert_eq!(step.value.status, status);
            assert_eq!(step.value.revision, Revision::new(revision));
        }

        assert_eq!(
            fixture.database.append_event(
                turn_id,
                Revision::new(99),
                &token("checkpoint-stale", "cd"),
                envelope(7, GenerationCheckpointEvent::Completed),
                TimestampMillis::new(35),
            ),
            Err(ConversationRepositoryError::StaleRevision {
                expected: Revision::new(99),
                actual: Revision::new(7),
            })
        );
        let unknown_turn = GenerationTurnId::new();
        assert_eq!(
            fixture.database.append_event(
                unknown_turn,
                Revision::INITIAL,
                &token("checkpoint-missing", "cd"),
                GenerationCheckpointEnvelope {
                    turn_id: unknown_turn,
                    attempt_id,
                    job_id: None,
                    correlation_id: None,
                    sequence: 1,
                    event: GenerationCheckpointEvent::Completed,
                },
                TimestampMillis::new(26),
            ),
            Err(ConversationRepositoryError::NotFound)
        );
        assert_eq!(
            fixture.database.append_event(
                turn_id,
                Revision::new(7),
                &token("checkpoint-foreign", "cd"),
                GenerationCheckpointEnvelope {
                    turn_id: unknown_turn,
                    attempt_id,
                    job_id: None,
                    correlation_id: None,
                    sequence: 7,
                    event: GenerationCheckpointEvent::Completed,
                },
                TimestampMillis::new(37),
            ),
            Err(invalid("checkpoint.turn_id"))
        );
    }

    #[test]
    fn latest_checkpoint_sequence_survives_reopen() {
        let path = std::env::temp_dir().join(format!(
            "lettuce-checkpoint-sequence-{}.db",
            ConversationId::new()
        ));
        let fixture = direct_fixture_on(std::rc::Rc::new(
            Database::open(&path).expect("file database"),
        ));
        let sent = fixture
            .database
            .begin_send(
                &send_command(&fixture, "sequence-reopen", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send")
            .value;
        fixture
            .database
            .append_event(
                sent.turn.id,
                sent.turn.revision,
                &token("sequence-progress", "cd"),
                GenerationCheckpointEnvelope {
                    turn_id: sent.turn.id,
                    attempt_id: sent.attempt.id,
                    job_id: None,
                    correlation_id: None,
                    sequence: 1,
                    event: GenerationCheckpointEvent::Progress { emitted_parts: 4 },
                },
                TimestampMillis::new(21),
            )
            .expect("progress checkpoint");
        let turn_id = sent.turn.id;
        let attempt_id = sent.attempt.id;
        drop(fixture);

        let reopened = Database::open(&path).expect("reopen database");
        assert_eq!(
            reopened
                .latest_checkpoint_sequence(turn_id, attempt_id)
                .expect("reopened checkpoint sequence"),
            Some(1)
        );
        drop(reopened);
        std::fs::remove_file(&path).expect("remove test database");
    }

    #[test]
    fn attach_job_is_exclusive_per_attempt_and_per_job() {
        let mut fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-attach", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        fixture.revision = send.value.conversation.revision;
        let job_id = JobId::new();
        let attach = |key: &str, job: JobId, revision: Revision| AttachAttemptJob {
            conversation_id: fixture.conversation_id,
            turn_id: send.value.turn.id,
            attempt_id: send.value.attempt.id,
            expected_revision: revision,
            expected_turn_revision: Revision::INITIAL,
            operation: token(key, "cd"),
            job_id: job,
        };

        let attached = fixture
            .database
            .attach_attempt_job(
                &attach("attach-one", job_id, fixture.revision),
                TimestampMillis::new(21),
            )
            .expect("attach");
        assert_eq!(attached.value.job_id, Some(job_id));
        assert_eq!(attached.value.id, send.value.attempt.id);
        assert!(attached.outbox.is_empty());
        assert_eq!(conversation_revision(&fixture), Revision::new(3));
        assert_eq!(
            turn_revision(&fixture, send.value.turn.id),
            Revision::INITIAL,
            "attaching a job leaves the turn revision alone"
        );

        assert_eq!(
            fixture.database.attach_attempt_job(
                &attach("attach-two", JobId::new(), Revision::new(3)),
                TimestampMillis::new(22)
            ),
            Err(ConversationRepositoryError::JobAlreadyAttached)
        );

        let mut other = direct_fixture_on(fixture.database.clone());
        let other_send = other
            .database
            .begin_send(
                &send_command(&other, "send-other", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("other send");
        other.revision = other_send.value.conversation.revision;

        let taken = AttachAttemptJob {
            conversation_id: other.conversation_id,
            turn_id: other_send.value.turn.id,
            attempt_id: other_send.value.attempt.id,
            expected_revision: other.revision,
            expected_turn_revision: Revision::INITIAL,
            operation: token("attach-taken", "cd"),
            job_id,
        };
        assert_eq!(
            other
                .database
                .attach_attempt_job(&taken, TimestampMillis::new(23)),
            Err(ConversationRepositoryError::JobInUse)
        );

        other
            .database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE generation_attempts SET status = 'running', started_at = 24 WHERE conversation_id = ?1 AND id = ?2",
                params![
                    other.conversation_id.to_string(),
                    other_send.value.attempt.id.to_string(),
                ],
            )
            .expect("running attempt");
        assert_eq!(
            other.database.attach_attempt_job(
                &AttachAttemptJob {
                    operation: token("attach-running", "cd"),
                    job_id: JobId::new(),
                    ..taken
                },
                TimestampMillis::new(25)
            ),
            Err(ConversationRepositoryError::Conflict)
        );
    }

    #[test]
    fn group_turns_honor_the_speaker_and_swap_role_contracts() {
        let mut fixture = group_fixture();
        let mut swapped = send_command(&fixture, "group-swap", "cd", text("hello"));
        swapped.swap_roles = true;
        assert_eq!(
            fixture
                .database
                .begin_send(&swapped, TimestampMillis::new(20)),
            Err(invalid("generation_turn.swap_roles"))
        );

        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "group-send", "cd", text("hello")),
                TimestampMillis::new(21),
            )
            .expect("group send");
        settle_cancelled(&fixture, &send.value.turn, 22);
        fixture.revision = conversation_revision(&fixture);
        let forced = fixture
            .database
            .begin_continue(
                &ContinueConversation {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    expected_revision: fixture.revision,
                    forced_speaker: Some(fixture.characters[1]),
                    swap_roles: false,
                    operation: token("group-continue", "cd"),
                },
                TimestampMillis::new(23),
            )
            .expect("group continue");
        assert_eq!(
            forced.value.turn.forced_speaker,
            Some(fixture.characters[1])
        );

        let direct = direct_fixture();
        let direct_send = direct
            .database
            .begin_send(
                &send_command(&direct, "direct-send", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("direct send");
        settle_failed(&direct, &direct_send.value.turn, 21);
        assert_eq!(
            direct.database.begin_continue(
                &ContinueConversation {
                    conversation_id: direct.conversation_id,
                    branch_id: direct.branch_id,
                    expected_revision: conversation_revision(&direct),
                    forced_speaker: Some(direct.characters[0]),
                    swap_roles: false,
                    operation: token("direct-forced", "cd"),
                },
                TimestampMillis::new(22)
            ),
            Err(invalid("generation_turn.direct_speaker"))
        );
    }

    #[test]
    fn initial_dispatch_sql_guards_keep_admission_and_settlement_immutable() {
        assert_initial_dispatch_sql_guards(None);
    }

    #[test]
    fn initial_dispatch_backup_normalizes_historical_request_settings() {
        assert_initial_dispatch_sql_guards(Some(include_str!(
            "../../tests/fixtures/initial-inference-historical-chat-settings.json"
        )));
    }

    fn assert_initial_dispatch_sql_guards(stored_chat_settings: Option<&str>) {
        use lettuce_conversations::{
            InferenceRequest, InitialInferenceBinding, InitialInferenceRepository,
            InitialInferenceResult, OutputPolicy, PortError, ResolvedInferenceProfile,
            SafetyContext, ToolPolicy,
        };
        use lettuce_usage::{JobInferenceUsage, JobInferenceUsageResult, JobUsageLedger};
        let fixture = direct_fixture();
        let sent = fixture
            .database
            .begin_send(
                &send_command(&fixture, "initial-sql-send", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send")
            .value;
        let job = lettuce_jobs::JobStore::create_or_get(
            fixture.database.as_ref(),
            lettuce_jobs::JobSpec::new(
                lettuce_jobs::JobKind::MemoryExtraction,
                lettuce_jobs::JobSubject::new(
                    lettuce_jobs::SubjectKind::Conversation,
                    fixture.conversation_id.to_string(),
                )
                .expect("subject"),
                lettuce_jobs::OutcomeRef::GenerationTurn(sent.turn.id),
            )
            .with_resources(vec![lettuce_jobs::ResourceClass::Network]),
        )
        .expect("job")
        .job;
        fixture
            .database
            .attach_attempt_job(
                &AttachAttemptJob {
                    conversation_id: fixture.conversation_id,
                    turn_id: sent.turn.id,
                    attempt_id: sent.attempt.id,
                    expected_revision: conversation_revision(&fixture),
                    expected_turn_revision: sent.turn.revision,
                    operation: token("initial-sql-attach", "cd"),
                    job_id: job.id,
                },
                TimestampMillis::new(21),
            )
            .expect("attach");
        let model = staged_model(&fixture.database);
        let account = lettuce_models::ProviderAccount {
            id: model.provider_account_id,
            secret_owner_id: lettuce_settings::SecretOwnerId::new(),
            provider_kind: "test".into(),
            protocol: model.provider_protocol,
            label: "Test".into(),
            endpoint: Some("https://example.invalid".into()),
            enabled: true,
            streaming_enabled: false,
            allow_invalid_tls: false,
            api_key_ref: Some(lettuce_settings::SecretRef::new()),
            secret_headers: Vec::new(),
            config: lettuce_models::ProviderConfig::Standard,
            revision: model.provider_account_revision,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        };
        let profile = lettuce_models::ModelProfile {
            id: model.source_id,
            provider_account_id: model.provider_account_id,
            external_model_id: model.external_model_id.clone(),
            display_name: model.display_name.clone(),
            kind: lettuce_models::ModelKind::Chat,
            config: lettuce_models::ModelProfileConfig {
                llama_cpp: Default::default(),
                stable_diffusion: Default::default(),
                feature_parameters: Default::default(),
                chat_parameters: Default::default(),
                capabilities: lettuce_models::ModelCapabilities {
                    input_modalities: lettuce_models::ModalityCapabilities {
                        text: lettuce_models::CapabilityStatus::Supported,
                        ..Default::default()
                    },
                    output_modalities: lettuce_models::ModalityCapabilities {
                        text: lettuce_models::CapabilityStatus::Supported,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            },
            revision: model.source_revision,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        };
        let mut request = InferenceRequest {
            turn_id: sent.turn.id,
            attempt_id: sent.attempt.id,
            operation: sent.turn.operation,
            profile: ResolvedInferenceProfile {
                chat_profile: lettuce_models::resolve_chat_profile(
                    &model.expected_chat_identity(),
                    &profile,
                    &account,
                    &Default::default(),
                    &Default::default(),
                )
                .expect("resolved profile"),
                tool_policy: ToolPolicy::Disabled,
                output_policy: OutputPolicy::Plain,
                safety_policy: SafetyContext::Standard,
                correlation_id: None,
            },
            context: lettuce_conversations::ProviderNeutralContext {
                messages: Vec::new(),
                attributions: Default::default(),
                budget: Default::default(),
            },
            cancellation: Some(job.id),
            stream_sink: None,
            media_grants: Vec::new(),
            tools: None,
            prompt_cache_key: None,
        };
        let mut stored_profile =
            serde_json::value::to_raw_value(&request.profile).expect("stored profile");
        if let Some(settings) = stored_chat_settings {
            type Fields = std::collections::BTreeMap<String, Box<serde_json::value::RawValue>>;
            let mut profile: Fields =
                serde_json::from_str(stored_profile.get()).expect("profile fields");
            let mut chat: Fields =
                serde_json::from_str(profile["chat_profile"].get()).expect("chat fields");
            chat.extend(serde_json::from_str::<Fields>(settings).expect("historical settings"));
            profile.insert(
                "chat_profile".into(),
                serde_json::value::to_raw_value(&chat).expect("historical chat profile"),
            );
            stored_profile = serde_json::value::to_raw_value(&profile).expect("historical profile");
            request.profile =
                serde_json::from_str(stored_profile.get()).expect("normalized profile");
        }
        let usage_event_id = UsageEventId::new();
        let mut binding = InitialInferenceBinding::from_request(fixture.conversation_id, &request)
            .expect("request binding");
        let mut stored_request: std::collections::BTreeMap<
            String,
            Box<serde_json::value::RawValue>,
        > = serde_json::from_str(&serde_json::to_string(&request).expect("request JSON"))
            .expect("stored request fields");
        stored_request.insert("profile".into(), stored_profile.clone());
        let request_json = slice::encode(&stored_request).expect("stored request JSON");
        let encoded = serde_json::to_vec(&(
            fixture.conversation_id,
            request.turn_id,
            request.attempt_id,
            request.operation,
            &stored_profile,
            &request.context,
            job.id,
            &request.media_grants,
            &request.tools,
        ))
        .expect("original fingerprint input");
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"lettuce-conversation-initial-request-v1\0");
        hasher.update(&encoded);
        binding.request_fingerprint = *hasher.finalize().as_bytes();
        let insert = |connection: &rusqlite::Connection, job_id: JobId, fingerprint: &[u8; 32]| {
            connection.execute(
            "INSERT INTO generation_initial_dispatches (conversation_id, turn_id, attempt_id, job_id, request_fingerprint, request_json, admitted_at, usage_event_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 30, ?7)",
            params![binding.conversation_id.to_string(), binding.turn_id.to_string(), binding.attempt_id.to_string(), job_id.to_string(), &fingerprint[..], &request_json, usage_event_id.to_string()],
        )
        };
        assert!(
            insert(
                &fixture.database.connection().expect("connection"),
                job.id,
                &binding.request_fingerprint,
            )
            .is_err()
        );
        drive(
            &fixture,
            sent.turn.id,
            sent.attempt.id,
            &[GenerationTurnStatus::Preparing],
            "initial-sql-preparing",
            22,
        );
        fixture.database.connection().expect("connection").execute("INSERT INTO conversation_snapshot_refs (conversation_id, artifact_id) VALUES (?1, ?2)", params![fixture.conversation_id.to_string(), model.snapshot_ref.artifact_id.to_string()]).expect("attach model");
        fixture
            .database
            .prepare_generation(
                &PrepareGeneration {
                    conversation_id: fixture.conversation_id,
                    turn_id: sent.turn.id,
                    attempt_id: sent.attempt.id,
                    job_id: job.id,
                    expected_revision: conversation_revision(&fixture),
                    expected_turn_revision: turn_revision(&fixture, sent.turn.id),
                    operation: token("initial-sql-prepare", "cd"),
                    model: model.clone(),
                    attributions: Default::default(),
                },
                TimestampMillis::new(24),
            )
            .expect("prepare");
        drive(
            &fixture,
            sent.turn.id,
            sent.attempt.id,
            &[GenerationTurnStatus::Running],
            "initial-sql-running",
            25,
        );
        assert!(
            insert(
                &fixture.database.connection().expect("connection"),
                JobId::new(),
                &binding.request_fingerprint,
            )
            .is_err()
        );
        {
            let mut connection = fixture.database.connection().expect("connection");
            let transaction = connection.transaction().expect("transaction");
            let mut incorrect_fingerprint = binding.request_fingerprint;
            incorrect_fingerprint[0] ^= 1;
            insert(&transaction, job.id, &incorrect_fingerprint).expect("inconsistent admission");
            assert_eq!(
                super::super::initial_inference_adapter::load_for_attempt_in(
                    &transaction,
                    fixture.conversation_id,
                    sent.turn.id,
                    sent.attempt.id,
                    job.id,
                ),
                Err(ConversationRepositoryError::Conflict)
            );
            transaction
                .rollback()
                .expect("discard inconsistent admission");
        }
        insert(
            &fixture.database.connection().expect("connection"),
            job.id,
            &binding.request_fingerprint,
        )
        .expect("pending admission");
        lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(
            fixture.database.as_ref(),
        )
        .expect("export pending historical dispatch");
        let pending = fixture
            .database
            .initial_inference(&binding)
            .expect("read pending")
            .expect("record");
        assert_eq!(pending.usage_event_id, usage_event_id);
        for sql in [
            "DELETE FROM generation_initial_dispatches",
            "UPDATE generation_initial_dispatches SET admitted_at = 31",
            "UPDATE generation_initial_dispatches SET request_fingerprint = zeroblob(32)",
            "UPDATE generation_initial_dispatches SET request_json = json_set(request_json, '$.value.stream_sink', 'changed')",
            "UPDATE generation_initial_dispatches SET result_json = '{\"format_version\":1,\"value\":{\"Failed\":\"Unavailable\"}}', settled_at = 31",
        ] {
            assert!(
                fixture
                    .database
                    .connection()
                    .expect("connection")
                    .execute(sql, [])
                    .is_err()
            );
        }
        let result = InitialInferenceResult::Failed(PortError::Unavailable);
        assert!(
            fixture
                .database
                .settle_initial_inference(&binding, &result, TimestampMillis::new(31))
                .is_err()
        );
        fixture
            .database
            .admit_job_usage(JobInferenceUsage {
                snapshot: None,
                id: usage_event_id,
                job_id: job.id,
                logical_attempt_id: sent.attempt.id,
                model_profile_id: model.source_id,
                model_revision: model.source_revision,
                provider_account_id: model.provider_account_id,
                provider_account_revision: model.provider_account_revision,
                admitted_at: TimestampMillis::new(30),
                result: None,
            })
            .expect("raw admission");
        assert!(
            fixture
                .database
                .settle_initial_inference(&binding, &result, TimestampMillis::new(31))
                .is_err()
        );
        fixture
            .database
            .settle_job_usage(usage_event_id, JobInferenceUsageResult::InferenceFailed)
            .expect("raw failure");
        let settled = fixture
            .database
            .settle_initial_inference(&binding, &result, TimestampMillis::new(31))
            .expect("checkpoint failure");
        assert_eq!(
            settled.binding,
            InitialInferenceBinding::from_request(fixture.conversation_id, &settled.request)
                .expect("normalized binding")
        );
        assert_eq!(
            fixture
                .database
                .initial_inference_for_attempt(
                    fixture.conversation_id,
                    sent.turn.id,
                    sent.attempt.id,
                    job.id,
                )
                .expect("read normalized settlement"),
            Some(settled.clone())
        );
        assert_eq!(
            fixture
                .database
                .settle_initial_inference(&binding, &result, TimestampMillis::new(99))
                .expect("exact replay"),
            settled
        );
        assert_eq!(
            fixture.database.settle_initial_inference(
                &binding,
                &InitialInferenceResult::Failed(PortError::Empty),
                TimestampMillis::new(99)
            ),
            Err(ConversationRepositoryError::Conflict)
        );
        for sql in [
            "DELETE FROM generation_initial_dispatches",
            "UPDATE generation_initial_dispatches SET settled_at = 32",
            "UPDATE generation_initial_dispatches SET result_json = result_json",
        ] {
            assert!(
                fixture
                    .database
                    .connection()
                    .expect("connection")
                    .execute(sql, [])
                    .is_err()
            );
        }
        assert_eq!(
            fixture
                .database
                .initial_inference(&binding)
                .expect("unchanged settled"),
            Some(settled)
        );
        store_fixture_model_snapshots(&fixture.database);
        crate::backup::restore_writer::tests::backup_round_trip(&fixture.database, |graph| {
            if stored_chat_settings.is_none() {
                return;
            }
            // Recreate the runtime section as exported before the settings changed.
            let mut runtime = graph.conversation_runtime.clone();
            let record = runtime.conversations[0].turns[0].attempts[0]
                .initial_inference
                .as_mut()
                .expect("exported settlement");
            assert_ne!(record.binding, binding);
            record.binding = binding.clone();
            let current = serde_json::to_string(&record.request).expect("current request");
            let original = serde_json::to_string(&stored_request).expect("original request");
            let section = serde_json::to_string(&runtime)
                .expect("runtime")
                .replace(&current, &original);
            graph.conversation_runtime = serde_json::from_str(&section).expect("legacy runtime");
            lettuce_transfer::canonicalize_and_validate(graph)
                .expect("valid historical settlement");

            let mut changed = binding.clone();
            changed.request_fingerprint[0] ^= 1;
            let corrupt = section.replace(
                &serde_json::to_string(&binding).expect("binding"),
                &serde_json::to_string(&changed).expect("changed binding"),
            );
            let mut invalid = graph.clone();
            invalid.conversation_runtime = serde_json::from_str(&corrupt).expect("runtime");
            assert!(lettuce_transfer::canonicalize_and_validate(&mut invalid).is_err());
        });
    }

    #[test]
    fn preparation_attribution_and_recovery_survive_reopen() {
        for mode in ["direct", "automatic", "mention", "director"] {
            let group = mode != "direct";
            let path = std::env::temp_dir()
                .join(format!("lettuce-preparation-{}.db", ConversationId::new()));
            let database = std::rc::Rc::new(Database::open(&path).expect("file database"));
            let mut fixture = if group {
                group_fixture_on(database)
            } else {
                direct_fixture_on(database)
            };
            let sent = fixture
                .database
                .begin_send(
                    &send_command(&fixture, "prepare-send", "cd", text("hello")),
                    TimestampMillis::new(11),
                )
                .expect("send")
                .value;
            let sent = if mode == "director" {
                settle_cancelled(&fixture, &sent.turn, 12);
                fixture
                    .database
                    .begin_continue(
                        &ContinueConversation {
                            conversation_id: fixture.conversation_id,
                            branch_id: fixture.branch_id,
                            expected_revision: conversation_revision(&fixture),
                            operation: token("prepare-director", "cd"),
                            forced_speaker: Some(*fixture.characters.last().expect("speaker")),
                            swap_roles: false,
                        },
                        TimestampMillis::new(15),
                    )
                    .expect("director continuation")
                    .value
            } else {
                sent
            };
            let turn_id = sent.turn.id;
            let parent_id = sent.attempt.id;
            let parent_job = JobId::new();
            fixture
                .database
                .attach_attempt_job(
                    &AttachAttemptJob {
                        conversation_id: fixture.conversation_id,
                        turn_id,
                        attempt_id: parent_id,
                        expected_revision: conversation_revision(&fixture),
                        expected_turn_revision: sent.turn.revision,
                        operation: token("prepare-attach", "cd"),
                        job_id: parent_job,
                    },
                    TimestampMillis::new(21),
                )
                .expect("attach parent");
            drive(
                &fixture,
                turn_id,
                parent_id,
                &[GenerationTurnStatus::Preparing],
                "prepare-stage",
                22,
            );
            let model = staged_model(&fixture.database);
            let prompt_id = lettuce_types::PromptDocumentId::new();
            let books = [
                lettuce_types::LorebookId::new(),
                lettuce_types::LorebookId::new(),
            ];
            {
                let connection = fixture.database.connection().expect("connection");
                connection.execute("INSERT INTO prompt_documents (id, status, name, purpose, condense, behavior_version, provenance_kind, provenance_json, revision, created_at, updated_at) VALUES (?1, 'active', 'Prompt', 'direct_chat', 0, 'deterministic_v2', 'user', '{}', 1, 0, 0)", [prompt_id.to_string()]).expect("prompt");
                for book in books {
                    connection.execute("INSERT INTO lorebooks (id, status, name, detection_policy, behavior_version, revision, created_at, updated_at) VALUES (?1, 'active', 'Lorebook', 'latest_user_message', 'deterministic_v2', 1, 0, 0)", [book.to_string()]).expect("lorebook");
                }
            }
            let mut command = PrepareGeneration {
                conversation_id: fixture.conversation_id,
                turn_id,
                attempt_id: parent_id,
                job_id: parent_job,
                expected_revision: conversation_revision(&fixture),
                expected_turn_revision: turn_revision(&fixture, turn_id),
                operation: token("prepare-parent", "cd"),
                model: model.clone(),
                attributions: lettuce_conversations::ContextAttributions {
                    prompt: Some(lettuce_conversations::PromptAttribution {
                        document_id: prompt_id,
                        name: "Prompt".into(),
                        revision: Revision::new(3),
                        selected_entry_ids: vec![
                            lettuce_types::PromptEntryId::new(),
                            lettuce_types::PromptEntryId::new(),
                        ],
                    }),
                    lorebooks: books
                        .into_iter()
                        .map(|lorebook_id| lettuce_conversations::LorebookAttribution {
                            lorebook_id,
                            name: "Lorebook".into(),
                            revision: Revision::new(2),
                            activated_entry_ids: vec![
                                lettuce_types::LorebookEntryId::new(),
                                lettuce_types::LorebookEntryId::new(),
                            ],
                        })
                        .collect(),
                    memory: Some(lettuce_conversations::MemoryAttribution {
                        revision_id: lettuce_types::MemoryRevisionId::new(),
                    }),
                    ..Default::default()
                },
            };
            if group && mode != "director" {
                assert_eq!(
                    fixture
                        .database
                        .prepare_generation(&command, TimestampMillis::new(25)),
                    Err(ConversationRepositoryError::Conflict)
                );
                drive(
                    &fixture,
                    turn_id,
                    parent_id,
                    &[GenerationTurnStatus::SelectingSpeaker],
                    "prepare-select",
                    26,
                );
                command.expected_turn_revision = turn_revision(&fixture, turn_id);
                assert_eq!(
                    fixture
                        .database
                        .prepare_generation(&command, TimestampMillis::new(30)),
                    Err(ConversationRepositoryError::Conflict)
                );
                fixture
                    .database
                    .resolve_group_speaker(
                        &resolve_speaker_command(
                            &fixture,
                            turn_id,
                            command.expected_turn_revision,
                            *fixture.characters.last().expect("speaker"),
                            if mode == "mention" {
                                SpeakerDecisionMethod::Explicit
                            } else {
                                SpeakerDecisionMethod::Heuristic
                            },
                            "prepare-speaker",
                        ),
                        TimestampMillis::new(31),
                    )
                    .expect("select second speaker");
                command.expected_turn_revision = turn_revision(&fixture, turn_id);
            }
            let before =
                ConversationReader::get_turn(fixture.database.as_ref(), turn_id).expect("before");
            let mut forged = command.clone();
            forged.model.snapshot_ref.digest = ContentHash::parse("ef".repeat(32)).expect("digest");
            assert!(matches!(
                fixture
                    .database
                    .prepare_generation(&forged, TimestampMillis::new(35)),
                Err(ConversationRepositoryError::ArtifactReference(_))
            ));
            let prepared = fixture
                .database
                .prepare_generation(&command, TimestampMillis::new(36))
                .expect("prepare")
                .value;
            assert_eq!(prepared.status, GenerationTurnStatus::ContextPrepared);
            assert_eq!(prepared.prompt, command.attributions.prompt);
            assert_eq!(prepared.lorebooks, command.attributions.lorebooks);
            assert_eq!(prepared.memory, command.attributions.memory);
            assert_eq!(prepared.resolved_model, Some(model.clone()));
            assert_eq!(prepared.selected_speaker, before.selected_speaker);
            let attached: i64 = fixture
                .database
                .connection()
                .expect("connection")
                .query_row(
                    "SELECT count(*) FROM conversation_snapshot_refs WHERE conversation_id = ?1 AND artifact_id = ?2",
                    params![
                        fixture.conversation_id.to_string(),
                        model.snapshot_ref.artifact_id.to_string()
                    ],
                    |row| row.get(0),
                )
                .expect("model provenance");
            assert_eq!(attached, 1, "the turn's live model joins the snapshot refs");
            fixture.database = std::rc::Rc::new(Database::open_in_memory().expect("release file"));
            fixture.database = std::rc::Rc::new(Database::open(&path).expect("reopen prepared"));
            assert_eq!(
                ConversationReader::get_turn(fixture.database.as_ref(), turn_id)
                    .expect("restored preparation"),
                prepared
            );
            assert_eq!(
                fixture
                    .database
                    .prepare_generation(&command, TimestampMillis::new(40))
                    .expect("parent replay")
                    .value,
                prepared
            );
            let running_revision = drive(
                &fixture,
                turn_id,
                parent_id,
                &[GenerationTurnStatus::Running],
                "prepare-running",
                41,
            );
            let interrupted = fixture
                .database
                .interrupt_generation(
                    turn_id,
                    parent_id,
                    conversation_revision(&fixture),
                    running_revision,
                    &token("prepare-interrupt", "cd"),
                    UsageEventId::new(),
                    TimestampMillis::new(50),
                )
                .expect("interrupt")
                .value;
            let recovery = fixture
                .database
                .recover_generation(
                    turn_id,
                    parent_id,
                    conversation_revision(&fixture),
                    interrupted.revision,
                    &token("prepare-recover", "cd"),
                    TimestampMillis::new(51),
                )
                .expect("recover")
                .value;
            let child_id = recovery.attempt.id;
            let child_job = JobId::new();
            fixture
                .database
                .attach_attempt_job(
                    &AttachAttemptJob {
                        conversation_id: fixture.conversation_id,
                        turn_id,
                        attempt_id: child_id,
                        expected_revision: conversation_revision(&fixture),
                        expected_turn_revision: recovery.turn.revision,
                        operation: token("prepare-child-attach", "cd"),
                        job_id: child_job,
                    },
                    TimestampMillis::new(52),
                )
                .expect("attach child");
            drive(
                &fixture,
                turn_id,
                child_id,
                &[GenerationTurnStatus::Preparing],
                "prepare-child-stage",
                53,
            );
            let child_command = PrepareGeneration {
                attempt_id: child_id,
                job_id: child_job,
                expected_revision: conversation_revision(&fixture),
                expected_turn_revision: turn_revision(&fixture, turn_id),
                operation: token("prepare-child", "cd"),
                ..command.clone()
            };
            let before_child = ConversationReader::get_turn(fixture.database.as_ref(), turn_id)
                .expect("child before preparation");
            let mut foreign_job = child_command.clone();
            foreign_job.job_id = parent_job;
            assert_eq!(
                fixture
                    .database
                    .prepare_generation(&foreign_job, TimestampMillis::new(56)),
                Err(ConversationRepositoryError::Conflict)
            );
            assert_eq!(
                ConversationReader::get_turn(fixture.database.as_ref(), turn_id)
                    .expect("child unchanged"),
                before_child
            );
            let mut child_command = child_command;
            child_command.attributions.lorebooks.reverse();
            child_command.attributions.memory = None;
            let child_prepared = fixture
                .database
                .prepare_generation(&child_command, TimestampMillis::new(57))
                .expect("the child records what it read")
                .value;
            assert_eq!(child_prepared.resolved_model, prepared.resolved_model);
            assert_eq!(child_prepared.prompt, prepared.prompt);
            assert_eq!(
                child_prepared.lorebooks,
                child_command.attributions.lorebooks
            );
            assert_ne!(child_prepared.lorebooks, prepared.lorebooks);
            assert_eq!(child_prepared.memory, None);
            assert_eq!(child_prepared.selected_speaker, prepared.selected_speaker);
            assert_eq!(child_prepared.attempts[0], before_child.attempts[0]);
            assert_eq!(
                child_prepared.attempts[1].parent_attempt_id,
                Some(parent_id)
            );
            fixture.database = std::rc::Rc::new(Database::open_in_memory().expect("release file"));
            fixture.database = std::rc::Rc::new(Database::open(&path).expect("reopen child"));
            assert_eq!(
                fixture
                    .database
                    .prepare_generation(&child_command, TimestampMillis::new(60))
                    .expect("child replay")
                    .value,
                child_prepared
            );
            let revision = drive(
                &fixture,
                turn_id,
                child_id,
                &[GenerationTurnStatus::Running],
                "prepare-child-running",
                61,
            );
            let finalized = fixture
                .database
                .finalize_generation(
                    turn_id,
                    child_id,
                    conversation_revision(&fixture),
                    revision,
                    &token("prepare-finalize", "cd"),
                    FinalizationDraft {
                        model,
                        ..finalization_draft(text("recovered response"), 0)
                    },
                    UsageEventId::new(),
                    TimestampMillis::new(70),
                )
                .expect("finalize child")
                .value;
            assert_eq!(finalized.turn.prompt, prepared.prompt);
            assert_eq!(finalized.turn.lorebooks, child_prepared.lorebooks);
            if group {
                assert_eq!(
                    finalized.assistant_message.author_participant_id,
                    Some(*fixture.characters.last().expect("speaker"))
                );
            }
            if group {
                let regenerated = fixture
                    .database
                    .begin_regenerate(
                        &RegenerateCandidate {
                            conversation_id: fixture.conversation_id,
                            branch_id: fixture.branch_id,
                            message_id: finalized.assistant_message.id,
                            turn_id,
                            expected_revision: conversation_revision(&fixture),
                            expected_turn_revision: finalized.turn.revision,
                            operation: token("prepare-regenerate", "cd"),
                            active_candidate_id: finalized.candidate.id,
                            guidance: None,
                            model_override: None,
                            forced_speaker: None,
                            swap_roles: false,
                        },
                        TimestampMillis::new(71),
                    )
                    .expect("regenerate original author")
                    .value;
                let job_id = JobId::new();
                fixture
                    .database
                    .attach_attempt_job(
                        &AttachAttemptJob {
                            conversation_id: fixture.conversation_id,
                            turn_id: regenerated.turn.id,
                            attempt_id: regenerated.attempt.id,
                            expected_revision: conversation_revision(&fixture),
                            expected_turn_revision: regenerated.turn.revision,
                            operation: token("prepare-regenerate-attach", "cd"),
                            job_id,
                        },
                        TimestampMillis::new(72),
                    )
                    .expect("attach regenerate");
                drive(
                    &fixture,
                    regenerated.turn.id,
                    regenerated.attempt.id,
                    &[GenerationTurnStatus::Preparing],
                    "prepare-regenerate-stage",
                    73,
                );
                let regenerated_preparation = PrepareGeneration {
                    turn_id: regenerated.turn.id,
                    attempt_id: regenerated.attempt.id,
                    job_id,
                    expected_revision: conversation_revision(&fixture),
                    expected_turn_revision: turn_revision(&fixture, regenerated.turn.id),
                    operation: token("prepare-regenerate-context", "cd"),
                    ..command.clone()
                };
                let ready = fixture
                    .database
                    .prepare_generation(&regenerated_preparation, TimestampMillis::new(76))
                    .expect("prepare without reselecting original author")
                    .value;
                assert!(ready.selected_speaker.is_none());
                assert!(ready.forced_speaker.is_none());
                let revision = drive(
                    &fixture,
                    ready.id,
                    regenerated.attempt.id,
                    &[GenerationTurnStatus::Running],
                    "prepare-regenerate-running",
                    77,
                );
                let result = fixture
                    .database
                    .finalize_generation(
                        ready.id,
                        regenerated.attempt.id,
                        conversation_revision(&fixture),
                        revision,
                        &token("prepare-regenerate-final", "cd"),
                        FinalizationDraft {
                            model: command.model.clone(),
                            ..finalization_draft(text("regenerated response"), 1)
                        },
                        UsageEventId::new(),
                        TimestampMillis::new(80),
                    )
                    .expect("finalize same author")
                    .value;
                assert_eq!(result.assistant_message.id, finalized.assistant_message.id);
                assert_eq!(
                    result.assistant_message.author_participant_id,
                    Some(*fixture.characters.last().expect("speaker"))
                );
            }
            drop(fixture);
            std::fs::remove_file(&path).expect("remove test database");
        }
    }

    #[test]
    fn resolving_group_speaker_persists_only_the_turn_decision() {
        let fixture = group_fixture();
        let (turn, selecting_revision) = group_selecting_turn(&fixture, "resolve-persist");
        let command = resolve_speaker_command(
            &fixture,
            turn.id,
            selecting_revision,
            fixture.characters[0],
            SpeakerDecisionMethod::Heuristic,
            "resolve-persist-decision",
        );
        let initial_conversation_revision = conversation_revision(&fixture);
        let result = fixture
            .database
            .resolve_group_speaker(&command, TimestampMillis::new(30))
            .expect("resolve speaker");
        assert_eq!(result.value.status, GenerationTurnStatus::SelectingSpeaker);
        assert_eq!(
            result.value.revision,
            selecting_revision.next().expect("turn revision")
        );
        assert_eq!(
            result.value.selected_speaker,
            Some(command.selected_speaker.clone())
        );
        assert_eq!(
            conversation_revision(&fixture),
            initial_conversation_revision
        );
        assert!(result.outbox.is_empty());
        let second_decision = ResolveGroupSpeaker {
            expected_turn_revision: result.value.revision,
            operation: token("resolve-persist-second", "cd"),
            ..command.clone()
        };
        assert_eq!(
            fixture
                .database
                .resolve_group_speaker(&second_decision, TimestampMillis::new(30)),
            Err(ConversationRepositoryError::Conflict)
        );
        let details: String = fixture
            .database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT selected_speaker_details_json FROM conversation_turns WHERE conversation_id = ?1 AND id = ?2",
                params![fixture.conversation_id.to_string(), turn.id.to_string()],
                |row| row.get(0),
            )
            .expect("speaker details");
        assert!(!details.contains(&command.selected_speaker.participant_id.to_string()));

        let later = fixture
            .database
            .append_event(
                turn.id,
                result.value.revision,
                &token("resolve-persist-checkpoint", "cd"),
                GenerationCheckpointEnvelope {
                    turn_id: turn.id,
                    attempt_id: turn.attempts[0].id,
                    job_id: None,
                    correlation_id: None,
                    sequence: 3,
                    event: GenerationCheckpointEvent::Stage {
                        status: GenerationTurnStatus::ContextPrepared,
                    },
                },
                TimestampMillis::new(31),
            )
            .expect("later checkpoint");
        let replay = fixture
            .database
            .resolve_group_speaker(&command, TimestampMillis::new(32))
            .expect("resolve replay");
        assert_eq!(replay.value, later.value);
        assert_eq!(replay.operation, result.operation);
        assert!(replay.outbox.is_empty());
    }

    #[test]
    fn a_conversation_whose_group_is_gone_decides_speakers_by_its_launch_values() {
        let fixture = group_fixture();
        let (turn, selecting_revision) = group_selecting_turn(&fixture, "resolve-follow");
        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversation_participants SET muted = 1, enabled = 0 WHERE conversation_id = ?1 AND id = ?2",
                params![fixture.conversation_id.to_string(), fixture.characters[0].to_string()],
            )
            .expect("stale launch row");
        fixture
            .database
            .resolve_group_speaker(
                &resolve_speaker_command(
                    &fixture,
                    turn.id,
                    selecting_revision,
                    fixture.characters[0],
                    SpeakerDecisionMethod::Heuristic,
                    "resolve-follow-decision",
                ),
                TimestampMillis::new(30),
            )
            .expect("without its group the launch values decide, not a stale row");
    }

    #[test]
    fn resolving_group_speaker_rejects_admission_and_participant_mismatches() {
        let fixture = group_fixture();
        let (turn, selecting_revision) = group_selecting_turn(&fixture, "resolve-reject");
        let stale = resolve_speaker_command(
            &fixture,
            turn.id,
            Revision::INITIAL,
            fixture.characters[0],
            SpeakerDecisionMethod::Heuristic,
            "resolve-stale",
        );
        assert!(matches!(
            fixture
                .database
                .resolve_group_speaker(&stale, TimestampMillis::new(30)),
            Err(ConversationRepositoryError::StaleRevision { .. })
        ));

        let wrong_status = resolve_speaker_command(
            &fixture,
            turn.id,
            selecting_revision,
            fixture.characters[1],
            SpeakerDecisionMethod::RoundRobin,
            "resolve-wrong-status",
        );
        let direct = direct_fixture();
        let direct_turn = direct
            .database
            .begin_send(
                &send_command(&direct, "resolve-direct", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("direct send");
        let direct_revision = drive(
            &direct,
            direct_turn.value.turn.id,
            direct_turn.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::SelectingSpeaker,
            ],
            "drive-resolve-direct",
            21,
        );
        let direct_command = resolve_speaker_command(
            &direct,
            direct_turn.value.turn.id,
            direct_revision,
            direct.characters[0],
            SpeakerDecisionMethod::Explicit,
            "resolve-direct-decision",
        );
        assert_eq!(
            direct
                .database
                .resolve_group_speaker(&direct_command, TimestampMillis::new(30)),
            Err(ConversationRepositoryError::Conflict)
        );

        let not_ready = group_fixture();
        let not_ready_turn = not_ready
            .database
            .begin_send(
                &send_command(&not_ready, "resolve-not-ready", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("group send");
        let not_ready_command = resolve_speaker_command(
            &not_ready,
            not_ready_turn.value.turn.id,
            not_ready_turn.value.turn.revision,
            not_ready.characters[0],
            SpeakerDecisionMethod::Heuristic,
            "resolve-not-ready-decision",
        );
        assert_eq!(
            not_ready
                .database
                .resolve_group_speaker(&not_ready_command, TimestampMillis::new(30)),
            Err(ConversationRepositoryError::Conflict)
        );

        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "INSERT INTO conversation_settings (conversation_id, revision, author_note_provenance, memory_provenance, model_provenance, voice_provenance, prompt_provenance, lorebooks_provenance, persona_provenance, scene_provenance, members_overridden, muted_overridden, created_at, updated_at) VALUES (?1, 1, 'launch_inherited', 'launch_inherited', 'launch_inherited', 'launch_inherited', 'launch_inherited', 'launch_inherited', 'launch_inherited', 'launch_inherited', 1, 1, 0, 0)",
                [fixture.conversation_id.to_string()],
            )
            .expect("own the member list and muted flags");
        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversation_participants SET enabled = 0 WHERE conversation_id = ?1 AND id = ?2",
                params![fixture.conversation_id.to_string(), fixture.characters[0].to_string()],
            )
            .expect("disable participant");
        assert_eq!(
            fixture.database.resolve_group_speaker(
                &resolve_speaker_command(
                    &fixture,
                    turn.id,
                    selecting_revision,
                    fixture.characters[0],
                    SpeakerDecisionMethod::Heuristic,
                    "resolve-disabled",
                ),
                TimestampMillis::new(30),
            ),
            Err(ConversationRepositoryError::Conflict)
        );
        assert_eq!(
            fixture.database.resolve_group_speaker(
                &resolve_speaker_command(
                    &fixture,
                    turn.id,
                    selecting_revision,
                    fixture.user_participant,
                    SpeakerDecisionMethod::Explicit,
                    "resolve-non-character",
                ),
                TimestampMillis::new(30),
            ),
            Err(ConversationRepositoryError::Conflict)
        );

        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversation_participants SET muted = 1 WHERE conversation_id = ?1 AND id = ?2",
                params![fixture.conversation_id.to_string(), fixture.characters[1].to_string()],
            )
            .expect("mute participant");
        assert_eq!(
            fixture
                .database
                .resolve_group_speaker(&wrong_status, TimestampMillis::new(30),),
            Err(ConversationRepositoryError::Conflict)
        );
        let explicit_muted = resolve_speaker_command(
            &fixture,
            turn.id,
            selecting_revision,
            fixture.characters[1],
            SpeakerDecisionMethod::Explicit,
            "resolve-explicit-muted",
        );
        assert!(
            fixture
                .database
                .resolve_group_speaker(&explicit_muted, TimestampMillis::new(31))
                .is_ok()
        );
    }

    #[test]
    fn a_director_appends_a_user_message_then_continues_with_a_chosen_speaker() {
        let mut fixture = group_fixture();
        let chosen = fixture.characters[1];
        let command = send_command(&fixture, "director-append", "cd", text("Look out!"));
        let appended = fixture
            .database
            .append_user_message(&command, TimestampMillis::new(20))
            .expect("legacy group_chat_add_user_message saves the message only");
        assert_eq!(appended.value.role, MessageRole::User);
        let turns: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM conversation_turns WHERE conversation_id = ?1",
            &fixture.conversation_id.to_string(),
        );
        assert_eq!(turns, 0, "no generation starts");
        let replay = fixture
            .database
            .append_user_message(&command, TimestampMillis::new(21))
            .expect("replay");
        assert_eq!(replay.value.id, appended.value.id);
        fixture.revision = conversation_revision(&fixture);
        let continued = fixture
            .database
            .begin_continue(
                &ContinueConversation {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    expected_revision: fixture.revision,
                    forced_speaker: Some(chosen),
                    swap_roles: false,
                    operation: token("director-continue", "cd"),
                },
                TimestampMillis::new(30),
            )
            .expect("continue with the chosen speaker");
        assert_eq!(
            continued.value.turn.input,
            GenerationInput::ExistingHead {
                head_message_id: appended.value.id
            }
        );
        assert_eq!(continued.value.turn.forced_speaker, Some(chosen));
    }

    #[test]
    fn an_edited_group_variant_keeps_its_author_after_a_forced_regenerate() {
        let mut fixture = group_fixture();
        let first_speaker = fixture.characters[0];
        let second_speaker = fixture.characters[1];
        let seed = fixture
            .database
            .begin_send(
                &send_command(&fixture, "edit-author-seed", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("seed send");
        settle_cancelled(&fixture, &seed.value.turn, 21);
        fixture.revision = conversation_revision(&fixture);
        let authored = fixture
            .database
            .begin_continue(
                &ContinueConversation {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    expected_revision: fixture.revision,
                    forced_speaker: Some(first_speaker),
                    swap_roles: false,
                    operation: token("edit-author-continue", "cd"),
                },
                TimestampMillis::new(30),
            )
            .expect("forced continue");
        let revision = drive(
            &fixture,
            authored.value.turn.id,
            authored.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-edit-author",
            31,
        );
        let finalized = fixture
            .database
            .finalize_generation(
                authored.value.turn.id,
                authored.value.attempt.id,
                conversation_revision(&fixture),
                revision,
                &token("edit-author-finalize", "cd"),
                finalization_draft(text("first"), 0),
                UsageEventId::new(),
                TimestampMillis::new(40),
            )
            .expect("finalize");
        let message_id = finalized.value.assistant_message.id;
        let first = finalized.value.candidate.id;
        fixture.revision = conversation_revision(&fixture);
        fixture
            .database
            .edit_message(
                &EditMessage {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    expected_revision: fixture.revision,
                    operation: token("edit-author-edit", "cd"),
                    draft: lettuce_conversations::MessageEditDraft {
                        parts: text("first, edited"),
                        visibility: MessageVisibility::Visible,
                        pinned: false,
                        scene_edited: false,
                    },
                },
                TimestampMillis::new(41),
            )
            .expect("edit");
        fixture.revision = conversation_revision(&fixture);
        let regenerate = fixture
            .database
            .begin_regenerate(
                &RegenerateCandidate {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    message_id,
                    turn_id: authored.value.turn.id,
                    expected_revision: fixture.revision,
                    expected_turn_revision: turn_revision(&fixture, authored.value.turn.id),
                    operation: token("edit-author-regen", "cd"),
                    active_candidate_id: first,
                    guidance: None,
                    model_override: None,
                    forced_speaker: Some(second_speaker),
                    swap_roles: false,
                },
                TimestampMillis::new(50),
            )
            .expect("forced regenerate of an edited reply");
        let revision = drive(
            &fixture,
            regenerate.value.turn.id,
            regenerate.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-edit-author-regen",
            51,
        );
        let regenerated = fixture
            .database
            .finalize_generation(
                regenerate.value.turn.id,
                regenerate.value.attempt.id,
                conversation_revision(&fixture),
                revision,
                &token("edit-author-regen-finalize", "cd"),
                finalization_draft(text("second"), 1),
                UsageEventId::new(),
                TimestampMillis::new(60),
            )
            .expect("finalize forced regenerate");
        assert_eq!(
            regenerated.value.assistant_message.author_participant_id,
            Some(second_speaker)
        );
        fixture.revision = conversation_revision(&fixture);
        let back = fixture
            .database
            .choose_candidate(
                &ChooseCandidate {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    candidate_id: first,
                    expected_revision: fixture.revision,
                    operation: token("edit-author-back", "cd"),
                },
                TimestampMillis::new(70),
            )
            .expect("swipe back to the edited variant");
        assert_eq!(back.value.author_participant_id, Some(first_speaker));
        assert!(matches!(
            back.value.active_render_source,
            lettuce_conversations::MessageRenderSource::Revision(_)
        ));
    }

    #[test]
    fn resolving_group_speaker_honors_forced_and_regenerate_authors() {
        let mut fixture = group_fixture();
        let first_speaker = fixture.characters[0];
        let second_speaker = fixture.characters[1];
        let initial = fixture
            .database
            .begin_send(
                &send_command(&fixture, "resolve-forced-seed", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("seed send");
        settle_cancelled(&fixture, &initial.value.turn, 21);
        fixture.revision = conversation_revision(&fixture);
        let continued = fixture
            .database
            .begin_continue(
                &ContinueConversation {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    expected_revision: fixture.revision,
                    forced_speaker: Some(first_speaker),
                    swap_roles: false,
                    operation: token("resolve-forced-continue", "cd"),
                },
                TimestampMillis::new(30),
            )
            .expect("forced continue");
        let selecting_revision = drive(
            &fixture,
            continued.value.turn.id,
            continued.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::SelectingSpeaker,
            ],
            "drive-resolve-forced",
            31,
        );
        let forced_mismatch = resolve_speaker_command(
            &fixture,
            continued.value.turn.id,
            selecting_revision,
            second_speaker,
            SpeakerDecisionMethod::Explicit,
            "resolve-forced-mismatch",
        );
        assert!(matches!(
            fixture
                .database
                .resolve_group_speaker(&forced_mismatch, TimestampMillis::new(40)),
            Err(ConversationRepositoryError::Invalid(_))
        ));

        let mut authored_fixture = group_fixture();
        let authored_first_speaker = authored_fixture.characters[0];
        let authored_second_speaker = authored_fixture.characters[1];
        let seed = authored_fixture
            .database
            .begin_send(
                &send_command(&authored_fixture, "resolve-regen-seed", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("seed send");
        settle_cancelled(&authored_fixture, &seed.value.turn, 21);
        authored_fixture.revision = conversation_revision(&authored_fixture);
        let authored = authored_fixture
            .database
            .begin_continue(
                &ContinueConversation {
                    conversation_id: authored_fixture.conversation_id,
                    branch_id: authored_fixture.branch_id,
                    expected_revision: authored_fixture.revision,
                    forced_speaker: Some(authored_first_speaker),
                    swap_roles: false,
                    operation: token("resolve-regen-continue", "cd"),
                },
                TimestampMillis::new(30),
            )
            .expect("authored continue");
        let authored_revision = drive(
            &authored_fixture,
            authored.value.turn.id,
            authored.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-resolve-regen-source",
            31,
        );
        let finalized = authored_fixture
            .database
            .finalize_generation(
                authored.value.turn.id,
                authored.value.attempt.id,
                conversation_revision(&authored_fixture),
                authored_revision,
                &token("resolve-regen-finalize", "cd"),
                finalization_draft(text("first"), 0),
                UsageEventId::new(),
                TimestampMillis::new(40),
            )
            .expect("authored finalize");
        authored_fixture.revision = conversation_revision(&authored_fixture);
        let regenerate = authored_fixture
            .database
            .begin_regenerate(
                &RegenerateCandidate {
                    conversation_id: authored_fixture.conversation_id,
                    branch_id: authored_fixture.branch_id,
                    message_id: finalized.value.assistant_message.id,
                    turn_id: authored.value.turn.id,
                    expected_revision: authored_fixture.revision,
                    expected_turn_revision: turn_revision(
                        &authored_fixture,
                        authored.value.turn.id,
                    ),
                    operation: token("resolve-regen-begin", "cd"),
                    active_candidate_id: finalized.value.candidate.id,
                    guidance: None,
                    model_override: None,
                    forced_speaker: None,
                    swap_roles: false,
                },
                TimestampMillis::new(50),
            )
            .expect("regenerate");
        let regenerate_revision = drive(
            &authored_fixture,
            regenerate.value.turn.id,
            regenerate.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::SelectingSpeaker,
            ],
            "drive-resolve-regen",
            51,
        );
        let wrong_author = resolve_speaker_command(
            &authored_fixture,
            regenerate.value.turn.id,
            regenerate_revision,
            authored_second_speaker,
            SpeakerDecisionMethod::Heuristic,
            "resolve-regen-wrong-author",
        );
        assert!(matches!(
            authored_fixture
                .database
                .resolve_group_speaker(&wrong_author, TimestampMillis::new(60)),
            Err(ConversationRepositoryError::Invalid(_))
        ));
        let right_author = resolve_speaker_command(
            &authored_fixture,
            regenerate.value.turn.id,
            regenerate_revision,
            authored_first_speaker,
            SpeakerDecisionMethod::Heuristic,
            "resolve-regen-right-author",
        );
        assert!(
            authored_fixture
                .database
                .resolve_group_speaker(&right_author, TimestampMillis::new(60))
                .is_ok()
        );
    }

    #[test]
    fn checkpoints_bind_to_the_named_attempt_and_its_job() {
        let mut fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-attempt-binding", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        fixture.revision = send.value.conversation.revision;
        let turn_id = send.value.turn.id;
        let attempt_id = send.value.attempt.id;
        let job_id = JobId::new();
        let envelope = |attempt: GenerationAttemptId, job: Option<JobId>, sequence: u64| {
            GenerationCheckpointEnvelope {
                turn_id,
                attempt_id: attempt,
                job_id: job,
                correlation_id: None,
                sequence,
                event: GenerationCheckpointEvent::Progress { emitted_parts: 1 },
            }
        };

        let other = direct_fixture_on(fixture.database.clone());
        let foreign = other
            .database
            .begin_send(
                &send_command(&other, "send-foreign-attempt", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("foreign send");
        assert_eq!(
            fixture.database.append_event(
                turn_id,
                Revision::INITIAL,
                &token("checkpoint-foreign-attempt", "cd"),
                envelope(foreign.value.attempt.id, None, 1),
                TimestampMillis::new(21),
            ),
            Err(ConversationRepositoryError::NotFound)
        );
        assert_eq!(
            fixture.database.append_event(
                turn_id,
                Revision::INITIAL,
                &token("checkpoint-early-job", "cd"),
                envelope(attempt_id, Some(job_id), 1),
                TimestampMillis::new(22),
            ),
            Err(ConversationRepositoryError::Conflict),
            "an unattached attempt cannot carry a job"
        );

        fixture
            .database
            .attach_attempt_job(
                &AttachAttemptJob {
                    conversation_id: fixture.conversation_id,
                    turn_id,
                    attempt_id,
                    expected_revision: fixture.revision,
                    expected_turn_revision: Revision::INITIAL,
                    operation: token("attach-binding", "cd"),
                    job_id,
                },
                TimestampMillis::new(23),
            )
            .expect("attach");
        assert_eq!(
            fixture.database.append_event(
                turn_id,
                Revision::INITIAL,
                &token("checkpoint-no-job", "cd"),
                envelope(attempt_id, None, 1),
                TimestampMillis::new(24),
            ),
            Err(ConversationRepositoryError::Conflict),
            "an attached attempt must be named by its job"
        );
        let matched = fixture
            .database
            .append_event(
                turn_id,
                Revision::INITIAL,
                &token("checkpoint-matched-job", "cd"),
                envelope(attempt_id, Some(job_id), 1),
                TimestampMillis::new(25),
            )
            .expect("matching job");
        assert_eq!(matched.value.revision, Revision::new(2));

        settle_failed(&fixture, &matched.value, 26);
        assert_eq!(
            fixture.database.append_event(
                turn_id,
                turn_revision(&fixture, turn_id),
                &token("checkpoint-settled", "cd"),
                envelope(attempt_id, Some(job_id), 2),
                TimestampMillis::new(27),
            ),
            Err(ConversationRepositoryError::Conflict),
            "a settled attempt takes no more checkpoints"
        );
    }

    #[test]
    fn archived_conversations_settle_in_flight_work_and_stay_usable() {
        let mut fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-archive-midturn", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        fixture.revision = send.value.conversation.revision;
        fixture
            .database
            .archive(
                &ArchiveConversation {
                    conversation_id: fixture.conversation_id,
                    expected_revision: fixture.revision,
                    operation: token("archive-midturn", "cd"),
                },
                TimestampMillis::new(21),
            )
            .expect("archive");
        fixture.revision = conversation_revision(&fixture);

        let job_id = JobId::new();
        let attached = fixture
            .database
            .attach_attempt_job(
                &AttachAttemptJob {
                    conversation_id: fixture.conversation_id,
                    turn_id: send.value.turn.id,
                    attempt_id: send.value.attempt.id,
                    expected_revision: fixture.revision,
                    expected_turn_revision: Revision::INITIAL,
                    operation: token("attach-archived", "cd"),
                    job_id,
                },
                TimestampMillis::new(22),
            )
            .expect("an archived conversation still attaches its job");
        assert_eq!(attached.value.job_id, Some(job_id));
        fixture.revision = conversation_revision(&fixture);
        let revision = drive(
            &fixture,
            send.value.turn.id,
            send.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-archived",
            23,
        );
        let finalized = fixture
            .database
            .finalize_generation(
                send.value.turn.id,
                send.value.attempt.id,
                conversation_revision(&fixture),
                revision,
                &token("finalize-archived", "cd"),
                finalization_draft(text("generated"), 0),
                UsageEventId::new(),
                TimestampMillis::new(30),
            )
            .expect("an archived conversation still settles its live turn");
        assert_eq!(finalized.value.turn.status, GenerationTurnStatus::Succeeded);
        assert_eq!(
            ConversationReader::get(fixture.database.as_ref(), fixture.conversation_id)
                .expect("aggregate")
                .conversation
                .lifecycle,
            ConversationLifecycle::Archived
        );
        fixture.revision = conversation_revision(&fixture);

        let resumed = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-while-archived", "cd", text("again")),
                TimestampMillis::new(31),
            )
            .expect("an archived conversation admits a send");
        assert_eq!(
            resumed.value.conversation.lifecycle,
            ConversationLifecycle::Active
        );

        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversations SET lifecycle = 'tombstoned' WHERE id = ?1",
                [fixture.conversation_id.to_string()],
            )
            .expect("raw tombstone: the purge port arrives in a later region");
        assert_eq!(
            fixture.database.append_event(
                resumed.value.turn.id,
                Revision::INITIAL,
                &token("checkpoint-tombstoned", "cd"),
                GenerationCheckpointEnvelope {
                    turn_id: resumed.value.turn.id,
                    attempt_id: resumed.value.attempt.id,
                    job_id: None,
                    correlation_id: None,
                    sequence: 1,
                    event: GenerationCheckpointEvent::Completed,
                },
                TimestampMillis::new(34),
            ),
            Err(ConversationRepositoryError::Conflict),
            "a tombstoned conversation settles nothing"
        );
    }
    fn archive_fixture(fixture: &mut Fixture, key: &str, at: i64) {
        fixture
            .database
            .archive(
                &ArchiveConversation {
                    conversation_id: fixture.conversation_id,
                    expected_revision: fixture.revision,
                    operation: token(key, "cd"),
                },
                TimestampMillis::new(at),
            )
            .expect("archive");
        fixture.revision = conversation_revision(fixture);
    }

    fn lifecycle_of(fixture: &Fixture) -> ConversationLifecycle {
        ConversationReader::get(fixture.database.as_ref(), fixture.conversation_id)
            .expect("aggregate")
            .conversation
            .lifecycle
    }

    #[test]
    fn a_send_restores_an_archived_conversation_in_its_own_commit() {
        let mut fixture = direct_fixture();
        archive_fixture(&mut fixture, "archive-before-send", 10);
        let command = send_command(&fixture, "send-archived", "cd", text("hello"));
        let sent = fixture
            .database
            .begin_send(&command, TimestampMillis::new(20))
            .expect("an archived conversation accepts a send");
        assert_eq!(lifecycle_of(&fixture), ConversationLifecycle::Active);
        assert_eq!(
            sent.value.conversation.revision,
            conversation_revision(&fixture)
        );
        assert!(matches!(
            sent.outbox.as_slice(),
            [
                ConversationOutboxRecord {
                    event: ConversationOutboxEvent::ConversationLifecycleChanged {
                        lifecycle: ConversationLifecycle::Active,
                        ..
                    },
                    ..
                },
                ConversationOutboxRecord {
                    event: ConversationOutboxEvent::MessageCommitted { .. },
                    ..
                },
            ]
        ));
        assert!(sent.outbox.iter().all(|record| {
            record.operation_record_id == sent.operation.id
                && record.conversation_revision == sent.value.conversation.revision
        }));
        outbox_reads_back(&fixture, &sent.outbox);
        let replay = fixture
            .database
            .begin_send(&command, TimestampMillis::new(30))
            .expect("the same send replays");
        assert_eq!(replay.outbox, sent.outbox);
    }

    #[test]
    fn a_failed_send_leaves_an_archived_conversation_archived() {
        let mut fixture = direct_fixture();
        archive_fixture(&mut fixture, "archive-before-failed-send", 10);
        let archived_revision = fixture.revision;
        let result = begin_send_with_hook(
            fixture.database.as_ref(),
            &send_command(&fixture, "send-archived-fails", "cd", text("hello")),
            TimestampMillis::new(20),
            |_, _, _| {
                Err(ConversationRepositoryError::Storage {
                    reason: "injected failure".to_owned(),
                })
            },
        );
        assert!(matches!(
            result,
            Err(ConversationRepositoryError::Storage { .. })
        ));
        assert_eq!(lifecycle_of(&fixture), ConversationLifecycle::Archived);
        assert_eq!(conversation_revision(&fixture), archived_revision);
        let lifecycle_events = |lifecycle: &str| -> i64 {
            scalar(
                &fixture.database,
                &format!(
                    "SELECT count(*) FROM conversation_outbox WHERE conversation_id = ?1 AND json_extract(event_json, '$.value.kind') = 'conversation_lifecycle_changed' AND json_extract(event_json, '$.value.value.lifecycle') = '{lifecycle}'"
                ),
                &fixture.conversation_id.to_string(),
            )
        };
        assert_eq!(lifecycle_events("archived"), 1);
        assert_eq!(lifecycle_events("active"), 0);
    }

    #[test]
    fn user_writes_restore_while_other_mutations_keep_the_archive() {
        let mut fixture = direct_fixture();
        archive_fixture(&mut fixture, "archive-before-rename", 10);
        let renamed = fixture
            .database
            .rename(
                &RenameConversation {
                    conversation_id: fixture.conversation_id,
                    expected_revision: fixture.revision,
                    operation: token("rename-archived", "cd"),
                    title: "Still hidden".into(),
                },
                TimestampMillis::new(20),
            )
            .expect("an archived conversation can be renamed");
        assert_eq!(renamed.value.lifecycle, ConversationLifecycle::Archived);
        fixture.revision = conversation_revision(&fixture);
        let settings = fixture
            .database
            .update_settings(
                PreparedConversationSettingsUpdate::new(
                    UpdateConversationSettings {
                        conversation_id: fixture.conversation_id,
                        expected_settings_revision: None,
                        operation: token("settings-archived", "cd"),
                        patch: CurrentConversationSettingsPatch {
                            author_note: PatchValue::Set("be brief".into()),
                            memory: PatchValue::Keep,
                            model_override: PatchValue::Keep,
                            voice: PatchValue::Keep,
                            prompt: PatchValue::Keep,
                            lorebooks: PatchValue::Keep,
                            persona: PatchValue::Keep,
                            scene: PatchValue::Keep,
                            speaker_selection: PatchValue::Keep,
                            companion_clock: PatchValue::Keep,
                            background: PatchValue::Keep,
                            model_settings: PatchValue::Keep,
                            disable_character_lorebooks: Default::default(),
                            disable_character_notes: Default::default(),
                            companion_mode: Default::default(),
                            companion_pause: Default::default(),
                            follow_group_members: false,
                            follow_group_member_models: false,
                        },
                    },
                    Vec::new(),
                )
                .expect("prepared settings"),
                TimestampMillis::new(21),
            )
            .expect("an archived conversation takes a settings edit");
        assert_eq!(settings.value.lifecycle, ConversationLifecycle::Archived);
        assert_eq!(lifecycle_of(&fixture), ConversationLifecycle::Archived);
        fixture.revision = conversation_revision(&fixture);
        let appended = fixture
            .database
            .append_user_message(
                &send_command(&fixture, "append-archived", "cd", text("note")),
                TimestampMillis::new(22),
            )
            .expect("an archived conversation takes a user message");
        assert!(matches!(
            appended.outbox.first().map(|record| &record.event),
            Some(ConversationOutboxEvent::ConversationLifecycleChanged {
                lifecycle: ConversationLifecycle::Active,
                ..
            })
        ));
        assert_eq!(lifecycle_of(&fixture), ConversationLifecycle::Active);
    }

    #[test]
    fn a_tombstoned_conversation_still_refuses_a_send() {
        let fixture = direct_fixture();
        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversations SET lifecycle = 'tombstoned' WHERE id = ?1",
                [fixture.conversation_id.to_string()],
            )
            .expect("raw tombstone");
        assert_eq!(
            fixture.database.begin_send(
                &send_command(&fixture, "send-tombstoned", "cd", text("hello")),
                TimestampMillis::new(20)
            ),
            Err(ConversationRepositoryError::Conflict)
        );
    }

    fn set_updated_at(database: &Database, conversation_id: ConversationId, at: i64) {
        database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversations SET updated_at = ?2 WHERE id = ?1",
                params![conversation_id.to_string(), at],
            )
            .expect("updated_at");
    }

    fn listed(
        database: &Database,
        query: ConversationQuery,
    ) -> lettuce_types::Page<lettuce_conversations::ConversationOverview> {
        lettuce_conversations::ConversationOverviewReader::overview_page(database, &query)
            .expect("overview page")
    }

    fn listed_ids(
        page: &lettuce_types::Page<lettuce_conversations::ConversationOverview>,
    ) -> Vec<ConversationId> {
        page.items.iter().map(|item| item.summary.id).collect()
    }

    #[test]
    fn conversation_lists_filter_by_source_lifecycle_and_kind() {
        let database = std::rc::Rc::new(Database::open_in_memory().expect("database"));
        let character = CharacterId::new();
        let group = GroupId::new();
        let mut older = direct_fixture_for(database.clone(), character);
        let newer = direct_fixture_for(database.clone(), character);
        let other = direct_fixture_for(database.clone(), CharacterId::new());
        let grouped = group_fixture_for(database.clone(), group);
        let other_group = group_fixture_for(database.clone(), GroupId::new());
        archive_fixture(&mut older, "archive-older", 90);
        for (conversation_id, at) in [
            (older.conversation_id, 100),
            (newer.conversation_id, 200),
            (other.conversation_id, 300),
            (grouped.conversation_id, 150),
            (other_group.conversation_id, 50),
        ] {
            set_updated_at(&database, conversation_id, at);
        }

        assert_eq!(
            listed_ids(&listed(&database, ConversationQuery::default())),
            vec![
                other.conversation_id,
                newer.conversation_id,
                grouped.conversation_id,
                older.conversation_id,
                other_group.conversation_id,
            ]
        );
        assert_eq!(
            listed_ids(&listed(
                &database,
                ConversationQuery {
                    lifecycle: Some(ConversationLifecycle::Archived),
                    ..ConversationQuery::default()
                }
            )),
            vec![older.conversation_id]
        );
        assert_eq!(
            listed_ids(&listed(
                &database,
                ConversationQuery {
                    character_id: Some(character),
                    ..ConversationQuery::default()
                }
            )),
            vec![newer.conversation_id, older.conversation_id]
        );
        assert_eq!(
            listed_ids(&listed(
                &database,
                ConversationQuery {
                    lifecycle: Some(ConversationLifecycle::Active),
                    character_id: Some(character),
                    ..ConversationQuery::default()
                }
            )),
            vec![newer.conversation_id]
        );
        assert_eq!(
            listed_ids(&listed(
                &database,
                ConversationQuery {
                    source_group_id: Some(group),
                    ..ConversationQuery::default()
                }
            )),
            vec![grouped.conversation_id]
        );
        assert_eq!(
            listed_ids(&listed(
                &database,
                ConversationQuery {
                    kind: Some(lettuce_conversations::ConversationKindTag::Group),
                    ..ConversationQuery::default()
                }
            )),
            vec![grouped.conversation_id, other_group.conversation_id]
        );

        let first = listed(
            &database,
            ConversationQuery {
                character_id: Some(character),
                page: PageRequest {
                    cursor: None,
                    limit: PageLimit::new(1),
                },
                ..ConversationQuery::default()
            },
        );
        assert_eq!(listed_ids(&first), vec![newer.conversation_id]);
        let cursor = first.next_cursor.clone().expect("a second page");
        let second = listed(
            &database,
            ConversationQuery {
                character_id: Some(character),
                page: PageRequest {
                    cursor: Some(cursor.clone()),
                    limit: PageLimit::new(1),
                },
                ..ConversationQuery::default()
            },
        );
        assert_eq!(listed_ids(&second), vec![older.conversation_id]);
        assert_eq!(second.next_cursor, None);
        assert!(matches!(
            lettuce_conversations::ConversationOverviewReader::overview_page(
                database.as_ref(),
                &ConversationQuery {
                    page: PageRequest {
                        cursor: Some(cursor),
                        limit: PageLimit::new(1),
                    },
                    ..ConversationQuery::default()
                },
            ),
            Err(ConversationRepositoryError::Invalid(_))
        ));

        database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversations SET lifecycle = 'tombstoned' WHERE id = ?1",
                [other.conversation_id.to_string()],
            )
            .expect("tombstone");
        assert!(
            !listed_ids(&listed(&database, ConversationQuery::default()))
                .contains(&other.conversation_id)
        );
        assert_eq!(
            listed_ids(&listed(
                &database,
                ConversationQuery {
                    lifecycle: Some(ConversationLifecycle::Tombstoned),
                    ..ConversationQuery::default()
                }
            )),
            vec![other.conversation_id]
        );
    }

    #[test]
    fn source_filters_and_latest_reads_use_their_indexes() {
        let database = Database::open_in_memory().expect("database");
        let connection = database.connection().expect("connection");
        for (sql, index) in [
            (
                "SELECT c.id FROM conversations AS c WHERE c.lifecycle <> 'tombstoned' AND c.kind = 'direct' AND json_extract(c.kind_json, '$.value.details.character.source_id') = ?1 ORDER BY c.updated_at DESC, c.id",
                "conversations_direct_character_idx",
            ),
            (
                "SELECT c.id FROM conversations AS c WHERE c.lifecycle <> 'tombstoned' AND c.kind = 'group' AND json_extract(c.kind_json, '$.value.details.group.source_id') = ?1 ORDER BY c.updated_at DESC, c.id",
                "conversations_group_source_idx",
            ),
            (
                "SELECT c.id FROM conversations AS c WHERE c.kind = 'direct' AND c.lifecycle <> 'tombstoned' AND NOT EXISTS (SELECT 1 FROM conversations AS n WHERE n.kind = 'direct' AND n.lifecycle <> 'tombstoned' AND json_extract(n.kind_json, '$.value.details.character.source_id') = json_extract(c.kind_json, '$.value.details.character.source_id') AND (n.updated_at > c.updated_at OR (n.updated_at = c.updated_at AND n.id < c.id))) ORDER BY c.updated_at DESC, c.id",
                "conversations_direct_character_idx",
            ),
        ] {
            let plan = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .and_then(|mut statement| {
                    let values = vec!["x"; statement.parameter_count()];
                    statement
                        .query_map(rusqlite::params_from_iter(values), |row| {
                            row.get::<_, String>(3)
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .expect("query plan")
                .join("\n");
            assert!(plan.contains(index), "{index} unused:\n{plan}");
        }
    }

    #[test]
    fn the_latest_conversation_of_each_source_includes_archived_ones() {
        let database = std::rc::Rc::new(Database::open_in_memory().expect("database"));
        let first_character = CharacterId::new();
        let second_character = CharacterId::new();
        let early = direct_fixture_for(database.clone(), first_character);
        let mut late = direct_fixture_for(database.clone(), first_character);
        let second = direct_fixture_for(database.clone(), second_character);
        let gone = direct_fixture_for(database.clone(), CharacterId::new());
        archive_fixture(&mut late, "archive-latest", 150);
        let group = GroupId::new();
        let older_group_chat = group_fixture_for(database.clone(), group);
        let newer_group_chat = group_fixture_for(database.clone(), group);
        let other_group_chat = group_fixture_for(database.clone(), GroupId::new());
        for (conversation_id, at) in [
            (early.conversation_id, 100),
            (late.conversation_id, 200),
            (second.conversation_id, 150),
            (gone.conversation_id, 400),
            (older_group_chat.conversation_id, 100),
            (newer_group_chat.conversation_id, 300),
            (other_group_chat.conversation_id, 200),
        ] {
            set_updated_at(&database, conversation_id, at);
        }
        database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversations SET lifecycle = 'tombstoned' WHERE id = ?1",
                [gone.conversation_id.to_string()],
            )
            .expect("tombstone");

        let page = |limit: u16, cursor: Option<String>| PageRequest {
            cursor,
            limit: PageLimit::new(limit),
        };
        let latest = lettuce_conversations::ConversationOverviewReader::latest_per_character(
            database.as_ref(),
            &page(10, None),
        )
        .expect("latest per character");
        assert_eq!(
            listed_ids(&latest),
            vec![late.conversation_id, second.conversation_id]
        );
        assert_eq!(
            latest.items[0].summary.lifecycle,
            ConversationLifecycle::Archived
        );
        let first = lettuce_conversations::ConversationOverviewReader::latest_per_character(
            database.as_ref(),
            &page(1, None),
        )
        .expect("first page");
        assert_eq!(listed_ids(&first), vec![late.conversation_id]);
        let rest = lettuce_conversations::ConversationOverviewReader::latest_per_character(
            database.as_ref(),
            &page(1, first.next_cursor.clone()),
        )
        .expect("second page");
        assert_eq!(listed_ids(&rest), vec![second.conversation_id]);
        assert_eq!(rest.next_cursor, None);

        let groups = lettuce_conversations::ConversationOverviewReader::latest_per_group(
            database.as_ref(),
            &page(10, None),
        )
        .expect("latest per group");
        assert_eq!(
            listed_ids(&groups),
            vec![
                newer_group_chat.conversation_id,
                other_group_chat.conversation_id
            ]
        );
    }

    #[test]
    fn message_counts_cover_visible_non_system_messages_of_the_active_branch() {
        let mut fixture = direct_fixture();
        let empty = listed(&fixture.database, ConversationQuery::default());
        assert_eq!(empty.items[0].message_count, 0);
        let messages = conversation_with_two_exchanges(&mut fixture, "count");
        assert_eq!(
            listed(&fixture.database, ConversationQuery::default()).items[0].message_count,
            4
        );
        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversation_messages SET visibility = 'hidden' WHERE id = ?1",
                [messages[2].to_string()],
            )
            .expect("hide");
        assert_eq!(
            listed(&fixture.database, ConversationQuery::default()).items[0].message_count,
            3
        );
        fixture.revision = conversation_revision(&fixture);
        fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: fixture.branch_id,
                    at_message_id: Some(messages[1]),
                    expected_revision: fixture.revision,
                    operation: token("count-fork", "cd"),
                },
                TimestampMillis::new(300),
            )
            .expect("fork");
        assert_eq!(
            listed(&fixture.database, ConversationQuery::default()).items[0].message_count,
            2
        );
    }

    #[test]
    fn committed_conversation_writes_move_the_change_feed_and_signal_once() {
        use lettuce_conversations::ConversationChangeFeed;
        let mut fixture = direct_fixture();
        let signals = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&signals);
        fixture.database.on_conversation_change(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        let jobs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let job_counter = std::sync::Arc::clone(&jobs);
        fixture.database.on_job_change(move || {
            job_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        let start = fixture
            .database
            .conversation_change_position()
            .expect("position");
        assert!(start > 0, "creating the conversation recorded a change");

        let sent = fixture
            .database
            .begin_send(
                &send_command(&fixture, "feed-send", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        fixture.revision = sent.value.conversation.revision;
        assert_eq!(signals.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(jobs.load(std::sync::atomic::Ordering::SeqCst), 0);
        let changes = fixture
            .database
            .conversation_changes_since(start, 10)
            .expect("changes");
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].conversation_id, fixture.conversation_id);
        assert!(!changes[0].removed);
        let after_send = changes[0].position;

        {
            let mut connection = fixture.database.connection().expect("connection");
            let transaction = connection.transaction().expect("transaction");
            transaction
                .execute(
                    "UPDATE conversations SET title = 'never' WHERE id = ?1",
                    [fixture.conversation_id.to_string()],
                )
                .expect("uncommitted write");
        }
        assert_eq!(signals.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            fixture.database.begin_send(
                &send_command(&fixture, "feed-refused", "cd", text("again")),
                TimestampMillis::new(21),
            ),
            Err(ConversationRepositoryError::Conflict)
        );
        assert_eq!(signals.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            fixture
                .database
                .conversation_changes_since(after_send, 10)
                .expect("no change"),
            Vec::new()
        );

        fixture
            .database
            .purge_conversation(fixture.conversation_id, TimestampMillis::new(30))
            .expect_err("a live turn blocks the purge");
        assert_eq!(signals.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn equal_update_times_keep_one_latest_row_with_the_lowest_id() {
        let database = std::rc::Rc::new(Database::open_in_memory().expect("database"));
        let character = CharacterId::new();
        let chats = (0..3)
            .map(|_| direct_fixture_for(database.clone(), character))
            .collect::<Vec<_>>();
        for chat in &chats {
            set_updated_at(&database, chat.conversation_id, 500);
        }
        let lowest = chats
            .iter()
            .map(|chat| chat.conversation_id)
            .min_by_key(ToString::to_string)
            .expect("a chat");
        let latest = lettuce_conversations::ConversationOverviewReader::latest_per_character(
            database.as_ref(),
            &PageRequest::default(),
        )
        .expect("latest");
        assert_eq!(listed_ids(&latest), vec![lowest]);
        assert_eq!(latest.next_cursor, None);
    }

    #[test]
    fn a_cursor_only_continues_the_list_it_came_from() {
        use lettuce_conversations::ConversationOverviewReader;
        let database = std::rc::Rc::new(Database::open_in_memory().expect("database"));
        let character = CharacterId::new();
        let group = GroupId::new();
        for _ in 0..2 {
            direct_fixture_for(database.clone(), character);
            group_fixture_for(database.clone(), group);
        }
        let one = |cursor: Option<String>| PageRequest {
            cursor,
            limit: PageLimit::new(1),
        };
        let queries = [
            ConversationQuery::default(),
            ConversationQuery {
                lifecycle: Some(ConversationLifecycle::Archived),
                ..ConversationQuery::default()
            },
            ConversationQuery {
                kind: Some(lettuce_conversations::ConversationKindTag::Direct),
                ..ConversationQuery::default()
            },
            ConversationQuery {
                character_id: Some(character),
                ..ConversationQuery::default()
            },
            ConversationQuery {
                source_group_id: Some(group),
                ..ConversationQuery::default()
            },
        ];
        let latest_cursor = database
            .latest_per_character(&one(None))
            .expect("latest")
            .next_cursor;
        assert!(latest_cursor.is_none(), "one character has one latest chat");
        let group_cursor = database
            .overview_page(&ConversationQuery {
                page: one(None),
                ..queries[4].clone()
            })
            .expect("group page")
            .next_cursor
            .expect("a group cursor");
        for (index, query) in queries.iter().enumerate() {
            let result = database.overview_page(&ConversationQuery {
                page: one(Some(group_cursor.clone())),
                ..query.clone()
            });
            if index == 4 {
                assert!(result.is_ok(), "the cursor continues its own list");
            } else {
                assert!(
                    matches!(result, Err(ConversationRepositoryError::Invalid(_))),
                    "query {index} accepted a cursor of another list"
                );
            }
        }
        assert!(matches!(
            database.latest_per_character(&one(Some(group_cursor.clone()))),
            Err(ConversationRepositoryError::Invalid(_))
        ));
        assert!(matches!(
            database.latest_per_group(&one(Some(group_cursor))),
            Err(ConversationRepositoryError::Invalid(_))
        ));
    }

    #[test]
    fn a_send_replayed_after_a_new_archive_returns_its_result_and_keeps_the_archive() {
        let mut fixture = direct_fixture();
        archive_fixture(&mut fixture, "replay-archive-one", 10);
        let command = send_command(&fixture, "replay-restoring-send", "cd", text("hello"));
        let sent = fixture
            .database
            .begin_send(&command, TimestampMillis::new(20))
            .expect("send restores");
        assert_eq!(lifecycle_of(&fixture), ConversationLifecycle::Active);
        fixture.revision = conversation_revision(&fixture);
        settle_succeeded(&fixture, &sent.value.turn, 30);
        fixture.revision = conversation_revision(&fixture);
        archive_fixture(&mut fixture, "replay-archive-two", 40);
        let archived_revision = fixture.revision;

        let replay = fixture
            .database
            .begin_send(&command, TimestampMillis::new(50))
            .expect("the send replays");
        assert_eq!(replay.operation, sent.operation);
        assert_eq!(replay.outbox, sent.outbox);
        assert_eq!(replay.value.turn.id, sent.value.turn.id);
        assert_eq!(lifecycle_of(&fixture), ConversationLifecycle::Archived);
        assert_eq!(conversation_revision(&fixture), archived_revision);
    }

    #[test]
    fn a_purge_leaves_a_removed_change() {
        use lettuce_conversations::ConversationChangeFeed;
        let fixture = direct_fixture();
        let signals = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&signals);
        fixture.database.on_conversation_change(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        let start = fixture
            .database
            .conversation_change_position()
            .expect("position");
        fixture
            .database
            .purge_conversation(fixture.conversation_id, TimestampMillis::new(30))
            .expect("purge");
        assert_eq!(signals.load(std::sync::atomic::Ordering::SeqCst), 1);
        let changes = fixture
            .database
            .conversation_changes_since(start, 10)
            .expect("changes");
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].conversation_id, fixture.conversation_id);
        assert!(changes[0].removed);
    }

    #[test]
    fn an_over_long_composed_turn_key_is_rejected_before_any_write() {
        let fixture = direct_fixture();
        let too_long = "k".repeat(125);
        assert!(matches!(
            fixture.database.begin_send(
                &send_command(&fixture, &too_long, "cd", text("hello")),
                TimestampMillis::new(20)
            ),
            Err(ConversationRepositoryError::Invalid(
                lettuce_conversations::ValidationError::TooLarge { .. }
            ))
        ));
        let turns: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM conversation_turns WHERE conversation_id = ?1",
            &fixture.conversation_id.to_string(),
        );
        assert_eq!(turns, 0);

        let longest = "k".repeat(123);
        let result = fixture
            .database
            .begin_send(
                &send_command(&fixture, &longest, "cd", text("hello")),
                TimestampMillis::new(21),
            )
            .expect("longest legal key");
        assert_eq!(
            result.value.turn.idempotency_key.as_str(),
            format!("send.{longest}")
        );
    }

    #[test]
    fn regenerate_refuses_a_candidate_from_another_turn() {
        let mut fixture = direct_fixture();
        let first = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-owner", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let (message_id, candidate_id) = settle_succeeded(&fixture, &first.value.turn, 21);
        fixture.revision = conversation_revision(&fixture);
        let second = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-unrelated", "cd", text("again")),
                TimestampMillis::new(22),
            )
            .expect("second send");
        settle_failed(&fixture, &second.value.turn, 23);
        fixture.revision = conversation_revision(&fixture);

        assert_eq!(
            fixture.database.begin_regenerate(
                &RegenerateCandidate {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    message_id,
                    turn_id: second.value.turn.id,
                    expected_revision: fixture.revision,
                    expected_turn_revision: turn_revision(&fixture, second.value.turn.id),
                    operation: token("regenerate-unrelated", "cd"),
                    active_candidate_id: candidate_id,
                    guidance: None,
                    model_override: None,
                    forced_speaker: None,
                    swap_roles: false,
                },
                TimestampMillis::new(24)
            ),
            Err(ConversationRepositoryError::Conflict)
        );

        assert_eq!(
            fixture.database.begin_regenerate(
                &RegenerateCandidate {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    message_id,
                    turn_id: first.value.turn.id,
                    expected_revision: fixture.revision,
                    expected_turn_revision: turn_revision(&fixture, first.value.turn.id),
                    operation: token("regenerate-stale-head", "cd"),
                    active_candidate_id: candidate_id,
                    guidance: None,
                    model_override: None,
                    forced_speaker: None,
                    swap_roles: false,
                },
                TimestampMillis::new(25)
            ),
            Err(invalid("regenerate.target_message")),
            "the owning turn's candidate is no longer the branch head"
        );
    }

    #[test]
    fn replays_verify_the_requested_identity() {
        let mut fixture = direct_fixture();
        let first = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-identity-one", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("first send");
        let checkpoint = token("checkpoint-shared", "cd");
        fixture
            .database
            .append_event(
                first.value.turn.id,
                Revision::INITIAL,
                &checkpoint,
                GenerationCheckpointEnvelope {
                    turn_id: first.value.turn.id,
                    attempt_id: first.value.attempt.id,
                    job_id: None,
                    correlation_id: None,
                    sequence: 1,
                    event: GenerationCheckpointEvent::Completed,
                },
                TimestampMillis::new(21),
            )
            .expect("checkpoint");
        settle_failed(&fixture, &first.value.turn, 22);
        fixture.revision = conversation_revision(&fixture);
        fixture.revision = conversation_revision(&fixture);
        let second = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-identity-two", "cd", text("again")),
                TimestampMillis::new(23),
            )
            .expect("second send");
        fixture.revision = second.value.conversation.revision;

        assert_eq!(
            fixture.database.append_event(
                second.value.turn.id,
                Revision::INITIAL,
                &checkpoint,
                GenerationCheckpointEnvelope {
                    turn_id: second.value.turn.id,
                    attempt_id: second.value.attempt.id,
                    job_id: None,
                    correlation_id: None,
                    sequence: 1,
                    event: GenerationCheckpointEvent::Completed,
                },
                TimestampMillis::new(24),
            ),
            Err(ConversationRepositoryError::Conflict),
            "a replayed checkpoint must belong to the requested turn"
        );

        let attach = token("attach-identity", "cd");
        let job_id = JobId::new();
        fixture
            .database
            .attach_attempt_job(
                &AttachAttemptJob {
                    conversation_id: fixture.conversation_id,
                    turn_id: second.value.turn.id,
                    attempt_id: second.value.attempt.id,
                    expected_revision: fixture.revision,
                    expected_turn_revision: Revision::INITIAL,
                    operation: attach.clone(),
                    job_id,
                },
                TimestampMillis::new(25),
            )
            .expect("attach");
        assert_eq!(
            fixture.database.attach_attempt_job(
                &AttachAttemptJob {
                    conversation_id: fixture.conversation_id,
                    turn_id: second.value.turn.id,
                    attempt_id: second.value.attempt.id,
                    expected_revision: conversation_revision(&fixture),
                    expected_turn_revision: Revision::INITIAL,
                    operation: attach,
                    job_id: JobId::new(),
                },
                TimestampMillis::new(26)
            ),
            Err(ConversationRepositoryError::Conflict),
            "a replayed attach must name the job it attached"
        );
    }

    #[test]
    fn a_replay_returns_current_state_with_the_original_records() {
        let fixture = direct_fixture();
        let command = send_command(&fixture, "send-live-replay", "cd", text("hello"));
        let first = fixture
            .database
            .begin_send(&command, TimestampMillis::new(20))
            .expect("send");
        fixture
            .database
            .append_event(
                first.value.turn.id,
                Revision::INITIAL,
                &token("checkpoint-live-replay", "cd"),
                GenerationCheckpointEnvelope {
                    turn_id: first.value.turn.id,
                    attempt_id: first.value.attempt.id,
                    job_id: None,
                    correlation_id: None,
                    sequence: 1,
                    event: GenerationCheckpointEvent::Stage {
                        status: GenerationTurnStatus::Preparing,
                    },
                },
                TimestampMillis::new(21),
            )
            .expect("checkpoint");

        let replay = fixture
            .database
            .begin_send(&command, TimestampMillis::new(22))
            .expect("replay");
        assert_eq!(replay.operation, first.operation);
        assert_eq!(replay.outbox, first.outbox);
        assert_eq!(replay.value.turn.id, first.value.turn.id);
        assert_eq!(replay.value.turn.status, GenerationTurnStatus::Preparing);
        assert_eq!(replay.value.turn.revision, Revision::new(2));
        assert_eq!(first.value.turn.status, GenerationTurnStatus::Created);
    }

    #[test]
    fn finalize_commits_the_reserved_assistant_message() {
        let mut fixture = direct_fixture();
        let asset_id = stage_media_asset(&fixture.database, "ab");
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-finalize", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let turn_id = send.value.turn.id;
        let attempt_id = send.value.attempt.id;
        let GenerationTarget::NewAssistant {
            message_id: reserved,
            ..
        } = send.value.turn.target
        else {
            panic!("expected a new assistant target");
        };
        let turn_revision_before = drive(
            &fixture,
            turn_id,
            attempt_id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-finalize",
            21,
        );
        let usage_event_id = UsageEventId::new();
        let result = fixture
            .database
            .finalize_generation(
                turn_id,
                attempt_id,
                conversation_revision(&fixture),
                turn_revision_before,
                &token("finalize-happy", "cd"),
                finalization_draft(
                    vec![
                        MessagePart::Text {
                            text: "generated".into(),
                        },
                        MessagePart::MediaAsset {
                            asset_id,
                            role: lettuce_conversations::MediaAssetRole::Inline,
                        },
                    ],
                    0,
                ),
                usage_event_id,
                TimestampMillis::new(30),
            )
            .expect("finalize");

        assert_eq!(result.value.assistant_message.id, reserved);
        assert_eq!(result.value.candidate.message_id, reserved);
        fixture
            .database
            .record_llm_generation_metrics(
                &attempt_id.to_string(),
                Some("/models/a.gguf"),
                &serde_json::json!({"completionTokens": 3}),
                &[],
                31,
            )
            .expect("metrics");
        let metric = fixture
            .database
            .llm_generation_metric_for_message(
                &fixture.conversation_id.to_string(),
                &reserved.to_string(),
            )
            .expect("metric by message")
            .expect("the message's metric");
        assert_eq!(metric.id, attempt_id.to_string());
        for index in 0..501_i64 {
            fixture
                .database
                .record_llm_generation_metrics(
                    &format!("feature-{index}"),
                    Some("/models/a.gguf"),
                    &serde_json::json!({"completionTokens": 1}),
                    &[serde_json::json!({"tMs": 1})],
                    32 + index,
                )
                .expect("newer metrics");
        }
        let listed = fixture
            .database
            .llm_generation_metrics(Some(5000))
            .expect("list");
        assert_eq!(listed.len(), 502);
        assert!(listed.iter().any(|row| row.id == attempt_id.to_string()));
        let kept = fixture
            .database
            .llm_generation_metric_for_message(
                &fixture.conversation_id.to_string(),
                &reserved.to_string(),
            )
            .expect("metric by message")
            .expect("the message keeps its stats");
        assert_eq!(kept.summary, serde_json::json!({"completionTokens": 3}));
        assert_eq!(kept.samples, Some(Vec::new()));
        assert_eq!(
            fixture
                .database
                .clear_llm_generation_metrics()
                .expect("clear"),
            502
        );
        assert!(
            fixture
                .database
                .llm_generation_metrics(None)
                .expect("list")
                .is_empty()
        );
        assert!(
            fixture
                .database
                .llm_generation_metric_for_message(
                    &fixture.conversation_id.to_string(),
                    &reserved.to_string(),
                )
                .expect("metric by message")
                .is_some()
        );
        assert_eq!(result.value.candidate.turn_id, turn_id);
        assert_eq!(result.value.candidate.attempt_id, attempt_id);
        assert_eq!(
            result.value.candidate.author_participant_id,
            fixture.characters[0]
        );
        assert_eq!(result.value.turn.status, GenerationTurnStatus::Succeeded);
        assert_eq!(
            result.value.turn.selected_candidate_id,
            Some(result.value.candidate.id)
        );
        assert_eq!(result.value.revision, None);
        assert_eq!(result.value.usage_event_id, usage_event_id);
        assert_eq!(result.value.asset_reference_deltas.len(), 1);
        assert_eq!(
            result.value.asset_reference_deltas[0].state,
            AssetReferenceState::Active
        );
        assert_eq!(
            result.value.turn.attempts[0].status,
            GenerationAttemptStatus::Succeeded
        );
        assert_eq!(
            result.value.turn.attempts[0].usage_event_id,
            Some(usage_event_id)
        );

        assert!(matches!(
            result.outbox[0].event,
            ConversationOutboxEvent::TurnFinalized {
                revision_id: None,
                ..
            }
        ));
        assert!(matches!(
            result.outbox[1].event,
            ConversationOutboxEvent::MessageCommitted {
                candidate_id: Some(_),
                revision_id: None,
                ..
            }
        ));
        assert!(matches!(
            result.outbox[2].event,
            ConversationOutboxEvent::AssetReferencesChanged { .. }
        ));
        assert_eq!(result.outbox.len(), 3);

        let head: Option<String> = scalar(
            &fixture.database,
            "SELECT head_message_id FROM conversation_branches WHERE id = ?1",
            &fixture.branch_id.to_string(),
        );
        assert_eq!(head, Some(reserved.to_string()));
        let usage_rows: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM conversation_usage_refs WHERE usage_event_id = ?1",
            &usage_event_id.to_string(),
        );
        assert_eq!(usage_rows, 1);
        let ordinals: Vec<i64> = fixture
            .database
            .connection()
            .expect("connection")
            .prepare("SELECT timeline_ordinal FROM conversation_messages WHERE conversation_id = ?1 ORDER BY timeline_ordinal")
            .expect("statement")
            .query_map([fixture.conversation_id.to_string()], |row| row.get(0))
            .expect("ordinals")
            .collect::<rusqlite::Result<_>>()
            .expect("ordinals");
        assert_eq!(ordinals, vec![1, 2]);

        let timeline = ConversationReader::timeline_page(
            fixture.database.as_ref(),
            fixture.conversation_id,
            fixture.branch_id,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(20),
            },
        )
        .expect("timeline");
        assert_eq!(timeline.items.len(), 2);
        assert_eq!(timeline.items[0].message.id, reserved);
        assert!(timeline.items[0].active_candidate.is_some());
        assert!(timeline.items[0].active_revision.is_none());
        ConversationReader::get(fixture.database.as_ref(), fixture.conversation_id)
            .expect("aggregate");

        fixture.revision = conversation_revision(&fixture);
        fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-after-finalize", "cd", text("again")),
                TimestampMillis::new(40),
            )
            .expect("the finalized turn is no longer live");

        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversation_messages SET visibility = 'tombstoned'
                 WHERE conversation_id = ?1 AND id = ?2",
                rusqlite::params![fixture.conversation_id.to_string(), reserved.to_string()],
            )
            .expect("tombstone the message");
        let orphaned: i64 = fixture
            .database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT count(*) FROM llm_generation_metrics WHERE id = ?1",
                [attempt_id.to_string()],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(orphaned, 0, "a tombstoned message drops its kept stats");
    }

    #[test]
    fn regenerate_finalize_swaps_the_active_candidate() {
        let mut fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-regen-finalize", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let (message_id, first_candidate) = settle_succeeded(&fixture, &send.value.turn, 21);
        fixture.revision = conversation_revision(&fixture);
        let regenerate = fixture
            .database
            .begin_regenerate(
                &RegenerateCandidate {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    message_id,
                    turn_id: send.value.turn.id,
                    expected_revision: fixture.revision,
                    expected_turn_revision: turn_revision(&fixture, send.value.turn.id),
                    operation: token("regen-finalize", "cd"),
                    active_candidate_id: first_candidate,
                    guidance: None,
                    model_override: None,
                    forced_speaker: None,
                    swap_roles: false,
                },
                TimestampMillis::new(80),
            )
            .expect("regenerate");
        let attempt_id = regenerate.value.attempt.id;
        let revision = drive(
            &fixture,
            regenerate.value.turn.id,
            attempt_id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-regen",
            81,
        );
        let result = fixture
            .database
            .finalize_generation(
                regenerate.value.turn.id,
                attempt_id,
                conversation_revision(&fixture),
                revision,
                &token("finalize-regen", "cd"),
                finalization_draft(text("second take"), 1),
                UsageEventId::new(),
                TimestampMillis::new(90),
            )
            .expect("finalize regenerate");

        assert_eq!(result.value.assistant_message.id, message_id);
        assert_ne!(result.value.candidate.id, first_candidate);
        assert_eq!(
            result.value.assistant_message.active_render_source,
            lettuce_conversations::MessageRenderSource::Candidate(result.value.candidate.id)
        );
        assert_eq!(result.outbox.len(), 1);
        assert!(matches!(
            result.outbox[0].event,
            ConversationOutboxEvent::TurnFinalized { .. }
        ));
        let candidates: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM conversation_message_candidates WHERE message_id = ?1",
            &message_id.to_string(),
        );
        assert_eq!(candidates, 2);
        let head: Option<String> = scalar(
            &fixture.database,
            "SELECT head_message_id FROM conversation_branches WHERE id = ?1",
            &fixture.branch_id.to_string(),
        );
        assert_eq!(head, Some(message_id.to_string()), "the head is unchanged");
        let messages: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM conversation_messages WHERE conversation_id = ?1",
            &fixture.conversation_id.to_string(),
        );
        assert_eq!(messages, 2);
    }

    #[test]
    fn group_finalization_resolves_the_forced_speaker() {
        let mut fixture = group_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "group-finalize-send", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("group send");
        settle_cancelled(&fixture, &send.value.turn, 21);
        fixture.revision = conversation_revision(&fixture);

        let first_speaker = fixture.characters[1];
        let continued = fixture
            .database
            .begin_continue(
                &ContinueConversation {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    expected_revision: fixture.revision,
                    forced_speaker: Some(first_speaker),
                    swap_roles: false,
                    operation: token("group-finalize-continue", "cd"),
                },
                TimestampMillis::new(30),
            )
            .expect("group continue");
        let revision = drive(
            &fixture,
            continued.value.turn.id,
            continued.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-group",
            31,
        );
        let finalized = fixture
            .database
            .finalize_generation(
                continued.value.turn.id,
                continued.value.attempt.id,
                conversation_revision(&fixture),
                revision,
                &token("group-finalize", "cd"),
                finalization_draft(text("first speaker"), 0),
                UsageEventId::new(),
                TimestampMillis::new(40),
            )
            .expect("group finalize");
        assert_eq!(
            finalized.value.candidate.author_participant_id,
            first_speaker
        );
        assert_eq!(
            finalized.value.assistant_message.author_participant_id,
            Some(first_speaker)
        );

        let second_speaker = fixture.characters[0];
        fixture.revision = conversation_revision(&fixture);
        let regenerate = fixture
            .database
            .begin_regenerate(
                &RegenerateCandidate {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    message_id: finalized.value.assistant_message.id,
                    turn_id: continued.value.turn.id,
                    expected_revision: fixture.revision,
                    expected_turn_revision: turn_revision(&fixture, continued.value.turn.id),
                    operation: token("group-regen", "cd"),
                    active_candidate_id: finalized.value.candidate.id,
                    guidance: None,
                    model_override: None,
                    forced_speaker: Some(second_speaker),
                    swap_roles: false,
                },
                TimestampMillis::new(50),
            )
            .expect("group regenerate");
        let revision = drive(
            &fixture,
            regenerate.value.turn.id,
            regenerate.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-group-regen",
            51,
        );
        let reauthored = fixture
            .database
            .finalize_generation(
                regenerate.value.turn.id,
                regenerate.value.attempt.id,
                conversation_revision(&fixture),
                revision,
                &token("group-regen-finalize", "cd"),
                finalization_draft(text("second speaker"), 1),
                UsageEventId::new(),
                TimestampMillis::new(60),
            )
            .expect("group regenerate finalize");
        assert_eq!(
            reauthored.value.candidate.author_participant_id,
            second_speaker
        );
        assert_eq!(
            reauthored.value.assistant_message.author_participant_id,
            Some(second_speaker),
            "the message author follows its active candidate"
        );
    }

    #[test]
    fn failure_settles_from_running_and_from_a_cancellation_request() {
        let mut fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-fail-running", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let attempt_id = send.value.attempt.id;
        let revision = drive(
            &fixture,
            send.value.turn.id,
            attempt_id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-fail-running",
            21,
        );
        let usage_event_id = UsageEventId::new();
        let failed = fixture
            .database
            .fail_generation(
                send.value.turn.id,
                attempt_id,
                conversation_revision(&fixture),
                revision,
                &token("fail-running", "cd"),
                GenerationFailureCode::ProviderRejected,
                usage_event_id,
                TimestampMillis::new(30),
            )
            .expect("fail");
        assert_eq!(failed.value.turn.status, GenerationTurnStatus::Failed);
        assert_eq!(
            failed.value.turn.failure,
            Some(GenerationFailureCode::ProviderRejected)
        );
        assert_eq!(
            failed.value.turn.attempts[0].failure,
            Some(GenerationFailureCode::ProviderRejected)
        );
        assert_eq!(failed.value.usage_event_id, usage_event_id);
        assert_eq!(failed.outbox.len(), 1);
        assert!(matches!(
            failed.outbox[0].event,
            ConversationOutboxEvent::TurnFailed { .. }
        ));

        fixture.revision = conversation_revision(&fixture);
        let second = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-fail-cancelling", "cd", text("again")),
                TimestampMillis::new(40),
            )
            .expect("second send");
        let requested = fixture
            .database
            .request_cancellation(
                &CancelGeneration {
                    conversation_id: fixture.conversation_id,
                    turn_id: second.value.turn.id,
                    attempt_id: second.value.attempt.id,
                    expected_revision: conversation_revision(&fixture),
                    expected_turn_revision: Revision::INITIAL,
                    operation: token("cancel-then-fail", "cd"),
                },
                TimestampMillis::new(41),
            )
            .expect("request cancellation");
        assert_eq!(
            requested.value.status,
            GenerationTurnStatus::CancellationRequested
        );
        let late = fixture
            .database
            .fail_generation(
                second.value.turn.id,
                second.value.attempt.id,
                conversation_revision(&fixture),
                requested.value.revision,
                &token("fail-cancelling", "cd"),
                GenerationFailureCode::Internal,
                UsageEventId::new(),
                TimestampMillis::new(42),
            )
            .expect("fail after a cancellation request");
        assert_eq!(late.value.turn.status, GenerationTurnStatus::Failed);
    }

    #[test]
    fn a_stopped_turn_finalizes_with_the_reply_streamed_before_stop() {
        let fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-stop-partial", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let revision = drive(
            &fixture,
            send.value.turn.id,
            send.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-stop-partial",
            21,
        );
        let requested = fixture
            .database
            .request_cancellation(
                &CancelGeneration {
                    conversation_id: fixture.conversation_id,
                    turn_id: send.value.turn.id,
                    attempt_id: send.value.attempt.id,
                    expected_revision: conversation_revision(&fixture),
                    expected_turn_revision: revision,
                    operation: token("stop-partial", "cd"),
                },
                TimestampMillis::new(30),
            )
            .expect("stop");
        let kept = fixture
            .database
            .finalize_generation(
                send.value.turn.id,
                send.value.attempt.id,
                conversation_revision(&fixture),
                requested.value.revision,
                &token("finalize-stop-partial", "cd"),
                finalization_draft(text("half a repl"), 0),
                recorded_usage(&fixture, send.value.turn.id, send.value.attempt.id, 31),
                TimestampMillis::new(31),
            )
            .expect("legacy useChatAbortController persists the partial reply");
        assert_eq!(kept.value.turn.status, GenerationTurnStatus::Succeeded);
        assert_eq!(kept.value.candidate.parts, text("half a repl"));
    }

    #[test]
    fn an_interrupted_turn_recovers_into_a_child_attempt_and_finalizes() {
        let mut fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-recovery", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let turn_id = send.value.turn.id;
        let first_attempt = send.value.attempt.id;
        let revision = drive(
            &fixture,
            turn_id,
            first_attempt,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-recovery",
            21,
        );
        let interrupt_operation = token("interrupt", "cd");
        let interrupt_usage_event_id = UsageEventId::new();
        let interrupt_revision = conversation_revision(&fixture);
        let interrupted = fixture
            .database
            .interrupt_generation(
                turn_id,
                first_attempt,
                interrupt_revision,
                revision,
                &interrupt_operation,
                interrupt_usage_event_id,
                TimestampMillis::new(30),
            )
            .expect("interrupt");
        assert_eq!(interrupted.value.status, GenerationTurnStatus::Interrupted);
        assert_eq!(
            interrupted.value.attempts[0].status,
            GenerationAttemptStatus::Interrupted
        );
        assert_eq!(interrupted.outbox.len(), 1);
        assert_eq!(
            interrupted.outbox[0].conversation_revision,
            Revision::new(interrupt_revision.get() + 1)
        );
        assert_eq!(interrupted.outbox[0].sequence, 3);
        assert_eq!(
            interrupted.outbox[0].event,
            ConversationOutboxEvent::TurnInterrupted {
                conversation_id: fixture.conversation_id,
                branch_id: fixture.branch_id,
                turn_id,
                attempt_id: first_attempt,
                usage_event_id: interrupt_usage_event_id,
                used_memory_revision_ids: Vec::new(),
                at: TimestampMillis::new(30),
            }
        );
        let interrupted_replay = fixture
            .database
            .interrupt_generation(
                turn_id,
                first_attempt,
                Revision::new(99),
                Revision::new(99),
                &interrupt_operation,
                interrupt_usage_event_id,
                TimestampMillis::new(300),
            )
            .expect("replay interrupt");
        assert_eq!(interrupted_replay.value, interrupted.value);
        assert_eq!(interrupted_replay.outbox, interrupted.outbox);

        let recover_operation = token("recover", "cd");
        let recover_revision = conversation_revision(&fixture);
        let recovered = fixture
            .database
            .recover_generation(
                turn_id,
                first_attempt,
                recover_revision,
                interrupted.value.revision,
                &recover_operation,
                TimestampMillis::new(31),
            )
            .expect("recover");
        assert_eq!(
            recovered.value.turn.status,
            GenerationTurnStatus::Recovering
        );
        assert_eq!(recovered.value.turn.attempts.len(), 2);
        assert_eq!(recovered.value.attempt.ordinal, 1);
        assert_eq!(
            recovered.value.attempt.parent_attempt_id,
            Some(first_attempt)
        );
        assert_eq!(
            recovered.value.attempt.status,
            GenerationAttemptStatus::Created
        );
        assert_eq!(
            recovered.value.attempt.job_idempotency_key,
            attempt_job_idempotency_key(turn_id, recovered.value.attempt.id)
        );
        assert_eq!(recovered.outbox.len(), 1);
        assert_eq!(
            recovered.outbox[0].conversation_revision,
            Revision::new(recover_revision.get() + 1)
        );
        assert_eq!(recovered.outbox[0].sequence, 4);
        assert_eq!(
            recovered.outbox[0].event,
            ConversationOutboxEvent::TurnRecovering {
                conversation_id: fixture.conversation_id,
                branch_id: fixture.branch_id,
                turn_id,
                previous_attempt_id: first_attempt,
                attempt_id: recovered.value.attempt.id,
                at: TimestampMillis::new(31),
            }
        );
        let recovered_replay = fixture
            .database
            .recover_generation(
                turn_id,
                first_attempt,
                Revision::new(99),
                Revision::new(99),
                &recover_operation,
                TimestampMillis::new(301),
            )
            .expect("replay recovery");
        assert_eq!(recovered_replay.value, recovered.value);
        assert_eq!(recovered_replay.outbox, recovered.outbox);

        let child = recovered.value.attempt.id;
        let child_revision = drive(
            &fixture,
            turn_id,
            child,
            &[GenerationTurnStatus::Running],
            "drive-child",
            32,
        );
        let child_interrupted = fixture
            .database
            .interrupt_generation(
                turn_id,
                child,
                conversation_revision(&fixture),
                child_revision,
                &token("interrupt-child", "cd"),
                UsageEventId::new(),
                TimestampMillis::new(33),
            )
            .expect("interrupt child");
        let child_recovered = fixture
            .database
            .recover_generation(
                turn_id,
                child,
                conversation_revision(&fixture),
                child_interrupted.value.revision,
                &token("recover-child", "cd"),
                TimestampMillis::new(34),
            )
            .expect("recover child");
        let first_recovery_replay = fixture
            .database
            .recover_generation(
                turn_id,
                first_attempt,
                Revision::new(99),
                Revision::new(99),
                &recover_operation,
                TimestampMillis::new(301),
            )
            .expect("replay first recovery after nested recovery");
        assert_eq!(first_recovery_replay.value.turn, child_recovered.value.turn);
        assert_eq!(first_recovery_replay.value.attempt.id, child);
        assert_eq!(first_recovery_replay.outbox, recovered.outbox);

        let final_attempt = child_recovered.value.attempt.id;
        let revision = drive(
            &fixture,
            turn_id,
            final_attempt,
            &[GenerationTurnStatus::Running],
            "drive-final-child",
            35,
        );
        let finalized = fixture
            .database
            .finalize_generation(
                turn_id,
                final_attempt,
                conversation_revision(&fixture),
                revision,
                &token("finalize-recovered", "cd"),
                finalization_draft(text("recovered output"), 0),
                UsageEventId::new(),
                TimestampMillis::new(40),
            )
            .expect("finalize the recovered attempt");
        assert_eq!(finalized.value.turn.status, GenerationTurnStatus::Succeeded);
        assert_eq!(finalized.value.candidate.attempt_id, final_attempt);
        assert_eq!(finalized.value.turn.attempts.len(), 3);
        fixture.revision = conversation_revision(&fixture);
        ConversationReader::get(fixture.database.as_ref(), fixture.conversation_id)
            .expect("aggregate");
    }

    #[test]
    fn cancellation_settles_with_or_without_a_request() {
        let mut fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-cancel-requested", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let requested = fixture
            .database
            .request_cancellation(
                &CancelGeneration {
                    conversation_id: fixture.conversation_id,
                    turn_id: send.value.turn.id,
                    attempt_id: send.value.attempt.id,
                    expected_revision: conversation_revision(&fixture),
                    expected_turn_revision: Revision::INITIAL,
                    operation: token("cancel-request", "cd"),
                },
                TimestampMillis::new(21),
            )
            .expect("request");
        assert_eq!(requested.outbox.len(), 1);
        assert!(matches!(
            requested.outbox[0].event,
            ConversationOutboxEvent::TurnCancellationRequested { .. }
        ));

        let wrong_attempt = SettleCancellation {
            conversation_id: fixture.conversation_id,
            turn_id: send.value.turn.id,
            attempt_id: GenerationAttemptId::new(),
            expected_revision: conversation_revision(&fixture),
            expected_turn_revision: requested.value.revision,
            operation: token("settle-wrong-attempt", "cd"),
            usage_event_id: UsageEventId::new(),
        };
        assert_eq!(
            fixture
                .database
                .settle_cancellation(&wrong_attempt, TimestampMillis::new(22)),
            Err(ConversationRepositoryError::NotFound)
        );

        let usage_event_id = UsageEventId::new();
        let settled = fixture
            .database
            .settle_cancellation(
                &SettleCancellation {
                    attempt_id: send.value.attempt.id,
                    operation: token("settle-request", "cd"),
                    usage_event_id,
                    ..wrong_attempt
                },
                TimestampMillis::new(23),
            )
            .expect("settle");
        assert_eq!(settled.value.turn.status, GenerationTurnStatus::Cancelled);
        assert_eq!(settled.value.usage_event_id, usage_event_id);
        assert_eq!(
            settled.value.turn.attempts[0].status,
            GenerationAttemptStatus::Cancelled
        );
        assert!(matches!(
            settled.outbox[0].event,
            ConversationOutboxEvent::TurnCancelled { .. }
        ));
        let replay = fixture
            .database
            .settle_cancellation(
                &SettleCancellation {
                    attempt_id: send.value.attempt.id,
                    operation: token("settle-request", "cd"),
                    usage_event_id,
                    expected_revision: Revision::new(99),
                    ..wrong_attempt
                },
                TimestampMillis::new(24),
            )
            .expect("settle replay");
        assert_eq!(replay.operation, settled.operation);
        assert_eq!(replay.outbox, settled.outbox);
        assert_eq!(replay.value.turn.status, GenerationTurnStatus::Cancelled);

        fixture.revision = conversation_revision(&fixture);
        let direct = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-cancel-direct", "cd", text("again")),
                TimestampMillis::new(30),
            )
            .expect("second send");
        let settled_from_created = fixture
            .database
            .settle_cancellation(
                &SettleCancellation {
                    conversation_id: fixture.conversation_id,
                    turn_id: direct.value.turn.id,
                    attempt_id: direct.value.attempt.id,
                    expected_revision: conversation_revision(&fixture),
                    expected_turn_revision: Revision::INITIAL,
                    operation: token("settle-created", "cd"),
                    usage_event_id: UsageEventId::new(),
                },
                TimestampMillis::new(31),
            )
            .expect("settle from created");
        assert_eq!(
            settled_from_created.value.turn.status,
            GenerationTurnStatus::Cancelled
        );
    }

    #[test]
    fn settlement_rejects_ineligible_statuses_and_stale_revisions() {
        let fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-settle-guards", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let turn_id = send.value.turn.id;
        let attempt_id = send.value.attempt.id;
        let draft = || finalization_draft(text("generated"), 0);

        assert_eq!(
            fixture.database.finalize_generation(
                turn_id,
                attempt_id,
                conversation_revision(&fixture),
                Revision::INITIAL,
                &token("finalize-created", "cd"),
                draft(),
                UsageEventId::new(),
                TimestampMillis::new(21),
            ),
            Err(ConversationRepositoryError::Conflict),
            "a created turn has produced nothing to finalize"
        );
        assert_eq!(
            fixture.database.fail_generation(
                turn_id,
                attempt_id,
                conversation_revision(&fixture),
                Revision::INITIAL,
                &token("fail-created", "cd"),
                GenerationFailureCode::Internal,
                UsageEventId::new(),
                TimestampMillis::new(22),
            ),
            Err(ConversationRepositoryError::Conflict),
            "created has no legal edge to failed"
        );
        assert_eq!(
            fixture.database.recover_generation(
                turn_id,
                attempt_id,
                conversation_revision(&fixture),
                Revision::INITIAL,
                &token("recover-created", "cd"),
                TimestampMillis::new(23),
            ),
            Err(ConversationRepositoryError::Conflict)
        );

        let revision = drive(
            &fixture,
            turn_id,
            attempt_id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-guards",
            24,
        );
        assert_eq!(
            fixture.database.finalize_generation(
                turn_id,
                attempt_id,
                Revision::new(99),
                revision,
                &token("finalize-stale-conversation", "cd"),
                draft(),
                UsageEventId::new(),
                TimestampMillis::new(30),
            ),
            Err(ConversationRepositoryError::StaleRevision {
                expected: Revision::new(99),
                actual: conversation_revision(&fixture),
            })
        );
        assert_eq!(
            fixture.database.finalize_generation(
                turn_id,
                attempt_id,
                conversation_revision(&fixture),
                Revision::new(99),
                &token("finalize-stale-turn", "cd"),
                draft(),
                UsageEventId::new(),
                TimestampMillis::new(31),
            ),
            Err(ConversationRepositoryError::StaleRevision {
                expected: Revision::new(99),
                actual: revision,
            })
        );
    }

    #[test]
    fn a_usage_event_is_recorded_once_per_conversation() {
        let mut fixture = direct_fixture();
        let first = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-usage-one", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let usage_event_id = UsageEventId::new();
        let revision = drive(
            &fixture,
            first.value.turn.id,
            first.value.attempt.id,
            &[GenerationTurnStatus::Preparing],
            "drive-usage-one",
            21,
        );
        fixture
            .database
            .fail_generation(
                first.value.turn.id,
                first.value.attempt.id,
                conversation_revision(&fixture),
                revision,
                &token("fail-usage-one", "cd"),
                GenerationFailureCode::Internal,
                usage_event_id,
                TimestampMillis::new(30),
            )
            .expect("first failure");

        fixture.revision = conversation_revision(&fixture);
        let second = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-usage-two", "cd", text("again")),
                TimestampMillis::new(40),
            )
            .expect("second send");
        let revision = drive(
            &fixture,
            second.value.turn.id,
            second.value.attempt.id,
            &[GenerationTurnStatus::Preparing],
            "drive-usage-two",
            41,
        );
        assert_eq!(
            fixture.database.fail_generation(
                second.value.turn.id,
                second.value.attempt.id,
                conversation_revision(&fixture),
                revision,
                &token("fail-usage-two", "cd"),
                GenerationFailureCode::Internal,
                usage_event_id,
                TimestampMillis::new(50),
            ),
            Err(ConversationRepositoryError::Conflict)
        );
    }

    #[test]
    fn finalize_replays_its_records_and_rolls_back_a_failed_write() {
        let fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-finalize-replay", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let turn_id = send.value.turn.id;
        let attempt_id = send.value.attempt.id;
        let revision = drive(
            &fixture,
            turn_id,
            attempt_id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-finalize-replay",
            21,
        );

        fixture
            .database
            .connection()
            .expect("connection")
            .execute_batch(
                "CREATE TRIGGER fail_test_usage BEFORE INSERT ON conversation_usage_refs BEGIN SELECT RAISE(ABORT, 'test rollback'); END;",
            )
            .expect("failure trigger");
        let usage_event_id = UsageEventId::new();
        assert!(matches!(
            fixture.database.finalize_generation(
                turn_id,
                attempt_id,
                conversation_revision(&fixture),
                revision,
                &token("finalize-rollback", "cd"),
                finalization_draft(text("generated"), 0),
                usage_event_id,
                TimestampMillis::new(30),
            ),
            Err(ConversationRepositoryError::Storage { .. })
        ));
        for table in [
            "conversation_message_candidates",
            "conversation_usage_refs",
            "candidate_media_refs",
        ] {
            let count: i64 = scalar(
                &fixture.database,
                &format!("SELECT count(*) FROM {table} WHERE conversation_id = ?1"),
                &fixture.conversation_id.to_string(),
            );
            assert_eq!(count, 0, "rows leaked in {table}");
        }
        let messages: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM conversation_messages WHERE conversation_id = ?1",
            &fixture.conversation_id.to_string(),
        );
        assert_eq!(messages, 1, "the assistant message was rolled back");
        assert_eq!(turn_revision(&fixture, turn_id), revision);

        fixture
            .database
            .connection()
            .expect("connection")
            .execute_batch("DROP TRIGGER fail_test_usage")
            .expect("drop trigger");
        let finalize_token = token("finalize-replayed", "cd");
        let first = fixture
            .database
            .finalize_generation(
                turn_id,
                attempt_id,
                conversation_revision(&fixture),
                revision,
                &finalize_token,
                finalization_draft(text("generated"), 0),
                usage_event_id,
                TimestampMillis::new(40),
            )
            .expect("finalize");
        let replay = fixture
            .database
            .finalize_generation(
                turn_id,
                attempt_id,
                Revision::new(99),
                Revision::new(99),
                &finalize_token,
                finalization_draft(text("generated"), 0),
                usage_event_id,
                TimestampMillis::new(41),
            )
            .expect("replay ignores the stale expectations it never re-checks");
        assert_eq!(replay.operation, first.operation);
        assert_eq!(replay.outbox, first.outbox);
        assert_eq!(replay.value.candidate.id, first.value.candidate.id);
        assert_eq!(replay.value.turn.status, GenerationTurnStatus::Succeeded);

        let candidates: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM conversation_message_candidates WHERE conversation_id = ?1",
            &fixture.conversation_id.to_string(),
        );
        assert_eq!(candidates, 1);
    }

    #[test]
    fn a_stale_head_blocks_retry_at_begin_and_finalize() {
        let mut fixture = direct_fixture();
        let first = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-orphan-one", "cd", text("first")),
                TimestampMillis::new(20),
            )
            .expect("first send");
        settle_failed(&fixture, &first.value.turn, 21);
        fixture.revision = conversation_revision(&fixture);
        let second = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-orphan-two", "cd", text("second")),
                TimestampMillis::new(30),
            )
            .expect("second send");
        settle_succeeded(&fixture, &second.value.turn, 31);
        fixture.revision = conversation_revision(&fixture);

        assert_eq!(
            fixture.database.begin_retry(
                &RetryGeneration {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    turn_id: first.value.turn.id,
                    expected_revision: fixture.revision,
                    expected_turn_revision: turn_revision(&fixture, first.value.turn.id),
                    operation: token("retry-orphan", "cd"),
                },
                TimestampMillis::new(40)
            ),
            Err(ConversationRepositoryError::Conflict),
            "the failed turn's parent is no longer the branch head"
        );

        let live = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-orphan-three", "cd", text("third")),
                TimestampMillis::new(50),
            )
            .expect("third send");
        let revision = drive(
            &fixture,
            live.value.turn.id,
            live.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-orphan",
            51,
        );
        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversation_branches SET head_message_id = NULL WHERE conversation_id = ?1 AND id = ?2",
                params![
                    fixture.conversation_id.to_string(),
                    fixture.branch_id.to_string(),
                ],
            )
            .expect("raw head move: no port retracts a head yet");
        assert_eq!(
            fixture.database.finalize_generation(
                live.value.turn.id,
                live.value.attempt.id,
                conversation_revision(&fixture),
                revision,
                &token("finalize-orphan", "cd"),
                finalization_draft(text("generated"), 0),
                UsageEventId::new(),
                TimestampMillis::new(60),
            ),
            Err(ConversationRepositoryError::Conflict),
            "the head moved under the running turn"
        );
        let messages: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM conversation_messages WHERE conversation_id = ?1",
            &fixture.conversation_id.to_string(),
        );
        assert_eq!(messages, 4, "the rolled-back finalize wrote no message");
    }

    #[test]
    fn finalize_confirms_the_derived_ordinal_and_the_settled_usage_event() {
        let fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-ordinal", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let turn_id = send.value.turn.id;
        let attempt_id = send.value.attempt.id;
        let revision = drive(
            &fixture,
            turn_id,
            attempt_id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-ordinal",
            21,
        );
        assert_eq!(
            fixture.database.finalize_generation(
                turn_id,
                attempt_id,
                conversation_revision(&fixture),
                revision,
                &token("finalize-bad-ordinal", "cd"),
                finalization_draft(text("generated"), 3),
                UsageEventId::new(),
                TimestampMillis::new(30),
            ),
            Err(invalid("finalization.ordinal"))
        );
        assert_eq!(
            fixture.database.finalize_generation(
                turn_id,
                attempt_id,
                conversation_revision(&fixture),
                revision,
                &token("finalize-bad-outcome", "cd"),
                FinalizationDraft {
                    outcome: GenerationCheckpointEvent::CandidateReady {
                        candidate_id: MessageCandidateId::new()
                    },
                    ..finalization_draft(text("generated"), 0)
                },
                UsageEventId::new(),
                TimestampMillis::new(31),
            ),
            Err(invalid("finalization.outcome"))
        );

        let usage_event_id = UsageEventId::new();
        let finalize_token = token("finalize-usage-check", "cd");
        fixture
            .database
            .finalize_generation(
                turn_id,
                attempt_id,
                conversation_revision(&fixture),
                revision,
                &finalize_token,
                finalization_draft(text("generated"), 0),
                usage_event_id,
                TimestampMillis::new(40),
            )
            .expect("finalize");
        assert_eq!(
            fixture.database.finalize_generation(
                turn_id,
                attempt_id,
                conversation_revision(&fixture),
                turn_revision(&fixture, turn_id),
                &finalize_token,
                finalization_draft(text("generated"), 0),
                UsageEventId::new(),
                TimestampMillis::new(41),
            ),
            Err(ConversationRepositoryError::Conflict),
            "the settled attempt's usage event is authoritative on replay"
        );
    }

    #[test]
    fn retention_deltas_are_attributed_to_their_owning_candidate() {
        let mut fixture = direct_fixture();
        let first_asset = stage_media_asset(&fixture.database, "11");
        let second_asset = stage_media_asset(&fixture.database, "22");
        let media = |asset_id| {
            vec![MessagePart::MediaAsset {
                asset_id,
                role: lettuce_conversations::MediaAssetRole::Inline,
            }]
        };
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-deltas", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let revision = drive(
            &fixture,
            send.value.turn.id,
            send.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-deltas-one",
            21,
        );
        let first = fixture
            .database
            .finalize_generation(
                send.value.turn.id,
                send.value.attempt.id,
                conversation_revision(&fixture),
                revision,
                &token("finalize-deltas-one", "cd"),
                finalization_draft(media(first_asset), 0),
                UsageEventId::new(),
                TimestampMillis::new(30),
            )
            .expect("first finalize");
        fixture.revision = conversation_revision(&fixture);

        let regenerate = fixture
            .database
            .begin_regenerate(
                &RegenerateCandidate {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    message_id: first.value.assistant_message.id,
                    turn_id: send.value.turn.id,
                    expected_revision: fixture.revision,
                    expected_turn_revision: turn_revision(&fixture, send.value.turn.id),
                    operation: token("regen-deltas", "cd"),
                    active_candidate_id: first.value.candidate.id,
                    guidance: None,
                    model_override: None,
                    forced_speaker: None,
                    swap_roles: false,
                },
                TimestampMillis::new(40),
            )
            .expect("regenerate");
        let revision = drive(
            &fixture,
            regenerate.value.turn.id,
            regenerate.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-deltas-two",
            41,
        );
        let second = fixture
            .database
            .finalize_generation(
                regenerate.value.turn.id,
                regenerate.value.attempt.id,
                conversation_revision(&fixture),
                revision,
                &token("finalize-deltas-two", "cd"),
                finalization_draft(media(second_asset), 1),
                UsageEventId::new(),
                TimestampMillis::new(50),
            )
            .expect("second finalize");

        assert_eq!(second.outbox.len(), 3);
        let ConversationOutboxEvent::AssetReferencesChanged {
            candidate_id: Some(new_owner),
            changes: new_changes,
            ..
        } = &second.outbox[1].event
        else {
            panic!("expected the new candidate's asset event");
        };
        assert_eq!(*new_owner, second.value.candidate.id);
        assert_eq!(new_changes.len(), 1);
        assert_eq!(new_changes[0].asset_id, second_asset);
        assert_eq!(new_changes[0].state, AssetReferenceState::Active);
        assert_eq!(
            new_changes[0].retainer,
            lettuce_media::AssetRetainer::MessageCandidate(second.value.candidate.id)
        );
        let ConversationOutboxEvent::AssetReferencesChanged {
            candidate_id: Some(prior_owner),
            changes: prior_changes,
            ..
        } = &second.outbox[2].event
        else {
            panic!("expected the prior candidate's asset event");
        };
        assert_eq!(*prior_owner, first.value.candidate.id);
        assert_eq!(prior_changes.len(), 1);
        assert_eq!(prior_changes[0].asset_id, first_asset);
        assert_eq!(prior_changes[0].state, AssetReferenceState::Historical);
        assert_eq!(
            prior_changes[0].retainer,
            lettuce_media::AssetRetainer::MessageCandidate(first.value.candidate.id)
        );
        assert_eq!(second.value.asset_reference_deltas.len(), 2);

        let replay = fixture
            .database
            .finalize_generation(
                regenerate.value.turn.id,
                regenerate.value.attempt.id,
                Revision::new(99),
                Revision::new(99),
                &token("finalize-deltas-two", "cd"),
                finalization_draft(media(second_asset), 1),
                second.value.usage_event_id,
                TimestampMillis::new(60),
            )
            .expect("replay");
        assert_eq!(
            replay.value.asset_reference_deltas, second.value.asset_reference_deltas,
            "replayed deltas come from the recorded events"
        );

        let outbox = ConversationReader::page_outbox(
            fixture.database.as_ref(),
            fixture.conversation_id,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(50),
            },
        )
        .expect("outbox page");
        let sequences: Vec<u64> = outbox.items.iter().map(|record| record.sequence).collect();
        assert_eq!(
            sequences,
            (1..=u64::try_from(outbox.items.len()).expect("len")).collect::<Vec<_>>()
        );
        for record in &second.outbox {
            assert!(
                outbox.items.contains(record),
                "the finalize records read back unchanged"
            );
        }
    }

    #[test]
    fn a_regenerated_message_flip_requires_the_expected_active_candidate() {
        let mut fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-flip", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let (message_id, first_candidate) = settle_succeeded(&fixture, &send.value.turn, 21);
        fixture.revision = conversation_revision(&fixture);
        let regenerate = fixture
            .database
            .begin_regenerate(
                &RegenerateCandidate {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    message_id,
                    turn_id: send.value.turn.id,
                    expected_revision: fixture.revision,
                    expected_turn_revision: turn_revision(&fixture, send.value.turn.id),
                    operation: token("regen-flip", "cd"),
                    active_candidate_id: first_candidate,
                    guidance: None,
                    model_override: None,
                    forced_speaker: None,
                    swap_roles: false,
                },
                TimestampMillis::new(80),
            )
            .expect("regenerate");
        let revision = drive(
            &fixture,
            regenerate.value.turn.id,
            regenerate.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-flip",
            81,
        );
        let intruder = MessageCandidateId::new();
        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "INSERT INTO conversation_message_candidates (conversation_id, id, message_id, branch_id, turn_id, attempt_id, author_participant_id, ordinal, parts_json, model_json, created_at, provider_replay_artifact_id, provider_replay_retention) SELECT conversation_id, ?3, message_id, branch_id, turn_id, attempt_id, author_participant_id, 1, parts_json, model_json, created_at, NULL, NULL FROM conversation_message_candidates WHERE conversation_id = ?1 AND id = ?2",
                params![
                    fixture.conversation_id.to_string(),
                    first_candidate.to_string(),
                    intruder.to_string(),
                ],
            )
            .expect("raw sibling candidate: choose_candidate arrives in a later slice");
        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversation_messages SET active_candidate_id = ?3 WHERE conversation_id = ?1 AND id = ?2",
                params![
                    fixture.conversation_id.to_string(),
                    message_id.to_string(),
                    intruder.to_string(),
                ],
            )
            .expect("raw active candidate move");
        assert_eq!(
            fixture.database.finalize_generation(
                regenerate.value.turn.id,
                regenerate.value.attempt.id,
                conversation_revision(&fixture),
                revision,
                &token("finalize-flip", "cd"),
                finalization_draft(text("second take"), 2),
                UsageEventId::new(),
                TimestampMillis::new(90),
            ),
            Err(ConversationRepositoryError::Conflict),
            "the active candidate moved under the regeneration"
        );
    }

    #[test]
    fn cancellation_tokens_do_not_impersonate_each_other() {
        let mut fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-cancel-tokens", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let request_token = token("cancel-token-request", "cd");
        let requested = fixture
            .database
            .request_cancellation(
                &CancelGeneration {
                    conversation_id: fixture.conversation_id,
                    turn_id: send.value.turn.id,
                    attempt_id: send.value.attempt.id,
                    expected_revision: conversation_revision(&fixture),
                    expected_turn_revision: Revision::INITIAL,
                    operation: request_token.clone(),
                },
                TimestampMillis::new(21),
            )
            .expect("request");
        fixture
            .database
            .settle_cancellation(
                &SettleCancellation {
                    conversation_id: fixture.conversation_id,
                    turn_id: send.value.turn.id,
                    attempt_id: send.value.attempt.id,
                    expected_revision: conversation_revision(&fixture),
                    expected_turn_revision: requested.value.revision,
                    operation: token("cancel-token-settle", "cd"),
                    usage_event_id: UsageEventId::new(),
                },
                TimestampMillis::new(22),
            )
            .expect("settle");

        assert_eq!(
            fixture.database.settle_cancellation(
                &SettleCancellation {
                    conversation_id: fixture.conversation_id,
                    turn_id: send.value.turn.id,
                    attempt_id: send.value.attempt.id,
                    expected_revision: conversation_revision(&fixture),
                    expected_turn_revision: Revision::INITIAL,
                    operation: request_token.clone(),
                    usage_event_id: UsageEventId::new(),
                },
                TimestampMillis::new(23),
            ),
            Err(ConversationRepositoryError::Conflict),
            "the request record does not describe a settled usage event"
        );

        fixture.revision = conversation_revision(&fixture);
        let other = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-cancel-tokens-two", "cd", text("again")),
                TimestampMillis::new(30),
            )
            .expect("second send");
        assert_eq!(
            fixture.database.request_cancellation(
                &CancelGeneration {
                    conversation_id: fixture.conversation_id,
                    turn_id: other.value.turn.id,
                    attempt_id: other.value.attempt.id,
                    expected_revision: conversation_revision(&fixture),
                    expected_turn_revision: Revision::INITIAL,
                    operation: request_token,
                },
                TimestampMillis::new(31),
            ),
            Err(ConversationRepositoryError::Conflict),
            "a cancellation token belongs to the turn it was minted for"
        );
        assert_eq!(
            fixture.database.request_cancellation(
                &CancelGeneration {
                    conversation_id: fixture.conversation_id,
                    turn_id: other.value.turn.id,
                    attempt_id: other.value.attempt.id,
                    expected_revision: Revision::new(0),
                    expected_turn_revision: Revision::INITIAL,
                    operation: token("cancel-zero", "cd"),
                },
                TimestampMillis::new(32),
            ),
            Err(ConversationRepositoryError::Invalid(
                lettuce_conversations::ValidationError::ZeroRevision
            ))
        );
    }

    fn staged_model(database: &Database) -> ModelSelectionSnapshot {
        let source_id = ModelProfileId::new();
        let (reference, draft) = artifact(SnapshotSource::Model(source_id), b"policy model");
        lettuce_conversations::ConversationArtifactStore::put_snapshot(database, draft)
            .expect("stage model artifact");
        ModelSelectionSnapshot {
            snapshot_ref: reference,
            source_id,
            source_revision: Revision::INITIAL,
            provider_account_id: lettuce_types::ProviderAccountId::new(),
            provider_account_revision: Revision::INITIAL,
            provider_protocol: lettuce_models::ProviderProtocol::OpenAiCompatible,
            external_model_id: "policy-model".into(),
            display_name: "Policy Model".into(),
            context_length: None,
            max_output_tokens: None,
        }
    }

    /// send → finalize → regenerate → finalize, leaving one assistant message
    /// with two candidates and the newer one active.
    fn two_candidates(
        fixture: &mut Fixture,
        key: &str,
    ) -> (MessageId, MessageCandidateId, MessageCandidateId) {
        let send = fixture
            .database
            .begin_send(
                &send_command(fixture, &format!("{key}-send"), "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let (message_id, first) = settle_succeeded(fixture, &send.value.turn, 21);
        fixture.revision = conversation_revision(fixture);
        let regenerate = fixture
            .database
            .begin_regenerate(
                &RegenerateCandidate {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    message_id,
                    turn_id: send.value.turn.id,
                    expected_revision: fixture.revision,
                    expected_turn_revision: turn_revision(fixture, send.value.turn.id),
                    operation: token(&format!("{key}-regen"), "cd"),
                    active_candidate_id: first,
                    guidance: None,
                    model_override: None,
                    forced_speaker: None,
                    swap_roles: false,
                },
                TimestampMillis::new(80),
            )
            .expect("regenerate");
        let revision = drive(
            fixture,
            regenerate.value.turn.id,
            regenerate.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            &format!("{key}-drive"),
            81,
        );
        let second = fixture
            .database
            .finalize_generation(
                regenerate.value.turn.id,
                regenerate.value.attempt.id,
                conversation_revision(fixture),
                revision,
                &token(&format!("{key}-finalize"), "cd"),
                finalization_draft(text("second take"), 1),
                recorded_usage(
                    fixture,
                    regenerate.value.turn.id,
                    regenerate.value.attempt.id,
                    90,
                ),
                TimestampMillis::new(90),
            )
            .expect("second finalize")
            .value
            .candidate
            .id;
        fixture.revision = conversation_revision(fixture);
        (message_id, first, second)
    }

    fn outbox_reads_back(
        fixture: &Fixture,
        expected: &[lettuce_conversations::ConversationOutboxRecord],
    ) {
        let page = ConversationReader::page_outbox(
            fixture.database.as_ref(),
            fixture.conversation_id,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(100),
            },
        )
        .expect("outbox page");
        let sequences: Vec<u64> = page.items.iter().map(|record| record.sequence).collect();
        assert_eq!(
            sequences,
            (1..=u64::try_from(page.items.len()).expect("len")).collect::<Vec<_>>()
        );
        for record in expected {
            assert!(
                page.items.contains(record),
                "outbox record read back changed"
            );
        }
    }

    #[test]
    fn choosing_an_older_candidate_moves_the_render_source() {
        let mut fixture = direct_fixture();
        let (message_id, first, second) = two_candidates(&mut fixture, "choose");
        let chosen = fixture
            .database
            .choose_candidate(
                &ChooseCandidate {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    candidate_id: first,
                    expected_revision: fixture.revision,
                    operation: token("choose-first", "cd"),
                },
                TimestampMillis::new(100),
            )
            .expect("choose");
        assert_eq!(
            chosen.value.active_render_source,
            lettuce_conversations::MessageRenderSource::Candidate(first)
        );
        assert!(matches!(
            chosen.outbox[0].event,
            ConversationOutboxEvent::CandidateChosen { .. }
        ));
        outbox_reads_back(&fixture, &chosen.outbox);
        fixture.revision = conversation_revision(&fixture);

        let replay = fixture
            .database
            .choose_candidate(
                &ChooseCandidate {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    candidate_id: first,
                    expected_revision: Revision::new(99),
                    operation: token("choose-first", "cd"),
                },
                TimestampMillis::new(101),
            )
            .expect("replay");
        assert_eq!(replay.operation, chosen.operation);
        assert_eq!(replay.outbox, chosen.outbox);

        assert_eq!(
            fixture.database.choose_candidate(
                &ChooseCandidate {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    candidate_id: MessageCandidateId::new(),
                    expected_revision: fixture.revision,
                    operation: token("choose-unknown", "cd"),
                },
                TimestampMillis::new(102),
            ),
            Err(ConversationRepositoryError::NotFound)
        );

        let regenerate = fixture
            .database
            .begin_regenerate(
                &RegenerateCandidate {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    message_id,
                    turn_id: chosen_turn(&fixture, first),
                    expected_revision: fixture.revision,
                    expected_turn_revision: turn_revision(&fixture, chosen_turn(&fixture, first)),
                    operation: token("choose-then-regen", "cd"),
                    active_candidate_id: first,
                    guidance: None,
                    model_override: None,
                    forced_speaker: None,
                    swap_roles: false,
                },
                TimestampMillis::new(110),
            )
            .expect("regenerate follows the chosen candidate");
        assert_eq!(
            regenerate.value.turn.target,
            GenerationTarget::ExistingCandidate {
                message_id,
                prior_candidate_id: first
            }
        );
        fixture.revision = conversation_revision(&fixture);
        assert_eq!(
            fixture.database.choose_candidate(
                &ChooseCandidate {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    candidate_id: second,
                    expected_revision: fixture.revision,
                    operation: token("choose-during-generation", "cd"),
                },
                TimestampMillis::new(111),
            ),
            Err(ConversationRepositoryError::Conflict),
            "a live turn owns the render source"
        );
    }

    fn chosen_turn(fixture: &Fixture, candidate_id: MessageCandidateId) -> GenerationTurnId {
        let value: String = scalar(
            &fixture.database,
            "SELECT turn_id FROM conversation_message_candidates WHERE id = ?1",
            &candidate_id.to_string(),
        );
        value.parse().expect("turn id")
    }

    #[test]
    fn candidate_scene_follow_ups_survive_backup_with_their_independent_prompts() {
        use lettuce_conversations::SceneFollowUpRepository;
        let mut fixture = direct_fixture();
        let (message_id, first, second) = two_candidates(&mut fixture, "backup-scenes");
        let cast = lettuce_conversations::SceneCastSelection {
            character_ids: vec![lettuce_types::CharacterId::new()],
            include_persona: true,
        };
        for (candidate, prompt) in [(first, "First harbor"), (second, "Second harbor")] {
            fixture
                .database
                .ensure_follow_up(lettuce_conversations::EnsureSceneFollowUp {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    target: lettuce_conversations::SceneFollowUpTarget::Candidate(candidate),
                    prompt,
                    mode: lettuce_conversations::SceneFollowUpMode::AskFirst,
                    cast: (candidate == first).then_some(&cast),
                    now: TimestampMillis::new(100),
                })
                .expect("follow-up");
        }
        store_fixture_model_snapshots(&fixture.database);
        let graph =
            crate::backup::restore_writer::tests::assert_backup_round_trip(&fixture.database);
        assert_eq!(graph.conversation_history.scene_follow_ups.len(), 2);
        assert_eq!(
            graph
                .conversation_history
                .scene_follow_ups
                .iter()
                .filter_map(|follow_up| follow_up.cast.as_ref())
                .collect::<Vec<_>>(),
            [&cast]
        );
        assert!(
            graph
                .conversation_history
                .scene_follow_ups
                .iter()
                .any(|follow_up| follow_up.prompt == "First harbor")
        );
        assert!(
            graph
                .conversation_history
                .scene_follow_ups
                .iter()
                .any(|follow_up| follow_up.prompt == "Second harbor")
        );
    }

    #[test]
    fn a_scene_image_completed_during_empty_cancelled_regeneration_remains_visible() {
        let mut fixture = direct_fixture();
        let (message_id, _, candidate_id) = two_candidates(&mut fixture, "empty-cancel-scene");
        let source_turn = chosen_turn(&fixture, candidate_id);
        let regenerated = fixture
            .database
            .begin_regenerate(
                &RegenerateCandidate {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    message_id,
                    turn_id: source_turn,
                    expected_revision: fixture.revision,
                    expected_turn_revision: turn_revision(&fixture, source_turn),
                    operation: token("empty-cancel-scene-regen-second", "cd"),
                    active_candidate_id: candidate_id,
                    guidance: None,
                    model_override: None,
                    forced_speaker: None,
                    swap_roles: false,
                },
                TimestampMillis::new(101),
            )
            .expect("regenerate");
        let asset_id = stage_media_asset(&fixture.database, "33");
        fixture
            .database
            .attach_scene_media(
                &lettuce_conversations::AttachSceneMedia {
                    complete_deferred: false,
                    conversation_id: fixture.conversation_id,
                    message_id,
                    target: lettuce_conversations::SceneFollowUpTarget::Candidate(candidate_id),
                    operation: token("empty-cancel-scene-attach", "cd"),
                    asset_id,
                    role: lettuce_conversations::MediaAssetRole::Attachment,
                },
                TimestampMillis::new(102),
            )
            .expect("image finishes while regeneration owns the render");
        let mut active_turn = regenerated.value.turn;
        active_turn
            .attempts
            .retain(|attempt| attempt.id == regenerated.value.attempt.id);
        settle_cancelled(&fixture, &active_turn, 103);
        fixture
            .database
            .attach_scene_media(
                &lettuce_conversations::AttachSceneMedia {
                    complete_deferred: true,
                    conversation_id: fixture.conversation_id,
                    message_id,
                    target: lettuce_conversations::SceneFollowUpTarget::Candidate(candidate_id),
                    operation: token("empty-cancel-scene-complete", "cd"),
                    asset_id,
                    role: lettuce_conversations::MediaAssetRole::Attachment,
                },
                TimestampMillis::new(200),
            )
            .expect("complete after cancellation settlement");
        let active_revision: Option<String> = scalar(
            &fixture.database,
            "SELECT active_revision_id FROM conversation_messages WHERE id = ?1",
            &message_id.to_string(),
        );
        assert!(
            active_revision.is_some(),
            "empty stopped regeneration retains the original candidate, including its completed image"
        );
    }

    #[test]
    fn a_scene_image_completed_during_continue_remains_visible_after_settlement() {
        let mut fixture = direct_fixture();
        let (message_id, _, candidate_id) = two_candidates(&mut fixture, "live-scene");
        let continued = fixture
            .database
            .begin_continue(
                &ContinueConversation {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    expected_revision: fixture.revision,
                    forced_speaker: None,
                    swap_roles: false,
                    operation: token("scene-live-continue", "cd"),
                },
                TimestampMillis::new(101),
            )
            .expect("continue");
        let asset_id = stage_media_asset(&fixture.database, "33");
        fixture
            .database
            .attach_scene_media(
                &lettuce_conversations::AttachSceneMedia {
                    complete_deferred: false,
                    conversation_id: fixture.conversation_id,
                    message_id,
                    target: lettuce_conversations::SceneFollowUpTarget::Candidate(candidate_id),
                    operation: token("scene-live-attach", "cd"),
                    asset_id,
                    role: lettuce_conversations::MediaAssetRole::Attachment,
                },
                TimestampMillis::new(102),
            )
            .expect("image finishes while continuation is live");
        settle_succeeded(&fixture, &continued.value.turn, 103);
        fixture
            .database
            .attach_scene_media(
                &lettuce_conversations::AttachSceneMedia {
                    complete_deferred: true,
                    conversation_id: fixture.conversation_id,
                    message_id,
                    target: lettuce_conversations::SceneFollowUpTarget::Candidate(candidate_id),
                    operation: token("scene-live-complete", "cd"),
                    asset_id,
                    role: lettuce_conversations::MediaAssetRole::Attachment,
                },
                TimestampMillis::new(200),
            )
            .expect("complete after committed turn settlement");
        let active_revision: Option<String> = scalar(
            &fixture.database,
            "SELECT active_revision_id FROM conversation_messages WHERE id = ?1",
            &message_id.to_string(),
        );
        assert!(
            active_revision.is_some(),
            "the completed image on the selected original candidate must be visible without reselecting it"
        );
    }

    #[test]
    fn deferred_scene_completion_preserves_candidate_edits_and_does_not_replay_removed_media() {
        let mut fixture = direct_fixture();
        let (message_id, _, candidate_id) = two_candidates(&mut fixture, "deferred-edit");
        let edit = |key: &str, text: &str, at: i64| {
            fixture
                .database
                .edit_message(
                    &EditMessage {
                        conversation_id: fixture.conversation_id,
                        message_id,
                        expected_revision: conversation_revision(&fixture),
                        operation: token(key, "cd"),
                        draft: lettuce_conversations::MessageEditDraft {
                            parts: vec![MessagePart::Text { text: text.into() }],
                            visibility: MessageVisibility::Visible,
                            pinned: true,
                            scene_edited: false,
                        },
                    },
                    TimestampMillis::new(at),
                )
                .expect("edit candidate")
        };
        edit("deferred-original-edit", "Edited before Continue", 100);
        let continued = fixture
            .database
            .begin_continue(
                &ContinueConversation {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    expected_revision: conversation_revision(&fixture),
                    forced_speaker: None,
                    swap_roles: false,
                    operation: token("deferred-edit-continue", "cd"),
                },
                TimestampMillis::new(101),
            )
            .expect("continue");
        let asset_id = stage_media_asset(&fixture.database, "33");
        let command = lettuce_conversations::AttachSceneMedia {
            complete_deferred: false,
            conversation_id: fixture.conversation_id,
            message_id,
            target: lettuce_conversations::SceneFollowUpTarget::Candidate(candidate_id),
            operation: token("deferred-edit-image", "cd"),
            asset_id,
            role: lettuce_conversations::MediaAssetRole::Attachment,
        };
        fixture
            .database
            .attach_scene_media(&command, TimestampMillis::new(102))
            .expect("historical attachment");
        settle_succeeded(&fixture, &continued.value.turn, 103);
        let completion = lettuce_conversations::AttachSceneMedia {
            complete_deferred: true,
            operation: token("deferred-edit-complete", "cd"),
            ..command
        };
        let attached = fixture
            .database
            .attach_scene_media(&completion, TimestampMillis::new(104))
            .expect("complete selected edit");
        let shown: String = scalar(
            &fixture.database,
            "SELECT active_revision_id FROM conversation_messages WHERE id = ?1",
            &message_id.to_string(),
        );
        assert_eq!(shown, attached.value.revision.id.to_string());
        assert_eq!(
            attached.value.revision.parts,
            vec![
                MessagePart::Text {
                    text: "Edited before Continue".into()
                },
                MessagePart::MediaAsset {
                    asset_id,
                    role: lettuce_conversations::MediaAssetRole::Attachment
                }
            ]
        );
        let removed = edit("deferred-remove-image", "Edited after completion", 105);
        fixture
            .database
            .attach_scene_media(&completion, TimestampMillis::new(106))
            .expect("replay completion");
        let shown: String = scalar(
            &fixture.database,
            "SELECT active_revision_id FROM conversation_messages WHERE id = ?1",
            &message_id.to_string(),
        );
        assert_eq!(shown, removed.value.revision.id.to_string());
    }

    #[test]
    fn a_late_scene_image_stays_with_its_candidate_and_replays_once() {
        let mut fixture = direct_fixture();
        let (message_id, first, second) = two_candidates(&mut fixture, "late-scene");
        let asset_id = stage_media_asset(&fixture.database, "33");
        let command = lettuce_conversations::AttachSceneMedia {
            complete_deferred: false,
            conversation_id: fixture.conversation_id,
            message_id,
            target: lettuce_conversations::SceneFollowUpTarget::Candidate(first),
            operation: token("late-scene-attach", "cd"),
            asset_id,
            role: lettuce_conversations::MediaAssetRole::Scene,
        };
        let attached = fixture
            .database
            .attach_scene_media(&command, TimestampMillis::new(101))
            .expect("attach to hidden candidate");
        let replayed = fixture
            .database
            .attach_scene_media(&command, TimestampMillis::new(102))
            .expect("attachment replay");
        assert_eq!(attached.value.revision.id, replayed.value.revision.id);
        let shown: String = scalar(
            &fixture.database,
            "SELECT active_candidate_id FROM conversation_messages WHERE id = ?1",
            &message_id.to_string(),
        );
        assert_eq!(shown, second.to_string());
        let reference: String = scalar(
            &fixture.database,
            "SELECT state FROM revision_media_refs WHERE message_revision_id = ?1",
            &attached.value.revision.id.to_string(),
        );
        assert_eq!(reference, "historical");
        fixture
            .database
            .choose_candidate(
                &ChooseCandidate {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    candidate_id: first,
                    expected_revision: conversation_revision(&fixture),
                    operation: token("show-late-scene", "cd"),
                },
                TimestampMillis::new(103),
            )
            .expect("show original candidate");
        let shown: String = scalar(
            &fixture.database,
            "SELECT active_revision_id FROM conversation_messages WHERE id = ?1",
            &message_id.to_string(),
        );
        assert_eq!(shown, attached.value.revision.id.to_string());
        let count: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM revision_media_refs WHERE message_revision_id = ?1",
            &attached.value.revision.id.to_string(),
        );
        assert_eq!(count, 1);
    }

    #[test]
    fn editing_a_message_supersedes_its_render_source() {
        let mut fixture = direct_fixture();
        let (message_id, first, second) = two_candidates(&mut fixture, "edit");
        let asset_id = stage_media_asset(&fixture.database, "33");
        let edited = fixture
            .database
            .edit_message(
                &EditMessage {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    expected_revision: fixture.revision,
                    operation: token("edit-one", "cd"),
                    draft: lettuce_conversations::MessageEditDraft {
                        parts: vec![
                            MessagePart::Text {
                                text: "edited".into(),
                            },
                            MessagePart::MediaAsset {
                                asset_id,
                                role: lettuce_conversations::MediaAssetRole::Inline,
                            },
                        ],
                        visibility: MessageVisibility::Visible,
                        pinned: true,
                        scene_edited: false,
                    },
                },
                TimestampMillis::new(100),
            )
            .expect("edit");
        assert_eq!(edited.value.revision.sequence, Revision::INITIAL);
        assert_eq!(
            edited.value.message.active_render_source,
            lettuce_conversations::MessageRenderSource::Revision(edited.value.revision.id)
        );
        assert!(edited.value.message.pinned);
        assert_eq!(edited.value.asset_reference_deltas.len(), 1);
        assert!(matches!(
            edited.outbox[0].event,
            ConversationOutboxEvent::MessageRevised { .. }
        ));
        outbox_reads_back(&fixture, &edited.outbox);
        fixture.revision = conversation_revision(&fixture);

        let replay = fixture
            .database
            .edit_message(
                &EditMessage {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    expected_revision: Revision::new(99),
                    operation: token("edit-one", "cd"),
                    draft: lettuce_conversations::MessageEditDraft {
                        parts: text("edited"),
                        visibility: MessageVisibility::Visible,
                        pinned: true,
                        scene_edited: false,
                    },
                },
                TimestampMillis::new(101),
            )
            .expect("replay");
        assert_eq!(replay.value.revision.id, edited.value.revision.id);
        assert_eq!(replay.outbox, edited.outbox);

        let restored = fixture
            .database
            .choose_candidate(
                &ChooseCandidate {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    candidate_id: first,
                    expected_revision: fixture.revision,
                    operation: token("choose-after-edit", "cd"),
                },
                TimestampMillis::new(102),
            )
            .expect("choose after edit");
        assert_eq!(
            restored.value.active_render_source,
            lettuce_conversations::MessageRenderSource::Candidate(first)
        );
        let historical: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM revision_media_refs WHERE conversation_id = ?1 AND state = 'historical'",
            &fixture.conversation_id.to_string(),
        );
        assert_eq!(historical, 1, "the edited revision's media retired");
        store_fixture_model_snapshots(&fixture.database);
        let graph =
            crate::backup::restore_writer::tests::assert_backup_round_trip(&fixture.database);
        assert!(
            graph
                .conversation_history
                .conversations
                .iter()
                .flat_map(|conversation| &conversation.messages)
                .any(|message| !message.historical_media_revision_ids.is_empty())
        );
        fixture.revision = conversation_revision(&fixture);
        let back = fixture
            .database
            .choose_candidate(
                &ChooseCandidate {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    candidate_id: second,
                    expected_revision: fixture.revision,
                    operation: token("choose-edited-variant", "cd"),
                },
                TimestampMillis::new(103),
            )
            .expect("choose the edited variant");
        assert_eq!(
            back.value.active_render_source,
            lettuce_conversations::MessageRenderSource::Revision(edited.value.revision.id),
            "legacy useChatMessageActionsController rewrote the selected variant in place"
        );
        let variants: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM conversation_message_candidates WHERE message_id = ?1",
            &message_id.to_string(),
        );
        assert_eq!(variants, 2, "an edit adds no variant");
    }

    #[test]
    fn in_flight_generation_restores_interrupted_with_a_usage_event() {
        let fixture = direct_fixture();
        fixture
            .database
            .begin_send(
                &send_command(&fixture, "in-flight-send", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        store_fixture_model_snapshots(&fixture.database);
        let graph =
            crate::backup::restore_writer::tests::assert_backup_round_trip(&fixture.database);
        let attempts = graph
            .conversation_runtime
            .conversations
            .iter()
            .flat_map(|conversation| &conversation.turns)
            .flat_map(|entry| &entry.turn.attempts)
            .collect::<Vec<_>>();
        assert_eq!(attempts.len(), 1);
        assert_eq!(
            attempts[0].status,
            lettuce_conversations::GenerationAttemptStatus::Interrupted
        );
        assert!(graph.conversation_usage.events.iter().any(|entry| {
            Some(entry.event.id) == attempts[0].usage_event_id
                && entry.event.record.outcome == lettuce_conversations::UsageOutcome::Interrupted
        }));
    }

    #[test]
    fn message_flags_apply_only_the_requested_patch() {
        let mut fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-flags", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let GenerationInput::UserMessage { message_id } = send.value.turn.input else {
            panic!("expected a user message");
        };
        fixture.revision = send.value.conversation.revision;
        let flagged = fixture
            .database
            .update_message_flags(
                &UpdateMessageFlags {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    expected_revision: fixture.revision,
                    operation: token("flags-pin", "cd"),
                    pinned: Some(true),
                    visibility: None,
                },
                TimestampMillis::new(21),
            )
            .expect("flags");
        assert!(flagged.value.pinned);
        assert_eq!(flagged.value.visibility, MessageVisibility::Visible);
        assert!(matches!(
            flagged.outbox[0].event,
            ConversationOutboxEvent::MessageFlagsChanged {
                pinned: true,
                visibility: MessageVisibility::Visible,
                ..
            }
        ));
        fixture.revision = conversation_revision(&fixture);

        let hidden = fixture
            .database
            .update_message_flags(
                &UpdateMessageFlags {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    expected_revision: fixture.revision,
                    operation: token("flags-hide", "cd"),
                    pinned: None,
                    visibility: Some(MessageVisibility::Hidden),
                },
                TimestampMillis::new(22),
            )
            .expect("hide");
        assert!(hidden.value.pinned, "the untouched flag survives");
        assert_eq!(hidden.value.visibility, MessageVisibility::Hidden);
        fixture.revision = conversation_revision(&fixture);

        let replay = fixture
            .database
            .update_message_flags(
                &UpdateMessageFlags {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    expected_revision: Revision::new(99),
                    operation: token("flags-hide", "cd"),
                    pinned: None,
                    visibility: Some(MessageVisibility::Hidden),
                },
                TimestampMillis::new(23),
            )
            .expect("replay");
        assert_eq!(replay.outbox, hidden.outbox);
        assert_eq!(
            fixture.database.update_message_flags(
                &UpdateMessageFlags {
                    conversation_id: fixture.conversation_id,
                    message_id: MessageId::new(),
                    expected_revision: fixture.revision,
                    operation: token("flags-missing", "cd"),
                    pinned: Some(false),
                    visibility: None,
                },
                TimestampMillis::new(24),
            ),
            Err(ConversationRepositoryError::NotFound)
        );
    }

    /// send → finalize, twice, leaving user/assistant/user/assistant on the
    /// root branch.
    pub(crate) fn conversation_with_two_exchanges(
        fixture: &mut Fixture,
        key: &str,
    ) -> Vec<MessageId> {
        let mut ids = Vec::new();
        for round in 0..2 {
            let send = fixture
                .database
                .begin_send(
                    &send_command(fixture, &format!("{key}-send-{round}"), "cd", text("hello")),
                    TimestampMillis::new(20 + round * 100),
                )
                .expect("send");
            let GenerationInput::UserMessage { message_id } = send.value.turn.input else {
                panic!("expected a user message");
            };
            ids.push(message_id);
            let (assistant, _) = settle_succeeded(fixture, &send.value.turn, 21 + round * 100);
            ids.push(assistant);
            fixture.revision = conversation_revision(fixture);
        }
        ids
    }

    fn regenerate_command(
        fixture: &Fixture,
        message_id: MessageId,
        key: &str,
    ) -> RegenerateCandidate {
        let connection = fixture.database.connection().expect("connection");
        let (candidate, turn): (String, String) = connection
            .query_row(
                "SELECT id, turn_id FROM conversation_message_candidates WHERE message_id = ?1 ORDER BY ordinal DESC LIMIT 1",
                [message_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("candidate");
        drop(connection);
        let turn_id: GenerationTurnId = turn.parse().expect("turn id");
        RegenerateCandidate {
            conversation_id: fixture.conversation_id,
            branch_id: fixture.branch_id,
            message_id,
            turn_id,
            expected_revision: fixture.revision,
            expected_turn_revision: turn_revision(fixture, turn_id),
            operation: token(key, "cd"),
            active_candidate_id: candidate.parse().expect("candidate id"),
            guidance: None,
            model_override: None,
            forced_speaker: None,
            swap_roles: false,
        }
    }

    #[test]
    fn rewinding_moves_the_head_so_the_last_reply_regenerates_and_continue_follows_it() {
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "rewind");
        fixture
            .database
            .tombstone_message(
                &TombstoneMessage {
                    conversation_id: fixture.conversation_id,
                    message_id: messages[2],
                    expected_revision: fixture.revision,
                    operation: token("rewind-cascade", "cd"),
                    descendants: DescendantPolicy::Tombstone,
                },
                TimestampMillis::new(300),
            )
            .expect("rewind to the first reply");
        fixture.revision = conversation_revision(&fixture);
        let head: Option<String> = scalar(
            &fixture.database,
            "SELECT head_message_id FROM conversation_branches WHERE id = ?1",
            &fixture.branch_id.to_string(),
        );
        assert_eq!(head, Some(messages[1].to_string()));
        let deleted = regenerate_command(&fixture, messages[3], "regen-deleted");
        assert!(matches!(
            fixture
                .database
                .begin_regenerate(&deleted, TimestampMillis::new(301)),
            Err(ConversationRepositoryError::Invalid(_))
        ));
        let regenerated = fixture
            .database
            .begin_regenerate(
                &regenerate_command(&fixture, messages[1], "regen-rewound"),
                TimestampMillis::new(302),
            )
            .expect("the reply that is now last regenerates");
        settle_cancelled(&fixture, &regenerated.value.turn, 303);
        fixture.revision = conversation_revision(&fixture);

        let mut deleted_tail = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut deleted_tail, "delete-tail");
        deleted_tail
            .database
            .tombstone_message(
                &TombstoneMessage {
                    conversation_id: deleted_tail.conversation_id,
                    message_id: messages[3],
                    expected_revision: deleted_tail.revision,
                    operation: token("delete-last-reply", "cd"),
                    descendants: DescendantPolicy::Preserve,
                },
                TimestampMillis::new(300),
            )
            .expect("delete the last reply");
        deleted_tail.revision = conversation_revision(&deleted_tail);
        let continued = deleted_tail
            .database
            .begin_continue(
                &ContinueConversation {
                    conversation_id: deleted_tail.conversation_id,
                    branch_id: deleted_tail.branch_id,
                    expected_revision: deleted_tail.revision,
                    forced_speaker: None,
                    swap_roles: false,
                    operation: token("continue-after-delete", "cd"),
                },
                TimestampMillis::new(301),
            )
            .expect("continue answers the surviving user message");
        assert_eq!(
            continued.value.turn.input,
            GenerationInput::ExistingHead {
                head_message_id: messages[2]
            }
        );
    }

    #[test]
    fn a_branch_whose_fork_message_was_deleted_does_not_attach_to_it() {
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "deleted-fork");
        let root_branch = fixture.branch_id;
        let forked = fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: root_branch,
                    at_message_id: Some(messages[1]),
                    expected_revision: fixture.revision,
                    operation: token("deleted-fork-branch", "cd"),
                },
                TimestampMillis::new(300),
            )
            .expect("fork");
        fixture.revision = conversation_revision(&fixture);
        fixture
            .database
            .tombstone_message(
                &TombstoneMessage {
                    conversation_id: fixture.conversation_id,
                    message_id: messages[1],
                    expected_revision: fixture.revision,
                    operation: token("deleted-fork-tombstone", "cd"),
                    descendants: DescendantPolicy::Preserve,
                },
                TimestampMillis::new(301),
            )
            .expect("delete the fork message");
        fixture.revision = conversation_revision(&fixture);
        fixture.branch_id = forked.value.branch.id;
        assert_eq!(
            fixture
                .database
                .begin_send(
                    &send_command(&fixture, "deleted-fork-send", "cd", text("hello")),
                    TimestampMillis::new(302),
                )
                .map(|_| ()),
            Err(ConversationRepositoryError::Conflict)
        );
    }

    #[test]
    fn regenerating_an_edited_reply_keeps_the_edit_as_a_variant() {
        let mut fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "edit-regen-send", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let (message_id, first) = settle_succeeded(&fixture, &send.value.turn, 21);
        fixture.revision = conversation_revision(&fixture);
        fixture
            .database
            .edit_message(
                &EditMessage {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    expected_revision: fixture.revision,
                    operation: token("edit-regen-edit", "cd"),
                    draft: lettuce_conversations::MessageEditDraft {
                        parts: text("fixed typo"),
                        visibility: MessageVisibility::Visible,
                        pinned: false,
                        scene_edited: false,
                    },
                },
                TimestampMillis::new(100),
            )
            .expect("edit");
        fixture.revision = conversation_revision(&fixture);
        let regenerate = fixture
            .database
            .begin_regenerate(
                &regenerate_command(&fixture, message_id, "edit-regen-regen"),
                TimestampMillis::new(110),
            )
            .expect("an edited reply regenerates");
        let revision = drive(
            &fixture,
            regenerate.value.turn.id,
            regenerate.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "edit-regen-drive",
            111,
        );
        let finalized = fixture
            .database
            .finalize_generation(
                regenerate.value.turn.id,
                regenerate.value.attempt.id,
                conversation_revision(&fixture),
                revision,
                &token("edit-regen-finalize", "cd"),
                finalization_draft(text("second take"), 1),
                UsageEventId::new(),
                TimestampMillis::new(120),
            )
            .expect("finalize over an edited reply");
        assert_eq!(
            finalized.value.assistant_message.active_render_source,
            lettuce_conversations::MessageRenderSource::Candidate(finalized.value.candidate.id)
        );
        assert_eq!(finalized.value.candidate.ordinal, 1);
        let variants: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM conversation_message_candidates WHERE message_id = ?1",
            &message_id.to_string(),
        );
        assert_eq!(variants, 2, "regenerate appends one variant like legacy");
        fixture.revision = conversation_revision(&fixture);
        let back = fixture
            .database
            .choose_candidate(
                &ChooseCandidate {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    candidate_id: first,
                    expected_revision: fixture.revision,
                    operation: token("edit-regen-back", "cd"),
                },
                TimestampMillis::new(130),
            )
            .expect("swipe back to the edited variant");
        assert!(matches!(
            back.value.active_render_source,
            lettuce_conversations::MessageRenderSource::Revision(_)
        ));
    }

    fn owed_rewind(
        fixture: &Fixture,
        messages: &[MessageId],
        key: &str,
    ) -> lettuce_memory::PendingSuffixRewind {
        lettuce_memory::PendingSuffixRewind {
            after_message_id: messages[1],
            tombstone: TombstoneMessage {
                conversation_id: fixture.conversation_id,
                message_id: messages[2],
                expected_revision: fixture.revision,
                operation: token(key, "cd"),
                descendants: DescendantPolicy::Tombstone,
            },
            summary_message_interval: 20,
        }
    }

    #[test]
    fn a_branched_delete_keeps_every_media_reference_and_copies_the_message_fields() {
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "copy-fidelity");
        fixture.revision = conversation_revision(&fixture);
        let asset = stage_media_asset(&fixture.database, "33");
        fixture
            .database
            .edit_message(
                &EditMessage {
                    conversation_id: fixture.conversation_id,
                    message_id: messages[2],
                    expected_revision: fixture.revision,
                    operation: token("copy-edit", "cd"),
                    draft: lettuce_conversations::MessageEditDraft {
                        parts: vec![
                            text("look")[0].clone(),
                            MessagePart::MediaAsset {
                                asset_id: asset,
                                role: lettuce_conversations::MediaAssetRole::Attachment,
                            },
                        ],
                        visibility: MessageVisibility::Visible,
                        pinned: true,
                        scene_edited: false,
                    },
                },
                TimestampMillis::new(150),
            )
            .expect("edit with media");
        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversation_messages SET scene_edited = 1 WHERE id = ?1",
                [messages[2].to_string()],
            )
            .expect("mark scene edited");
        fixture.revision = conversation_revision(&fixture);
        let root = fixture.branch_id;
        fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: root,
                    at_message_id: Some(messages[1]),
                    expected_revision: fixture.revision,
                    operation: token("copy-fork", "cd"),
                },
                TimestampMillis::new(160),
            )
            .expect("fork");
        fixture.revision = conversation_revision(&fixture);
        fixture
            .database
            .select_branch(
                &SelectBranch {
                    conversation_id: fixture.conversation_id,
                    branch_id: root,
                    expected_revision: fixture.revision,
                    operation: token("copy-select", "cd"),
                },
                TimestampMillis::new(170),
            )
            .expect("select the root again");
        fixture.revision = conversation_revision(&fixture);
        let refs = |state: &str| -> i64 {
            fixture
                .database
                .connection()
                .expect("connection")
                .query_row(
                    "SELECT count(*) FROM revision_media_refs WHERE asset_id = ?1 AND state = ?2",
                    params![asset.to_string(), state],
                    |row| row.get(0),
                )
                .expect("count")
        };
        assert_eq!((refs("active"), refs("historical")), (1, 0));
        let deleted = fixture
            .database
            .delete_message(
                &TombstoneMessage {
                    conversation_id: fixture.conversation_id,
                    message_id: messages[1],
                    expected_revision: fixture.revision,
                    operation: token("copy-delete", "cd"),
                    descendants: DescendantPolicy::Preserve,
                },
                TimestampMillis::new(180),
            )
            .expect("delete");
        let lettuce_conversations::DeleteMessageOutcome::Branched(branched) = deleted.value else {
            panic!("the fork shows the message");
        };
        assert!(deleted.outbox.iter().all(|record| !matches!(
            record.event,
            ConversationOutboxEvent::AssetReferencesChanged { .. }
        )));
        assert_eq!(
            (refs("active"), refs("historical")),
            (2, 0),
            "the original reference stays and the copy adds one"
        );
        let page = |branch_id| {
            let mut items = ConversationReader::timeline_page(
                fixture.database.as_ref(),
                fixture.conversation_id,
                branch_id,
                &PageRequest {
                    cursor: None,
                    limit: PageLimit::new(20),
                },
            )
            .expect("timeline")
            .items;
            items.reverse();
            items
        };
        let originals = page(root)[2..].to_vec();
        let copies = page(branched.branch.id);
        let copies = copies[copies.len() - 2..].to_vec();
        assert_eq!(originals.len(), 2);
        for (copy, original) in copies.iter().zip(&originals) {
            assert_ne!(copy.message.id, original.message.id);
            assert_eq!(
                copy.message.author_participant_id,
                original.message.author_participant_id
            );
            assert_eq!(copy.message.created_at, original.message.created_at);
            assert_eq!(copy.message.pinned, original.message.pinned);
            assert_eq!(copy.message.scene_edited, original.message.scene_edited);
        }
        assert!(copies[0].message.pinned && copies[0].message.scene_edited);
        assert!(originals[1].active_candidate.is_some());
        assert!(copies[1].active_candidate.is_none() && copies[1].active_revision.is_some());
    }

    #[test]
    fn an_owed_suffix_rewind_survives_a_backup_round_trip() {
        use lettuce_memory::PendingSuffixRewindRepository;
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "owed-backup");
        fixture.revision = conversation_revision(&fixture);
        let owed = owed_rewind(&fixture, &messages, "owed-backup-delete");
        fixture
            .database
            .tombstone_suffix(&owed, TimestampMillis::new(300))
            .expect("tombstone with the owed rewind");
        store_fixture_model_snapshots(&fixture.database);
        let graph =
            crate::backup::restore_writer::tests::assert_backup_round_trip(&fixture.database);
        assert_eq!(graph.dynamic_memory.pending_suffix_rewinds.len(), 1);
        assert_eq!(graph.dynamic_memory.pending_suffix_rewinds[0].pending, owed);
        assert_eq!(
            graph.dynamic_memory.pending_suffix_rewinds[0].recorded_at,
            TimestampMillis::new(300)
        );
    }

    #[test]
    fn a_suffix_tombstone_refuses_a_message_another_branch_shows() {
        use lettuce_memory::PendingSuffixRewindRepository;
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "shared-suffix");
        fixture.revision = conversation_revision(&fixture);
        fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: fixture.branch_id,
                    at_message_id: Some(messages[2]),
                    expected_revision: fixture.revision,
                    operation: token("shared-fork", "cd"),
                },
                TimestampMillis::new(210),
            )
            .expect("fork at the first removed message");
        fixture.revision = conversation_revision(&fixture);
        fixture
            .database
            .select_branch(
                &SelectBranch {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    expected_revision: fixture.revision,
                    operation: token("shared-select", "cd"),
                },
                TimestampMillis::new(220),
            )
            .expect("select the root again");
        fixture.revision = conversation_revision(&fixture);
        let owed = owed_rewind(&fixture, &messages, "shared-delete");
        assert_eq!(
            fixture
                .database
                .tombstone_suffix(&owed, TimestampMillis::new(300))
                .expect_err("the fork shows the message"),
            ConversationRepositoryError::Conflict
        );
    }

    #[test]
    fn continue_on_a_fresh_fork_uses_the_inherited_head() {
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "continue-fork");
        let root_branch = fixture.branch_id;
        let forked = fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: root_branch,
                    at_message_id: Some(messages[1]),
                    expected_revision: fixture.revision,
                    operation: token("continue-fork", "cd"),
                },
                TimestampMillis::new(200),
            )
            .expect("fork at an earlier reply");
        let fork = forked.value.branch.id;
        fixture.revision = conversation_revision(&fixture);
        let command = ContinueConversation {
            conversation_id: fixture.conversation_id,
            branch_id: fork,
            expected_revision: fixture.revision,
            forced_speaker: None,
            swap_roles: false,
            operation: token("continue-inherited-head", "cd"),
        };
        let continued = fixture
            .database
            .begin_continue(&command, TimestampMillis::new(201))
            .expect("continue from the inherited reply");
        assert_eq!(continued.value.turn.branch_id, fork);
        assert_eq!(
            continued.value.turn.input,
            GenerationInput::ExistingHead {
                head_message_id: messages[1]
            }
        );
        assert!(matches!(
            continued.value.turn.target,
            GenerationTarget::NewAssistant {
                parent_message_id: Some(parent), ..
            } if parent == messages[1]
        ));
        let replay = fixture
            .database
            .begin_continue(&command, TimestampMillis::new(202))
            .expect("replay the same continue");
        assert_eq!(replay.value.turn.id, continued.value.turn.id);
        settle_failed(&fixture, &continued.value.turn, 203);
        let original = ConversationReader::get(fixture.database.as_ref(), fixture.conversation_id)
            .expect("conversation");
        assert_eq!(
            original
                .branches
                .iter()
                .find(|branch| branch.id == root_branch)
                .expect("root")
                .head_message_id,
            Some(messages[3])
        );
    }

    #[test]
    fn forking_selects_the_new_branch_and_selecting_returns() {
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "fork");
        let root_branch = fixture.branch_id;
        let forked = fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: root_branch,
                    at_message_id: None,
                    expected_revision: fixture.revision,
                    operation: token("fork-head", "cd"),
                },
                TimestampMillis::new(200),
            )
            .expect("fork");
        assert_eq!(forked.value.branch.parent_branch_id, Some(root_branch));
        assert_eq!(forked.value.branch.fork_message_id, Some(messages[3]));
        assert_eq!(forked.value.branch.head_message_id, None);
        assert_eq!(
            forked.value.conversation.active_branch_id,
            forked.value.branch.id
        );
        assert!(matches!(
            forked.outbox[0].event,
            ConversationOutboxEvent::BranchForked { .. }
        ));
        outbox_reads_back(&fixture, &forked.outbox);
        fixture.revision = conversation_revision(&fixture);

        let page = PageRequest {
            cursor: None,
            limit: PageLimit::new(20),
        };
        let inherited = ConversationReader::timeline_page(
            fixture.database.as_ref(),
            fixture.conversation_id,
            forked.value.branch.id,
            &page,
        )
        .expect("forked timeline");
        assert_eq!(inherited.items.len(), 4);
        assert_eq!(inherited.branch_path.len(), 2);

        let selected = fixture
            .database
            .select_branch(
                &SelectBranch {
                    conversation_id: fixture.conversation_id,
                    branch_id: root_branch,
                    expected_revision: fixture.revision,
                    operation: token("select-root", "cd"),
                },
                TimestampMillis::new(210),
            )
            .expect("select");
        assert_eq!(selected.value.active_branch_id, root_branch);
        assert!(matches!(
            selected.outbox[0].event,
            ConversationOutboxEvent::BranchSelected { .. }
        ));
        fixture.revision = conversation_revision(&fixture);
        assert_eq!(
            ConversationReader::timeline_page(
                fixture.database.as_ref(),
                fixture.conversation_id,
                root_branch,
                &page,
            )
            .expect("root timeline")
            .items
            .len(),
            4
        );

        let replay = fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: root_branch,
                    at_message_id: None,
                    expected_revision: Revision::new(99),
                    operation: token("fork-head", "cd"),
                },
                TimestampMillis::new(220),
            )
            .expect("fork replay");
        assert_eq!(replay.value.branch.id, forked.value.branch.id);
        assert_eq!(
            replay.value.conversation.active_branch_id, root_branch,
            "a replay reports the live selection"
        );

        let at_message = fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: root_branch,
                    at_message_id: Some(messages[1]),
                    expected_revision: fixture.revision,
                    operation: token("fork-at", "cd"),
                },
                TimestampMillis::new(230),
            )
            .expect("fork at a message");
        assert_eq!(at_message.value.branch.fork_message_id, Some(messages[1]));
        fixture.revision = conversation_revision(&fixture);

        assert_eq!(
            fixture.database.fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: ConversationBranchId::new(),
                    at_message_id: None,
                    expected_revision: fixture.revision,
                    operation: token("fork-missing", "cd"),
                },
                TimestampMillis::new(240),
            ),
            Err(ConversationRepositoryError::NotFound)
        );
        assert_eq!(
            fixture.database.select_branch(
                &SelectBranch {
                    conversation_id: fixture.conversation_id,
                    branch_id: ConversationBranchId::new(),
                    expected_revision: fixture.revision,
                    operation: token("select-missing", "cd"),
                },
                TimestampMillis::new(241),
            ),
            Err(ConversationRepositoryError::NotFound)
        );
        assert_eq!(
            fixture.database.fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: at_message.value.branch.id,
                    at_message_id: Some(messages[0]),
                    expected_revision: fixture.revision,
                    operation: token("fork-foreign-message", "cd"),
                },
                TimestampMillis::new(242),
            ),
            Err(ConversationRepositoryError::Conflict),
            "the fork point must live on the source branch"
        );
    }

    #[test]
    fn branch_rename_handles_root_blank_defaults_and_operation_replays() {
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "branch-rename");
        let root_command = lettuce_conversations::RenameBranch {
            conversation_id: fixture.conversation_id,
            branch_id: fixture.branch_id,
            label: "  Renamed chat  ".to_owned(),
            expected_revision: fixture.revision,
            operation: token("rename-root", "ab"),
        };
        let renamed = fixture
            .database
            .rename_branch(&root_command, TimestampMillis::new(300))
            .expect("root rename");
        assert_eq!(renamed.value.conversation.title, "Renamed chat");
        assert_eq!(renamed.value.branch.label, None);
        assert!(
            renamed
                .outbox
                .iter()
                .any(|event| matches!(event.event, ConversationOutboxEvent::TitleChanged { .. }))
        );
        let replay = fixture
            .database
            .rename_branch(&root_command, TimestampMillis::new(301))
            .expect("replay");
        assert_eq!(renamed.value, replay.value);
        let mut changed = root_command.clone();
        changed.operation = token("rename-root", "ba");
        changed.label = "Different".to_owned();
        assert!(matches!(
            fixture
                .database
                .rename_branch(&changed, TimestampMillis::new(302)),
            Err(ConversationRepositoryError::Conflict)
        ));
        fixture.revision = renamed.value.conversation.revision;
        let fork = fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: fixture.branch_id,
                    at_message_id: Some(messages[1]),
                    expected_revision: fixture.revision,
                    operation: token("rename-fork", "bc"),
                },
                TimestampMillis::new(310),
            )
            .expect("fork");
        let command = lettuce_conversations::RenameBranch {
            conversation_id: fixture.conversation_id,
            branch_id: fork.value.branch.id,
            label: "   ".to_owned(),
            expected_revision: fork.value.conversation.revision,
            operation: token("rename-fork-blank", "cb"),
        };
        let reset = fixture
            .database
            .rename_branch(&command, TimestampMillis::new(320))
            .expect("default label");
        assert_eq!(
            reset.value.branch.label.as_deref(),
            Some("Renamed chat (branch)")
        );
        assert_eq!(
            reset.value.branch.label_updated_at,
            Some(TimestampMillis::new(320))
        );
        assert_eq!(reset.value.conversation.title, "Renamed chat");
        assert_eq!(
            reset.value,
            fixture
                .database
                .rename_branch(&command, TimestampMillis::new(321))
                .expect("fork replay")
                .value
        );
    }

    fn scene_copy_fixture() -> Fixture {
        let mut source = direct_fixture();
        let scene_id = lettuce_types::SceneId::new();
        let (reference, scene_draft) = artifact(SnapshotSource::Scene(scene_id), b"scene");
        let scene_message = MessageId::new();
        let scene_revision = MessageRevisionId::new();
        let original = ConversationReader::get(source.database.as_ref(), source.conversation_id)
            .expect("original");
        let mut kind = original.conversation.kind.clone();
        let ConversationKind::Direct(details) = &mut kind else {
            panic!("direct source");
        };
        let character_draft = source
            .database
            .copy_snapshot_draft(&details.character.snapshot_ref)
            .expect("character snapshot");
        details.scene = SnapshotSelection::Explicit(lettuce_conversations::SceneLaunchSnapshot {
            snapshot_ref: reference.clone(),
            source_id: scene_id,
            source_revision: Revision::INITIAL,
            title: "Scene".into(),
        });
        source.conversation_id = ConversationId::new();
        source.user_participant = ConversationParticipantId::new();
        source.characters = vec![ConversationParticipantId::new()];
        source.revision = launch(
            source.database.as_ref(),
            CreateConversationPlan {
                conversation_id: source.conversation_id,
                title: "Scene source".into(),
                kind,
                participants: vec![
                    participant(
                        source.user_participant,
                        ParticipantRole::User,
                        0,
                        ParticipantSource::User,
                        "User",
                    ),
                    participant(
                        source.characters[0],
                        ParticipantRole::Character,
                        1,
                        original.conversation.participants[1].source,
                        "Ada",
                    ),
                ],
                initial_timeline: InitialTimelineDraft {
                    format_version: 1,
                    entries: vec![lettuce_conversations::InitialMessageDraft {
                        message_id: scene_message,
                        revision_id: scene_revision,
                        origin: lettuce_conversations::InitialMessageOrigin::SelectedScene {
                            snapshot_ref: reference,
                        },
                        role: MessageRole::Scene,
                        author_participant_id: None,
                        parts: text("Excluded scene"),
                    }],
                },
                operation: token("create-scene-source", "ab"),
                current_settings: None,
            },
            vec![character_draft, scene_draft],
        );
        source.branch_id =
            ConversationReader::get(source.database.as_ref(), source.conversation_id)
                .expect("scene source")
                .conversation
                .active_branch_id;
        source
    }

    #[test]
    fn copied_scene_provenance_survives_source_purge_backup_and_fresh_peer_sync() {
        let source = scene_copy_fixture();
        let target = direct_fixture_on(source.database.clone());
        let copied: Vec<MessageId> = source.database.commit_api_operation("scene-copy", "scene-copy", "ab", TimestampMillis::new(170), |scope| scope.copy_selected_conversation_content(&lettuce_conversations::ConversationContentCopy {
            source_conversation_id: source.conversation_id,
            source_branch_id: source.branch_id,
            target_conversation_id: target.conversation_id,
            target_branch_id: target.branch_id,
            through_message_id: None,
            kind: lettuce_conversations::SelectedConversationCopyKind::Duplicate,
        }).map_err(|error| { tracing::warn!(%error, "copied scene provenance survives source purge backup and fresh peer sync failed"); crate::ApiOperationError::Storage {
            reason: "injected failure",
        } })).expect("copied source scene");
        assert_eq!(copied.len(), 1);
        {
            let connection = source.database.connection().expect("connection");
            assert!(connection.execute("UPDATE conversation_message_scene_sources SET snapshot_artifact_id = snapshot_artifact_id WHERE conversation_id = ?1", [target.conversation_id.to_string()]).is_err());
            assert!(
                connection
                    .execute(
                        "DELETE FROM conversation_message_scene_sources WHERE conversation_id = ?1",
                        [target.conversation_id.to_string()]
                    )
                    .is_err()
            );
        }
        let next = direct_fixture_on(source.database.clone());
        let recopied: Vec<MessageId> = source.database.commit_api_operation("scene-recopy", "scene-recopy", "ab", TimestampMillis::new(180), |scope| scope.copy_selected_conversation_content(&lettuce_conversations::ConversationContentCopy {
            source_conversation_id: target.conversation_id,
            source_branch_id: target.branch_id,
            target_conversation_id: next.conversation_id,
            target_branch_id: next.branch_id,
            through_message_id: None,
            kind: lettuce_conversations::SelectedConversationCopyKind::Duplicate,
        }).map_err(|error| { tracing::warn!(%error, "copied scene provenance survives source purge backup and fresh peer sync failed"); crate::ApiOperationError::Storage {
            reason: "injected failure",
        } })).expect("recopied scene");
        assert_eq!(recopied.len(), 1);
        let mut graph = lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(
            source.database.as_ref(),
        )
        .expect("graph");
        graph
            .conversation_history
            .canonicalize_and_validate(&std::collections::BTreeSet::new())
            .expect("valid copied scene");
        let backup = graph
            .conversation_history
            .conversations
            .iter()
            .find(|value| value.aggregate.conversation.id == target.conversation_id)
            .expect("copy backup");
        assert!(backup.messages[0].initial_origin.is_none());
        assert!(backup.messages[0].copied_scene_source.is_some());
        crate::backup::restore_writer::tests::assert_backup_round_trip(source.database.as_ref());
        let peer = Database::open_in_memory().expect("peer");
        sync_all(source.database.as_ref(), &peer, 200);
        let timeline = ConversationReader::timeline_page(
            &peer,
            target.conversation_id,
            target.branch_id,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(20),
            },
        )
        .expect("synced scene");
        assert_eq!(timeline.items[0].message.role, MessageRole::Scene);
        source
            .database
            .purge_conversation(source.conversation_id, TimestampMillis::new(210))
            .expect("purge source");
        crate::backup::restore_writer::tests::assert_backup_round_trip(source.database.as_ref());
        let fresh = Database::open_in_memory().expect("fresh peer");
        sync_all(source.database.as_ref(), &fresh, 220);
        let timeline = ConversationReader::timeline_page(
            &fresh,
            target.conversation_id,
            target.branch_id,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(20),
            },
        )
        .expect("scene survives source purge");
        assert_eq!(timeline.items[0].message.role, MessageRole::Scene);
    }

    #[test]
    fn direct_character_copy_preserves_scene_and_its_assistant_alternatives() {
        let mut source = scene_copy_fixture();
        let continuing = source
            .database
            .begin_continue(
                &ContinueConversation {
                    conversation_id: source.conversation_id,
                    branch_id: source.branch_id,
                    expected_revision: source.revision,
                    forced_speaker: None,
                    swap_roles: false,
                    operation: token("orphan-continue", "ab"),
                },
                TimestampMillis::new(30),
            )
            .expect("continue");
        let (assistant, selected) = settle_succeeded(&source, &continuing.value.turn, 31);
        source.revision = conversation_revision(&source);
        let regenerated = source
            .database
            .begin_regenerate(
                &regenerate_command(&source, assistant, "orphan-regenerate"),
                TimestampMillis::new(100),
            )
            .expect("regenerate");
        settle_succeeded(&source, &regenerated.value.turn, 101);
        source.revision = conversation_revision(&source);
        store_fixture_model_snapshots(&source.database);
        source
            .database
            .choose_candidate(
                &ChooseCandidate {
                    conversation_id: source.conversation_id,
                    message_id: assistant,
                    candidate_id: selected,
                    expected_revision: source.revision,
                    operation: token("orphan-select-first", "ab"),
                },
                TimestampMillis::new(160),
            )
            .expect("select first");
        let target = direct_fixture_on(source.database.clone());
        let copied: Vec<MessageId> = source.database.commit_api_operation("orphan-copy","orphan-copy","ab",TimestampMillis::new(170),|scope|scope.copy_selected_conversation_content(&lettuce_conversations::ConversationContentCopy {source_conversation_id:source.conversation_id,source_branch_id:source.branch_id,target_conversation_id:target.conversation_id,target_branch_id:target.branch_id,through_message_id:Some(assistant),kind:lettuce_conversations::SelectedConversationCopyKind::DirectToCharacter}).map_err(|error| { tracing::warn!(%error, "direct character copy drops only orphan alternatives after excluding scene failed"); crate::ApiOperationError::Storage {
            reason: "injected failure",
        } })).expect("copy selected orphan");
        assert_eq!(copied.len(), 2);
        let timeline = ConversationReader::timeline_page(
            source.database.as_ref(),
            target.conversation_id,
            target.branch_id,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(20),
            },
        )
        .expect("copied timeline");
        assert_eq!(timeline.items.len(), 2);
        let assistant_message = &timeline.items[0].message;
        let scene_message = &timeline.items[1].message;
        assert_eq!(scene_message.id, copied[0]);
        assert_eq!(scene_message.role, MessageRole::Scene);
        assert_eq!(scene_message.parent_message_id, None);
        assert_eq!(assistant_message.id, copied[1]);
        assert_eq!(assistant_message.role, MessageRole::Assistant);
        assert_eq!(assistant_message.parent_message_id, Some(scene_message.id));
        assert!(matches!(
            assistant_message.active_render_source,
            lettuce_conversations::MessageRenderSource::Candidate(_)
        ));
        assert_eq!(
            scalar::<i64>(
                source.database.as_ref(),
                "SELECT count(*) FROM conversation_message_candidates WHERE message_id = ?1",
                &copied[1].to_string()
            ),
            2
        );
        assert_eq!(
            scalar::<i64>(
                source.database.as_ref(),
                "SELECT count(*) FROM conversation_message_candidates WHERE message_id = ?1",
                &assistant.to_string()
            ),
            2
        );
    }

    #[test]
    fn direct_character_copy_preserves_variants_and_selected_render() {
        let mut source = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut source, "copy-variants");
        source
            .database
            .edit_message(
                &EditMessage {
                    conversation_id: source.conversation_id,
                    message_id: messages[1],
                    expected_revision: source.revision,
                    operation: token("copy-edited-variant", "ab"),
                    draft: lettuce_conversations::MessageEditDraft {
                        parts: text("Edited selected variant"),
                        visibility: MessageVisibility::Visible,
                        pinned: true,
                        scene_edited: false,
                    },
                },
                TimestampMillis::new(250),
            )
            .expect("edit selected variant");
        let target = direct_fixture_on(source.database.clone());
        let source_page = ConversationReader::timeline_page(
            source.database.as_ref(),
            source.conversation_id,
            source.branch_id,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(20),
            },
        )
        .expect("source timeline");
        let copied: Vec<MessageId> = source.database.commit_api_operation("copy-variants","copy-variants","ab",TimestampMillis::new(300),|scope| scope.copy_selected_conversation_content(&lettuce_conversations::ConversationContentCopy {source_conversation_id:source.conversation_id,source_branch_id:source.branch_id,target_conversation_id:target.conversation_id,target_branch_id:target.branch_id,through_message_id:Some(messages[3]),kind:lettuce_conversations::SelectedConversationCopyKind::DirectToCharacter}).map_err(|error| { tracing::warn!(%error, "direct character copy preserves variants and selected render failed"); crate::ApiOperationError::Storage {
            reason: "injected failure",
        } })).expect("copy");
        let page = ConversationReader::timeline_page(
            source.database.as_ref(),
            target.conversation_id,
            target.branch_id,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(20),
            },
        )
        .expect("target timeline");
        assert_eq!(page.items.len(), source_page.items.len());
        assert_eq!(copied.len(), page.items.len());
        for (original, target) in source_page.items.iter().zip(&page.items) {
            assert_ne!(original.message.id, target.message.id);
            let mut copied_parts =
                crate::conversation::conversation_mutations::shown_parts(target).0;
            if original.message.role == MessageRole::Assistant {
                let historical: Vec<_> = copied_parts.iter().filter(|part| matches!(part, MessagePart::Annotation { annotation } if matches!(annotation.payload, lettuce_conversations::AnnotationPayload::HistoricalSpeaker { .. }))).collect();
                assert_eq!(historical.len(), 1);
                copied_parts.retain(|part| !matches!(part, MessagePart::Annotation { annotation } if matches!(annotation.payload, lettuce_conversations::AnnotationPayload::HistoricalSpeaker { .. })));
            }
            assert_eq!(
                crate::conversation::conversation_mutations::shown_parts(original).0,
                copied_parts
            );
            if original.message.role == MessageRole::Assistant {
                assert_eq!(
                    matches!(
                        target.message.active_render_source,
                        lettuce_conversations::MessageRenderSource::Candidate(_)
                    ),
                    matches!(
                        original.message.active_render_source,
                        lettuce_conversations::MessageRenderSource::Candidate(_)
                    )
                );
                let original_count = scalar::<i64>(
                    source.database.as_ref(),
                    "SELECT count(*) FROM conversation_message_candidates WHERE message_id = ?1",
                    &original.message.id.to_string(),
                );
                assert_eq!(
                    scalar::<i64>(
                        source.database.as_ref(),
                        "SELECT count(*) FROM conversation_message_candidates WHERE message_id = ?1",
                        &target.message.id.to_string()
                    ),
                    original_count
                );
            }
        }
        let copied_edit = page
            .items
            .iter()
            .find(|item| item.message.id == copied[1])
            .expect("copied edited message")
            .active_revision
            .as_ref()
            .expect("copied selected edit");
        let edited_candidate = copied_edit
            .supersedes_candidate_id
            .expect("remapped edited candidate");
        target
            .database
            .choose_candidate(
                &ChooseCandidate {
                    conversation_id: target.conversation_id,
                    message_id: copied[1],
                    candidate_id: edited_candidate,
                    expected_revision: target.revision,
                    operation: token("choose-copied-edit", "ab"),
                },
                TimestampMillis::new(400),
            )
            .expect("select copied edited variant");
        let selected = ConversationReader::timeline_page(
            source.database.as_ref(),
            target.conversation_id,
            target.branch_id,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(20),
            },
        )
        .expect("selected target timeline");
        assert_eq!(
            crate::conversation::conversation_mutations::shown_parts(
                selected
                    .items
                    .iter()
                    .find(|item| item.message.id == copied[1])
                    .expect("selected edited message")
            )
            .0.into_iter().filter(|part| !matches!(part, MessagePart::Annotation { annotation } if matches!(annotation.payload, lettuce_conversations::AnnotationPayload::HistoricalSpeaker { .. }))).collect::<Vec<_>>(),
            text("Edited selected variant")
        );
        store_fixture_model_snapshots(&source.database);
        crate::backup::restore_writer::tests::assert_backup_round_trip(source.database.as_ref());
    }

    #[test]
    fn selected_content_copy_uses_new_ids_and_drops_candidates_usage_and_reasoning() {
        let mut source = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut source, "copy-content");
        let source_timeline = ConversationReader::timeline_page(
            source.database.as_ref(),
            source.conversation_id,
            source.branch_id,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(20),
            },
        )
        .expect("source timeline");
        let candidate = source_timeline
            .items
            .iter()
            .find_map(|item| item.active_candidate.as_ref())
            .expect("source candidate");
        let mut candidate_parts = candidate.parts.clone();
        candidate_parts.push(MessagePart::ReasoningSummary {
            text: "private reasoning".into(),
        });
        source
            .database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE conversation_message_candidates SET parts_json = ?2 WHERE id = ?1",
                params![
                    candidate.id.to_string(),
                    slice::encode(&candidate_parts).expect("parts")
                ],
            )
            .expect("reasoning fixture");
        let aggregate = ConversationReader::get(source.database.as_ref(), source.conversation_id)
            .expect("source");
        let ConversationKind::Direct(details) = aggregate.conversation.kind else {
            panic!("direct")
        };
        let target = direct_fixture_for(source.database.clone(), details.character.source_id);
        let result = source
            .database
            .commit_api_operation(
                "copy-content",
                "copy",
                "digest",
                TimestampMillis::new(400),
                |scope| {
                    scope
                        .copy_selected_conversation_content(
                            &lettuce_conversations::ConversationContentCopy {
                                source_conversation_id: source.conversation_id,
                                source_branch_id: source.branch_id,
                                target_conversation_id: target.conversation_id,
                                target_branch_id: target.branch_id,
                                through_message_id: None,
                                kind:
                                    lettuce_conversations::SelectedConversationCopyKind::Duplicate,
                            },
                        )
                        .map_err(|error| { tracing::warn!(%error, "selected content copy uses new ids and drops candidates usage and reasoning failed"); crate::ApiOperationError::Storage {
                            reason: "injected failure",
                        } })
                },
            )
            .expect("copy content");
        assert_eq!(result.len(), 4);
        for (old, new) in messages.iter().zip(&result) {
            assert_ne!(old, new);
        }
        let history = ConversationReader::timeline_page(
            source.database.as_ref(),
            target.conversation_id,
            target.branch_id,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(20),
            },
        )
        .expect("copied history");
        assert_eq!(history.items.len(), 4);
        for item in history.items {
            assert!(item.active_candidate.is_none());
            let revision = item.active_revision.expect("selected revision");
            assert!(revision.source_turn_id.is_none());
            assert!(
                revision
                    .parts
                    .iter()
                    .all(|part| !matches!(part, MessagePart::ReasoningSummary { .. }))
            );
            assert!(matches!(
                item.message.active_render_source,
                lettuce_conversations::MessageRenderSource::Revision(_)
            ));
        }
        assert_eq!(
            scalar::<i64>(
                source.database.as_ref(),
                "SELECT count(*) FROM conversation_turns WHERE conversation_id = ?1",
                &target.conversation_id.to_string()
            ),
            0
        );
    }

    #[test]
    fn selected_content_copy_rolls_back_replays_and_retains_shared_media_after_source_purge() {
        let source = direct_fixture();
        let source_aggregate =
            ConversationReader::get(source.database.as_ref(), source.conversation_id)
                .expect("source");
        let ConversationKind::Direct(details) = source_aggregate.conversation.kind else {
            panic!("direct")
        };
        let target = direct_fixture_for(source.database.clone(), details.character.source_id);
        let asset_id = stage_media_asset(source.database.as_ref(), "6a");
        source
            .database
            .append_user_message(
                &send_command(
                    &source,
                    "copy-media-source",
                    "dd",
                    vec![
                        MessagePart::Text {
                            text: "shared".into(),
                        },
                        MessagePart::MediaAsset {
                            asset_id,
                            role: lettuce_conversations::MediaAssetRole::Attachment,
                        },
                    ],
                ),
                TimestampMillis::new(20),
            )
            .expect("source media");
        let command = lettuce_conversations::ConversationContentCopy {
            source_conversation_id: source.conversation_id,
            source_branch_id: source.branch_id,
            target_conversation_id: target.conversation_id,
            target_branch_id: target.branch_id,
            through_message_id: None,
            kind: lettuce_conversations::SelectedConversationCopyKind::Duplicate,
        };
        let failed: Result<Vec<MessageId>, crate::ApiOperationError> =
            source.database.commit_api_operation(
                "copy-content",
                "media-copy",
                "digest",
                TimestampMillis::new(30),
                |scope| {
                    scope
                        .copy_selected_conversation_content(&command)
                        .map_err(|error| { tracing::warn!(%error, "selected content copy rolls back replays and retains shared media after source purge failed"); crate::ApiOperationError::Storage {
                            reason: "injected failure",
                        } })?;
                    Err(crate::ApiOperationError::Storage {
                        reason: "injected failure",
                    })
                },
            );
        assert!(matches!(
            failed,
            Err(crate::ApiOperationError::Storage { .. })
        ));
        assert_eq!(
            scalar::<i64>(
                source.database.as_ref(),
                "SELECT count(*) FROM conversation_messages WHERE conversation_id = ?1",
                &target.conversation_id.to_string()
            ),
            0
        );
        assert_eq!(
            scalar::<i64>(
                source.database.as_ref(),
                "SELECT count(*) FROM revision_media_refs WHERE conversation_id = ?1",
                &target.conversation_id.to_string()
            ),
            0
        );
        let copied = source
            .database
            .commit_api_operation(
                "copy-content",
                "media-copy",
                "digest",
                TimestampMillis::new(30),
                |scope| {
                    scope
                        .copy_selected_conversation_content(&command)
                        .map_err(|error| { tracing::warn!(%error, "selected content copy rolls back replays and retains shared media after source purge failed"); crate::ApiOperationError::Storage {
                            reason: "injected failure",
                        } })
                },
            )
            .expect("copy");
        let replay: Vec<MessageId> = source
            .database
            .commit_api_operation(
                "copy-content",
                "media-copy",
                "digest",
                TimestampMillis::new(31),
                |_| -> Result<Vec<MessageId>, crate::ApiOperationError> {
                    panic!("replay must not copy")
                },
            )
            .expect("replay");
        assert_eq!(copied, replay);
        let conflict: Result<Vec<MessageId>, crate::ApiOperationError> =
            source.database.commit_api_operation(
                "copy-content",
                "media-copy",
                "other",
                TimestampMillis::new(32),
                |_| panic!("conflict must not copy"),
            );
        assert_eq!(conflict, Err(crate::ApiOperationError::Conflict));
        source
            .database
            .purge_conversation(source.conversation_id, TimestampMillis::new(40))
            .expect("purge source");
        assert_eq!(
            scalar::<i64>(
                source.database.as_ref(),
                "SELECT count(*) FROM revision_media_refs WHERE conversation_id = ?1 AND state = 'active'",
                &target.conversation_id.to_string()
            ),
            1
        );
        assert_eq!(
            scalar::<i64>(
                source.database.as_ref(),
                "SELECT count(*) FROM media_assets WHERE id = ?1",
                &asset_id.to_string()
            ),
            1
        );
        let replay_after_purge: Vec<MessageId> = source
            .database
            .commit_api_operation(
                "copy-content",
                "media-copy",
                "digest",
                TimestampMillis::new(50),
                |_| -> Result<Vec<MessageId>, crate::ApiOperationError> {
                    panic!("deleted source replay")
                },
            )
            .expect("replay after purge");
        assert_eq!(copied, replay_after_purge);
    }

    #[test]
    fn duplicate_construction_copies_direct_and_group_settings_without_launch_messages() {
        for group in [false, true] {
            let source = if group {
                group_fixture()
            } else {
                direct_fixture()
            };
            let mut settings =
                lettuce_conversations::CurrentConversationSettings::inherited(Revision::INITIAL);
            settings.author_note = Some("Private note".into());
            settings.author_note_provenance =
                lettuce_conversations::SettingProvenance::CurrentOverride;
            settings.background = Some(lettuce_conversations::ConversationBackground::Hidden);
            let mut connection = source.database.connection().expect("connection");
            let transaction = connection.transaction().expect("transaction");
            write_settings(
                &transaction,
                source.conversation_id,
                &settings,
                true,
                TimestampMillis::new(20),
            )
            .expect("settings");
            transaction.commit().expect("commit settings");
            drop(connection);
            source
                .database
                .append_user_message(
                    &send_command(&source, "duplicate-source", "de", text("Kept text")),
                    TimestampMillis::new(30),
                )
                .expect("source message");
            let original =
                ConversationReader::get(source.database.as_ref(), source.conversation_id)
                    .expect("source");
            let target_id = ConversationId::new();
            let command = lettuce_conversations::DuplicateConversation {
                source_conversation_id: source.conversation_id,
                conversation_id: target_id,
                title: None,
                with_messages: false,
                operation: token("duplicate", "ab"),
            };
            let copied = source
                .database
                .commit_api_operation(
                    "duplicate",
                    "duplicate",
                    "ab",
                    TimestampMillis::new(40),
                    |scope| {
                        scope
                            .duplicate_conversation(&command, TimestampMillis::new(40))
                            .map(|value| value.value.conversation.id)
                            .map_err(|error| { tracing::warn!(%error, "duplicate construction copies direct and group settings without launch messages failed"); crate::ApiOperationError::Storage {
                                reason: "injected failure",
                            } })
                    },
                )
                .expect("duplicate");
            assert_eq!(copied, target_id);
            let target =
                ConversationReader::get(source.database.as_ref(), target_id).expect("target");
            assert_eq!(
                target.conversation.title,
                format!("{} (copy)", original.conversation.title)
            );
            assert_eq!(target.conversation.origin_conversation_id, None);
            assert_eq!(target.conversation.origin_message_id, None);
            assert_eq!(
                target
                    .conversation
                    .current_settings
                    .as_ref()
                    .expect("settings")
                    .author_note,
                None
            );
            assert_eq!(
                target
                    .conversation
                    .current_settings
                    .as_ref()
                    .expect("settings")
                    .background,
                settings.background
            );
            for (old, new) in original
                .conversation
                .participants
                .iter()
                .zip(&target.conversation.participants)
            {
                assert_ne!(old.id, new.id);
                assert_eq!(old.source, new.source);
                assert_eq!(old.enabled, new.enabled);
                assert_eq!(old.muted, new.muted);
            }
            assert_eq!(
                scalar::<i64>(
                    source.database.as_ref(),
                    "SELECT count(*) FROM conversation_messages WHERE conversation_id = ?1",
                    &target_id.to_string()
                ),
                0
            );
            assert_eq!(
                scalar::<i64>(
                    source.database.as_ref(),
                    "SELECT count(*) FROM conversation_initial_message_origins WHERE conversation_id = ?1",
                    &target_id.to_string()
                ),
                0
            );
            assert_eq!(
                scalar::<i64>(
                    source.database.as_ref(),
                    "SELECT count(*) FROM memory_items WHERE space_id IN (SELECT space_id FROM conversation_memory_spaces WHERE conversation_id = ?1)",
                    &target_id.to_string()
                ),
                0
            );
        }
    }

    #[test]
    fn duplicate_construction_with_messages_is_atomic_replayable_and_backup_valid() {
        for group in [false, true] {
            let source = if group {
                group_fixture()
            } else {
                direct_fixture()
            };
            let asset_id = stage_media_asset(source.database.as_ref(), "7a");
            let original = source
                .database
                .append_user_message(
                    &send_command(
                        &source,
                        "duplicate-source",
                        "de",
                        vec![
                            MessagePart::Text {
                                text: "Shared source".into(),
                            },
                            MessagePart::MediaAsset {
                                asset_id,
                                role: lettuce_conversations::MediaAssetRole::Attachment,
                            },
                        ],
                    ),
                    TimestampMillis::new(30),
                )
                .expect("source message")
                .value
                .id;
            let command = lettuce_conversations::DuplicateConversation {
                source_conversation_id: source.conversation_id,
                conversation_id: ConversationId::new(),
                title: Some("Owned title".into()),
                with_messages: true,
                operation: token("duplicate", "ab"),
            };
            let failed: Result<ConversationId, crate::ApiOperationError> =
                source.database.commit_api_operation(
                    "duplicate",
                    "duplicate",
                    "ab",
                    TimestampMillis::new(40),
                    |scope| {
                        scope
                            .duplicate_conversation(&command, TimestampMillis::new(40))
                            .map_err(|error| { tracing::warn!(%error, "duplicate construction with messages is atomic replayable and backup valid failed"); crate::ApiOperationError::Storage {
                                reason: "injected failure",
                            } })?;
                        Err(crate::ApiOperationError::Storage {
                            reason: "injected failure",
                        })
                    },
                );
            assert!(matches!(
                failed,
                Err(crate::ApiOperationError::Storage { .. })
            ));
            assert_eq!(
                scalar::<i64>(
                    source.database.as_ref(),
                    "SELECT count(*) FROM conversations WHERE id = ?1",
                    &command.conversation_id.to_string()
                ),
                0
            );
            assert_eq!(
                scalar::<i64>(
                    source.database.as_ref(),
                    "SELECT count(*) FROM conversation_outbox WHERE conversation_id = ?1",
                    &command.conversation_id.to_string()
                ),
                0
            );
            let copied = source
                .database
                .commit_api_operation(
                    "duplicate",
                    "duplicate",
                    "ab",
                    TimestampMillis::new(40),
                    |scope| {
                        scope
                            .duplicate_conversation(&command, TimestampMillis::new(40))
                            .map(|value| value.value.conversation.id)
                            .map_err(|error| { tracing::warn!(%error, "duplicate construction with messages is atomic replayable and backup valid failed"); crate::ApiOperationError::Storage {
                                reason: "injected failure",
                            } })
                    },
                )
                .expect("duplicate");
            let target = ConversationReader::get(source.database.as_ref(), copied).expect("target");
            assert_eq!(target.conversation.title, "Owned title");
            let page = ConversationReader::timeline_page(
                source.database.as_ref(),
                copied,
                target.conversation.active_branch_id,
                &PageRequest {
                    cursor: None,
                    limit: PageLimit::new(20),
                },
            )
            .expect("timeline");
            assert_eq!(page.items.len(), 1);
            assert_ne!(page.items[0].message.id, original);
            assert_eq!(page.items[0].message.created_at, TimestampMillis::new(30));
            assert!(page.items[0].active_revision.as_ref().expect("revision").parts.iter().any(|part| matches!(part, MessagePart::MediaAsset { asset_id: id, .. } if *id == asset_id)));
            source
                .database
                .purge_conversation(source.conversation_id, TimestampMillis::new(50))
                .expect("purge source");
            let replay: ConversationId = source
                .database
                .commit_api_operation(
                    "duplicate",
                    "duplicate",
                    "ab",
                    TimestampMillis::new(60),
                    |_| -> Result<ConversationId, crate::ApiOperationError> {
                        panic!("deleted source replay")
                    },
                )
                .expect("replay");
            assert_eq!(copied, replay);
            let conflict: Result<ConversationId, crate::ApiOperationError> =
                source.database.commit_api_operation(
                    "duplicate",
                    "duplicate",
                    "other",
                    TimestampMillis::new(60),
                    |_| panic!("changed digest"),
                );
            assert_eq!(conflict, Err(crate::ApiOperationError::Conflict));
            crate::backup::restore_writer::tests::assert_backup_round_trip(
                source.database.as_ref(),
            );
        }
    }

    #[test]
    fn duplicate_construction_keeps_added_members_and_current_participant_overrides() {
        let mut source = group_fixture();
        let character = CharacterId::new();
        let added_id = ConversationParticipantId::new();
        let (member, draft) = added_member(character, b"duplicate-added-member");
        source
            .database
            .add_participant(
                lettuce_conversations::PreparedParticipantAdd::new(
                    add_command(
                        &source,
                        source.revision,
                        token("duplicate-add", "ac"),
                        added_id,
                        character,
                        Some(member),
                        true,
                    ),
                    vec![draft],
                )
                .expect("prepared member"),
                TimestampMillis::new(20),
            )
            .expect("add member");
        source.revision = conversation_revision(&source);
        let model = staged_model(source.database.as_ref());
        source
            .database
            .update_participant_policy(
                &lettuce_conversations::UpdateParticipantPolicy {
                    conversation_id: source.conversation_id,
                    participant_id: source.characters[0],
                    expected_revision: source.revision,
                    operation: token("duplicate-policy", "ac"),
                    enabled: None,
                    muted: Some(true),
                    model_override: Some(SnapshotSelection::Explicit(model.clone())),
                    materialize: Vec::new(),
                    overrides: lettuce_conversations::ParticipantOverrides {
                        members: false,
                        muted: true,
                        member_models: true,
                    },
                },
                TimestampMillis::new(30),
            )
            .expect("current policy");
        let command = lettuce_conversations::DuplicateConversation {
            source_conversation_id: source.conversation_id,
            conversation_id: ConversationId::new(),
            title: None,
            with_messages: false,
            operation: token("duplicate-current", "ad"),
        };
        source
            .database
            .commit_api_operation(
                "duplicate",
                "duplicate-current",
                "ad",
                TimestampMillis::new(40),
                |scope| {
                    scope
                        .duplicate_conversation(&command, TimestampMillis::new(40))
                        .map(|value| value.value.conversation.id)
                        .map_err(|error| { tracing::warn!(%error, "duplicate construction keeps added members and current participant overrides failed"); crate::ApiOperationError::Storage {
                            reason: "injected failure",
                        } })
                },
            )
            .expect("duplicate");
        let target = ConversationReader::get(source.database.as_ref(), command.conversation_id)
            .expect("target");
        let original = ConversationReader::get(source.database.as_ref(), source.conversation_id)
            .expect("source");
        assert_eq!(target.conversation.participants.len(), 4);
        assert!(
            target.conversation.participants[3]
                .member_snapshot
                .is_some()
        );
        assert_ne!(target.conversation.participants[3].id, added_id);
        assert_eq!(
            target.conversation.participants[1].model_selection,
            SnapshotSelection::Explicit(model)
        );
        assert!(target.conversation.participants[1].muted);
        let mut expected_settings = original.conversation.current_settings;
        expected_settings
            .as_mut()
            .expect("source settings")
            .revision = Revision::INITIAL;
        assert_eq!(target.conversation.current_settings, expected_settings);
        crate::backup::restore_writer::tests::assert_backup_round_trip(source.database.as_ref());
    }

    #[test]
    fn branch_delete_refuses_root_and_active_and_atomically_preserves_descendant_ancestors() {
        let mut fixture = direct_fixture();
        let root = fixture.branch_id;
        let root_space = {
            let mut connection = fixture.database.connection().expect("connection");
            let transaction = connection.transaction().expect("transaction");
            let space = crate::memory::memory_adapter::create_conversation_space_in(
                &transaction,
                fixture.conversation_id,
                root,
            )
            .expect("root memory");
            transaction.commit().expect("commit space");
            space
        };
        let root_message = fixture
            .database
            .append_user_message(
                &send_command(&fixture, "delete-root-source", "ab", text("root")),
                TimestampMillis::new(20),
            )
            .expect("root message")
            .value
            .id;
        fixture.revision = conversation_revision(&fixture);
        let child = fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: root,
                    at_message_id: Some(root_message),
                    expected_revision: fixture.revision,
                    operation: token("delete-child-create", "ab"),
                },
                TimestampMillis::new(30),
            )
            .expect("child")
            .value
            .branch
            .id;
        fixture.branch_id = child;
        fixture.revision = conversation_revision(&fixture);
        let shared = fixture
            .database
            .append_user_message(
                &send_command(&fixture, "delete-shared", "ab", text("shared")),
                TimestampMillis::new(40),
            )
            .expect("shared message")
            .value
            .id;
        fixture.revision = conversation_revision(&fixture);
        let descendant = fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: child,
                    at_message_id: Some(shared),
                    expected_revision: fixture.revision,
                    operation: token("delete-descendant-create", "ab"),
                },
                TimestampMillis::new(50),
            )
            .expect("descendant")
            .value
            .branch
            .id;
        fixture.revision = conversation_revision(&fixture);
        fixture
            .database
            .select_branch(
                &SelectBranch {
                    conversation_id: fixture.conversation_id,
                    branch_id: child,
                    expected_revision: fixture.revision,
                    operation: token("delete-select-child", "ab"),
                },
                TimestampMillis::new(60),
            )
            .expect("select child");
        fixture.revision = conversation_revision(&fixture);
        let exclusive = fixture
            .database
            .append_user_message(
                &send_command(&fixture, "delete-exclusive", "ab", text("exclusive")),
                TimestampMillis::new(70),
            )
            .expect("exclusive message")
            .value
            .id;
        fixture.revision = conversation_revision(&fixture);
        fixture
            .database
            .select_branch(
                &SelectBranch {
                    conversation_id: fixture.conversation_id,
                    branch_id: descendant,
                    expected_revision: fixture.revision,
                    operation: token("delete-select-descendant", "ab"),
                },
                TimestampMillis::new(80),
            )
            .expect("select descendant");
        fixture.revision = conversation_revision(&fixture);
        let command = lettuce_conversations::DeleteBranch {
            conversation_id: fixture.conversation_id,
            branch_id: child,
            expected_revision: fixture.revision,
            operation: token("delete-child", "ac"),
        };
        for refused in [root, descendant] {
            let mut invalid = command.clone();
            invalid.branch_id = refused;
            assert_eq!(
                fixture
                    .database
                    .delete_branch(&invalid, TimestampMillis::new(90)),
                Err(ConversationRepositoryError::Dependency)
            );
        }
        let child_space: lettuce_types::MemorySpaceId = scalar::<String>(
            fixture.database.as_ref(),
            "SELECT space_id FROM conversation_memory_spaces WHERE branch_id = ?1 AND pooled = 0",
            &child.to_string(),
        )
        .parse()
        .expect("child space id");
        use lettuce_memory::{DynamicMemoryRunRepository, MemoryRepository};
        let source_item = ConversationReader::timeline_page(
            fixture.database.as_ref(),
            fixture.conversation_id,
            child,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(20),
            },
        )
        .expect("source timeline")
        .items
        .into_iter()
        .find(|item| item.message.id == root_message)
        .expect("root source");
        let admitted = fixture
            .database
            .admit_dynamic_memory_run_attempt(lettuce_memory::NewDynamicMemoryRunAttempt {
                run_id: lettuce_types::DynamicMemoryRunId::new(),
                attempt_id: lettuce_types::DynamicMemoryAttemptId::new(),
                conversation_id: fixture.conversation_id,
                branch_id: child,
                space_id: child_space,
                starting_memory: MemoryRepository::get(fixture.database.as_ref(), child_space)
                    .expect("child memory")
                    .expect("child space"),
                cycle_start_change: None,
                source_messages: vec![lettuce_memory::DynamicMemorySourceMessage {
                    message_id: root_message,
                    role: source_item.message.role,
                    render_source: source_item.message.active_render_source,
                    effective_time: source_item.message.effective_time,
                }],
                profile: crate::memory::dynamic_memory_run_adapter::tests::profile(),
                time_awareness_enabled: false,
                supersession_enabled: false,
                group_companion_members: Vec::new(),
                structured_fallback_format:
                    lettuce_memory::DynamicMemoryStructuredFallbackFormat::Xml,
                summary_window: lettuce_memory::DynamicMemorySummaryWindow {
                    message_interval: 2,
                    start: 0,
                    end: 1,
                },
                tool_request: lettuce_memory::dynamic_memory_tool_request_for_run(
                    lettuce_memory::DynamicMemoryToolOptions {
                        group: false,
                        supersession_enabled: false,
                        require_source_message_id: false,
                        group_companion: None,
                    },
                    &|key| key.to_owned(),
                ),
                job_id: lettuce_types::JobId::new(),
                job_attempt: None,
                now: TimestampMillis::new(85),
            })
            .expect("queued memory attempt");
        assert_eq!(
            fixture
                .database
                .delete_branch(&command, TimestampMillis::new(86)),
            Err(ConversationRepositoryError::Busy)
        );
        let processing = fixture
            .database
            .transition_dynamic_memory_attempt(
                admitted.attempt.id,
                admitted.attempt.revision,
                lettuce_memory::DynamicMemoryAttemptStatus::Processing,
                None,
                TimestampMillis::new(87),
            )
            .expect("dispatched memory attempt");
        assert_eq!(
            fixture
                .database
                .delete_branch(&command, TimestampMillis::new(88)),
            Err(ConversationRepositoryError::Busy)
        );
        assert_eq!(
            fixture
                .database
                .load_dynamic_memory_attempt(processing.id)
                .expect("unchanged attempt"),
            processing
        );
        let retry = fixture
            .database
            .recover_dynamic_memory_attempt(lettuce_memory::NewDynamicMemoryAttemptRecovery {
                run_id: admitted.run.id,
                parent_attempt_id: processing.id,
                child_attempt_id: lettuce_types::DynamicMemoryAttemptId::new(),
                job_id: lettuce_types::JobId::new(),
                job_attempt: None,
                now: TimestampMillis::new(89),
            })
            .expect("retry memory attempt");
        fixture
            .database
            .transition_dynamic_memory_attempt(
                retry.child.id,
                retry.child.revision,
                lettuce_memory::DynamicMemoryAttemptStatus::Failed,
                Some(lettuce_memory::DynamicMemoryAttemptFailureCode::ProviderUnavailable),
                TimestampMillis::new(89),
            )
            .expect("settle retry");
        fixture.database.connection().expect("connection").execute_batch("CREATE TEMP TRIGGER fail_branch_delete BEFORE INSERT ON conversation_outbox BEGIN SELECT RAISE(ABORT, 'injected delete failure'); END;").expect("inject failure");
        assert!(
            fixture
                .database
                .delete_branch(&command, TimestampMillis::new(90))
                .is_err()
        );
        assert_eq!(
            scalar::<String>(
                fixture.database.as_ref(),
                "SELECT status FROM conversation_branches WHERE id = ?1",
                &child.to_string()
            ),
            "active"
        );
        assert_eq!(
            scalar::<i64>(
                fixture.database.as_ref(),
                "SELECT count(*) FROM conversation_memory_spaces WHERE branch_id = ?1",
                &child.to_string()
            ),
            1
        );
        assert_eq!(
            scalar::<String>(
                fixture.database.as_ref(),
                "SELECT visibility FROM conversation_messages WHERE id = ?1",
                &exclusive.to_string()
            ),
            "visible"
        );
        assert_eq!(conversation_revision(&fixture), fixture.revision);
        fixture
            .database
            .connection()
            .expect("connection")
            .execute_batch("DROP TRIGGER fail_branch_delete;")
            .expect("remove injection");
        let deleted = fixture
            .database
            .delete_branch(&command, TimestampMillis::new(90))
            .expect("delete");
        assert_eq!(
            deleted.value.branch.status,
            lettuce_conversations::BranchStatus::Tombstoned
        );
        assert_eq!(deleted.value.conversation.active_branch_id, descendant);
        assert_eq!(
            scalar::<i64>(
                fixture.database.as_ref(),
                "SELECT count(*) FROM conversation_memory_spaces WHERE branch_id = ?1",
                &child.to_string()
            ),
            0
        );
        assert_eq!(
            scalar::<i64>(
                fixture.database.as_ref(),
                "SELECT count(*) FROM memory_spaces WHERE id = ?1",
                &root_space.to_string()
            ),
            1
        );
        assert_eq!(
            scalar::<i64>(
                fixture.database.as_ref(),
                "SELECT count(*) FROM conversation_memory_spaces WHERE conversation_id = ?1",
                &fixture.conversation_id.to_string()
            ),
            2
        );
        assert_eq!(
            scalar::<String>(
                fixture.database.as_ref(),
                "SELECT visibility FROM conversation_messages WHERE id = ?1",
                &shared.to_string()
            ),
            "visible"
        );
        assert_eq!(
            scalar::<String>(
                fixture.database.as_ref(),
                "SELECT visibility FROM conversation_messages WHERE id = ?1",
                &exclusive.to_string()
            ),
            "tombstoned"
        );
        let timeline = ConversationReader::timeline_page(
            fixture.database.as_ref(),
            fixture.conversation_id,
            descendant,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(20),
            },
        )
        .expect("descendant timeline");
        assert_eq!(timeline.items.len(), 2);
        assert!(timeline.items.iter().any(|item| item.message.id == shared));
        assert_eq!(
            fixture
                .database
                .delete_branch(&command, TimestampMillis::new(100))
                .expect("replay")
                .operation,
            deleted.operation
        );
        let mut changed = command;
        changed.operation = token("delete-child", "ad");
        assert_eq!(
            fixture
                .database
                .delete_branch(&changed, TimestampMillis::new(100)),
            Err(ConversationRepositoryError::Conflict)
        );
        let peer = Database::open_in_memory().expect("fresh peer");
        sync_all(fixture.database.as_ref(), &peer, 1_000);
        let copied =
            ConversationReader::get(&peer, fixture.conversation_id).expect("synced topology");
        let parent = copied
            .branches
            .iter()
            .find(|branch| branch.id == child)
            .expect("retained deleted parent");
        assert_eq!(
            parent.status,
            lettuce_conversations::BranchStatus::Tombstoned
        );
        assert_eq!(parent.parent_branch_id, Some(root));
        let timeline = ConversationReader::timeline_page(
            &peer,
            fixture.conversation_id,
            descendant,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(20),
            },
        )
        .expect("synced descendant");
        assert_eq!(timeline.items.len(), 2);
        let mut stale = parent.clone();
        stale.status = lettuce_conversations::BranchStatus::Active;
        let mut connection = peer.connection().expect("peer connection");
        let transaction = connection.transaction().expect("peer transaction");
        crate::sync::conversation_sync_adapter::sync_insert_branch(&transaction, &stale)
            .expect("old active payload");
        transaction.commit().expect("commit stale payload");
        drop(connection);
        assert_eq!(
            scalar::<String>(
                &peer,
                "SELECT status FROM conversation_branches WHERE id = ?1",
                &child.to_string()
            ),
            "tombstoned"
        );
        crate::backup::restore_writer::tests::assert_backup_round_trip(fixture.database.as_ref());
    }

    #[test]
    fn branch_delete_sync_wins_over_concurrent_and_later_active_labels() {
        let mut fixture = direct_fixture();
        let root = fixture.branch_id;
        let message = fixture
            .database
            .append_user_message(
                &send_command(&fixture, "delete-sync-source", "ab", text("source")),
                TimestampMillis::new(20),
            )
            .expect("message")
            .value
            .id;
        fixture.revision = conversation_revision(&fixture);
        let child = fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: root,
                    at_message_id: Some(message),
                    expected_revision: fixture.revision,
                    operation: token("delete-sync-fork", "ab"),
                },
                TimestampMillis::new(30),
            )
            .expect("fork")
            .value
            .branch
            .id;
        let peer = Database::open_in_memory().expect("peer");
        sync_all(fixture.database.as_ref(), &peer, 100);
        fixture.revision = conversation_revision(&fixture);
        fixture
            .database
            .select_branch(
                &SelectBranch {
                    conversation_id: fixture.conversation_id,
                    branch_id: root,
                    expected_revision: fixture.revision,
                    operation: token("delete-sync-root", "ab"),
                },
                TimestampMillis::new(40),
            )
            .expect("root selection");
        fixture.revision = conversation_revision(&fixture);
        fixture
            .database
            .delete_branch(
                &lettuce_conversations::DeleteBranch {
                    conversation_id: fixture.conversation_id,
                    branch_id: child,
                    expected_revision: fixture.revision,
                    operation: token("delete-sync-delete", "ab"),
                },
                TimestampMillis::new(50),
            )
            .expect("delete");
        peer.connection().expect("connection").execute("UPDATE conversation_branches SET label = 'Concurrent label',label_updated_at = 200,updated_at = 200 WHERE id = ?1",[child.to_string()]).expect("concurrent label");
        sync_all(fixture.database.as_ref(), &peer, 300);
        assert_eq!(
            scalar::<String>(
                &peer,
                "SELECT status FROM conversation_branches WHERE id = ?1",
                &child.to_string()
            ),
            "tombstoned"
        );
        assert_eq!(
            scalar::<String>(
                &peer,
                "SELECT label FROM conversation_branches WHERE id = ?1",
                &child.to_string()
            ),
            "Concurrent label"
        );
        sync_all(&peer, fixture.database.as_ref(), 400);
        peer.connection().expect("connection").execute("UPDATE conversation_branches SET status = 'active',label = 'Later active label',label_updated_at = 500,updated_at = 500 WHERE id = ?1",[child.to_string()]).expect("stale client active edit");
        sync_all(&peer, fixture.database.as_ref(), 600);
        assert_eq!(
            scalar::<String>(
                fixture.database.as_ref(),
                "SELECT status FROM conversation_branches WHERE id = ?1",
                &child.to_string()
            ),
            "tombstoned"
        );
        assert_eq!(
            scalar::<String>(
                fixture.database.as_ref(),
                "SELECT label FROM conversation_branches WHERE id = ?1",
                &child.to_string()
            ),
            "Later active label"
        );
        sync_all(fixture.database.as_ref(), &peer, 700);
        assert_eq!(
            scalar::<String>(
                &peer,
                "SELECT status FROM conversation_branches WHERE id = ?1",
                &child.to_string()
            ),
            "tombstoned"
        );
    }

    #[test]
    fn conversation_lineage_survives_removing_the_source_and_round_trips() {
        let source = direct_fixture();
        let destination = direct_fixture_on(source.database.clone());
        let source_message = source
            .database
            .append_user_message(
                &send_command(&source, "lineage-source", "da", text("source")),
                TimestampMillis::new(20),
            )
            .expect("source message")
            .value
            .id;
        destination.database.connection().expect("connection").execute(
            "UPDATE conversations SET origin_conversation_id = ?2, origin_message_id = ?3 WHERE id = ?1",
            params![destination.conversation_id.to_string(), source.conversation_id.to_string(), source_message.to_string()],
        ).expect("persist lineage");
        destination
            .database
            .purge_conversation(source.conversation_id, TimestampMillis::new(400))
            .expect("purge source");
        let aggregate = lettuce_conversations::ConversationReader::get(
            destination.database.as_ref(),
            destination.conversation_id,
        )
        .expect("copied conversation");
        let value = serde_json::to_value(&aggregate.conversation).expect("serialize lineage");
        assert_eq!(
            value["origin_conversation_id"],
            source.conversation_id.to_string()
        );
        assert_eq!(value["origin_message_id"], source_message.to_string());
        let peer = Database::open_in_memory().expect("peer");
        sync_all(destination.database.as_ref(), &peer, 1_000);
        let synced =
            lettuce_conversations::ConversationReader::get(&peer, destination.conversation_id)
                .expect("synced copy");
        assert_eq!(
            synced.conversation.origin_conversation_id,
            Some(source.conversation_id)
        );
        assert_eq!(synced.conversation.origin_message_id, Some(source_message));
        let mut check = lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(
            destination.database.as_ref(),
        )
        .expect("backup graph");
        check
            .conversation_history
            .canonicalize_and_validate(&std::collections::BTreeSet::new())
            .expect("lineage history valid");
        check
            .conversation_runtime
            .canonicalize_and_validate(&check.conversation_history)
            .expect("runtime valid");
        check
            .conversation_usage
            .canonicalize_and_validate(&check.conversation_runtime, &check.job_backup)
            .expect("usage valid");
        check
            .conversation_outbox
            .canonicalize_and_validate(
                &check.conversation_history,
                &check.conversation_runtime,
                &check.conversation_usage,
            )
            .expect("outbox valid");
        let graph = crate::backup::restore_writer::tests::assert_backup_round_trip(
            destination.database.as_ref(),
        );
        let backed_up = graph
            .conversation_history
            .conversations
            .iter()
            .find(|entry| entry.aggregate.conversation.id == destination.conversation_id)
            .expect("backed up copy");
        assert_eq!(
            backed_up.aggregate.conversation.origin_conversation_id,
            Some(source.conversation_id)
        );
        assert_eq!(
            backed_up.aggregate.conversation.origin_message_id,
            Some(source_message)
        );
    }

    #[test]
    fn failed_branch_rename_rolls_back_label_revision_and_receipt() {
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "rename-rollback");
        let fork = fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: fixture.branch_id,
                    at_message_id: Some(messages[1]),
                    expected_revision: fixture.revision,
                    operation: token("rollback-fork", "ac"),
                },
                TimestampMillis::new(300),
            )
            .expect("fork");
        fixture.database.connection().expect("connection").execute_batch(
            "CREATE TRIGGER fail_branch_rename_outbox BEFORE INSERT ON conversation_outbox BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;"
        ).expect("inject failure");
        let command = lettuce_conversations::RenameBranch {
            conversation_id: fixture.conversation_id,
            branch_id: fork.value.branch.id,
            label: "Changed".into(),
            expected_revision: fork.value.conversation.revision,
            operation: token("failed-rename", "ca"),
        };
        assert!(
            fixture
                .database
                .rename_branch(&command, TimestampMillis::new(310))
                .is_err()
        );
        let aggregate = lettuce_conversations::ConversationReader::get(
            fixture.database.as_ref(),
            fixture.conversation_id,
        )
        .expect("unchanged conversation");
        assert_eq!(
            aggregate.conversation.revision,
            fork.value.conversation.revision
        );
        assert_eq!(
            aggregate
                .branches
                .iter()
                .find(|branch| branch.id == command.branch_id)
                .expect("branch"),
            &fork.value.branch
        );
        assert!(
            lettuce_conversations::ConversationReader::operation_record(
                fixture.database.as_ref(),
                fixture.conversation_id,
                OperationKind::RenameBranch,
                &command.operation
            )
            .expect("receipt lookup")
            .is_none()
        );
    }

    #[test]
    fn branch_labels_sync_by_edit_time_without_changing_topology() {
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "label-sync");
        let forked = fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: fixture.branch_id,
                    at_message_id: Some(messages[1]),
                    expected_revision: fixture.revision,
                    operation: token("label-sync-fork", "ed"),
                },
                TimestampMillis::new(300),
            )
            .expect("fork");
        let b = Database::open_in_memory().expect("second device");
        sync_all(fixture.database.as_ref(), &b, 1_000);
        let branch = forked.value.branch.id;
        let rename = |database: &Database, label: &str, at: i64| {
            database.connection().expect("connection").execute(
                "UPDATE conversation_branches SET label = ?3, label_updated_at = ?4, updated_at = max(updated_at, ?4), revision = revision + 1 WHERE conversation_id = ?1 AND id = ?2",
                params![fixture.conversation_id.to_string(), branch.to_string(), label, at],
            ).expect("label edit");
        };
        rename(fixture.database.as_ref(), "newer", 400);
        rename(&b, "older", 350);
        b.connection().expect("connection").execute(
            "UPDATE conversation_branches SET updated_at = 500 WHERE conversation_id = ?1 AND id = ?2",
            params![fixture.conversation_id.to_string(), branch.to_string()],
        ).expect("later message write");
        sync_all(&b, fixture.database.as_ref(), 1_100);
        sync_all(fixture.database.as_ref(), &b, 1_200);
        for database in [fixture.database.as_ref(), &b] {
            let aggregate =
                ConversationReader::get(database, fixture.conversation_id).expect("read");
            let synced = aggregate
                .branches
                .iter()
                .find(|entry| entry.id == branch)
                .expect("branch");
            assert_eq!(synced.label.as_deref(), Some("newer"));
            assert_eq!(synced.parent_branch_id, Some(fixture.branch_id));
            assert_eq!(synced.fork_message_id, Some(messages[1]));
            assert_eq!(synced.created_at, TimestampMillis::new(300));
        }
    }

    #[test]
    fn explicit_fork_stores_the_legacy_default_label() {
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "label-fork");
        let command = ForkBranch {
            conversation_id: fixture.conversation_id,
            source_branch_id: fixture.branch_id,
            at_message_id: Some(messages[1]),
            expected_revision: fixture.revision,
            operation: token("label-fork", "de"),
        };
        let forked = fixture
            .database
            .fork_branch(&command, TimestampMillis::new(200))
            .expect("fork");
        let connection = fixture.database.connection().expect("connection");
        let label: Option<String> = connection
            .query_row(
                "SELECT label FROM conversation_branches WHERE conversation_id = ?1 AND id = ?2",
                params![
                    fixture.conversation_id.to_string(),
                    forked.value.branch.id.to_string()
                ],
                |row| row.get(0),
            )
            .expect("stored label");
        assert_eq!(
            label,
            Some(format!("{} (branch)", forked.value.conversation.title))
        );
    }

    #[test]
    fn user_fork_creates_its_own_memory_binding_and_replays_once() {
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "memory-fork");
        let space_id = lettuce_types::MemorySpaceId::new();
        {
            let mut connection = fixture.database.connection().expect("connection");
            let transaction = connection.transaction().expect("transaction");
            crate::memory::memory_adapter::insert_space_in(
                &transaction,
                fixture.conversation_id,
                fixture.branch_id,
                &lettuce_memory::MemorySpaceSnapshot {
                    id: space_id,
                    revision: Revision::INITIAL,
                    items: Vec::new(),
                },
            )
            .expect("own memory");
            transaction.commit().expect("commit");
        }
        let command = ForkBranch {
            conversation_id: fixture.conversation_id,
            source_branch_id: fixture.branch_id,
            at_message_id: Some(messages[1]),
            expected_revision: fixture.revision,
            operation: token("memory-fork", "cd"),
        };
        let forked = fixture
            .database
            .fork_branch(&command, TimestampMillis::new(200))
            .expect("fork");
        let replay = fixture
            .database
            .fork_branch(&command, TimestampMillis::new(200))
            .expect("replay");
        assert_eq!(forked.value.branch.id, replay.value.branch.id);
        let connection = fixture.database.connection().expect("connection");
        let spaces: Vec<String> = connection.prepare("SELECT space_id FROM conversation_memory_spaces WHERE conversation_id = ?1 AND pooled = 0 ORDER BY branch_id").expect("query")
            .query_map([fixture.conversation_id.to_string()], |row| row.get(0)).expect("rows").collect::<Result<_, _>>().expect("spaces");
        assert_eq!(spaces.len(), 2);
        assert!(spaces.contains(&space_id.to_string()));
        assert_ne!(spaces[0], spaces[1]);
    }

    #[test]
    fn implicit_memory_forks_roll_back_on_seed_failure_and_retry_atomically() {
        for message_delete in [false, true] {
            let mut fixture = direct_fixture();
            let messages = conversation_with_two_exchanges(&mut fixture, "implicit-memory-fork");
            {
                let mut connection = fixture.database.connection().expect("connection");
                let transaction = connection.transaction().expect("transaction");
                crate::memory::memory_adapter::create_conversation_space_in(
                    &transaction,
                    fixture.conversation_id,
                    fixture.branch_id,
                )
                .expect("parent memory");
                transaction.commit().expect("parent binding");
            }
            if message_delete {
                fixture
                    .database
                    .fork_branch(
                        &ForkBranch {
                            conversation_id: fixture.conversation_id,
                            source_branch_id: fixture.branch_id,
                            at_message_id: Some(messages[1]),
                            expected_revision: fixture.revision,
                            operation: token("implicit-shared-fork", "cd"),
                        },
                        TimestampMillis::new(180),
                    )
                    .expect("sharing branch");
                fixture.revision = conversation_revision(&fixture);
                fixture
                    .database
                    .select_branch(
                        &SelectBranch {
                            conversation_id: fixture.conversation_id,
                            branch_id: fixture.branch_id,
                            expected_revision: fixture.revision,
                            operation: token("implicit-select-root", "cd"),
                        },
                        TimestampMillis::new(181),
                    )
                    .expect("select root");
                fixture.revision = conversation_revision(&fixture);
            }
            let branches_before: i64 = scalar::<i64>(
                &fixture.database,
                "SELECT count(*) FROM conversation_branches WHERE conversation_id = ?1",
                &fixture.conversation_id.to_string(),
            );
            fixture.database.connection().expect("connection").execute_batch("CREATE TEMP TRIGGER fail_implicit_seed BEFORE INSERT ON memory_spaces BEGIN SELECT RAISE(ABORT, 'injected seed failure'); END;").expect("inject seed failure");
            let command = TombstoneMessage {
                conversation_id: fixture.conversation_id,
                message_id: messages[1],
                expected_revision: fixture.revision,
                operation: token("implicit-delete", "cd"),
                descendants: if message_delete {
                    DescendantPolicy::Preserve
                } else {
                    DescendantPolicy::Fork
                },
            };
            let apply = || {
                if message_delete {
                    fixture
                        .database
                        .delete_message(&command, TimestampMillis::new(200))
                        .map(|_| ())
                } else {
                    fixture
                        .database
                        .tombstone_message(&command, TimestampMillis::new(200))
                        .map(|_| ())
                }
            };
            assert!(apply().is_err());
            assert_eq!(conversation_revision(&fixture), fixture.revision);
            assert_eq!(
                scalar::<i64>(
                    &fixture.database,
                    "SELECT count(*) FROM conversation_branches WHERE conversation_id = ?1",
                    &fixture.conversation_id.to_string()
                ),
                branches_before
            );
            fixture
                .database
                .connection()
                .expect("connection")
                .execute_batch("DROP TRIGGER fail_implicit_seed;")
                .expect("remove injection");
            apply().expect("same operation retry");
            apply().expect("exact operation replay");
            let aggregate =
                ConversationReader::get(fixture.database.as_ref(), fixture.conversation_id)
                    .expect("conversation");
            assert_ne!(aggregate.conversation.active_branch_id, fixture.branch_id);
            assert_eq!(
                aggregate.branches.len(),
                usize::try_from(branches_before + 1).expect("branch count")
            );
            let spaces: i64 = scalar::<i64>(
                &fixture.database,
                "SELECT count(*) FROM conversation_memory_spaces WHERE conversation_id = ?1 AND pooled = 0",
                &fixture.conversation_id.to_string(),
            );
            assert_eq!(spaces, branches_before + 1);
        }
    }

    #[test]
    fn memory_seed_failure_rolls_back_branch_selection_and_operation() {
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "memory-rollback");
        {
            let mut connection = fixture.database.connection().expect("connection");
            let transaction = connection.transaction().expect("transaction");
            crate::memory::memory_adapter::create_conversation_space_in(
                &transaction,
                fixture.conversation_id,
                fixture.branch_id,
            )
            .expect("parent memory");
            transaction.commit().expect("commit");
            connection.execute_batch("CREATE TEMP TRIGGER fail_memory_seed BEFORE INSERT ON memory_spaces BEGIN SELECT RAISE(ABORT, 'injected seed failure'); END;").expect("inject failure");
        }
        let command = ForkBranch {
            conversation_id: fixture.conversation_id,
            source_branch_id: fixture.branch_id,
            at_message_id: Some(messages[1]),
            expected_revision: fixture.revision,
            operation: token("memory-rollback", "cd"),
        };
        assert!(
            fixture
                .database
                .fork_branch(&command, TimestampMillis::new(200))
                .is_err()
        );
        let connection = fixture.database.connection().expect("connection");
        let branches: i64 = connection
            .query_row(
                "SELECT count(*) FROM conversation_branches WHERE conversation_id = ?1",
                [fixture.conversation_id.to_string()],
                |row| row.get(0),
            )
            .expect("branches");
        assert_eq!(branches, 1);
        let selected: String = connection
            .query_row(
                "SELECT active_branch_id FROM conversations WHERE id = ?1",
                [fixture.conversation_id.to_string()],
                |row| row.get(0),
            )
            .expect("selected branch");
        assert_eq!(selected, fixture.branch_id.to_string());
        connection
            .execute_batch("DROP TRIGGER fail_memory_seed;")
            .expect("remove injection");
        drop(connection);
        let forked = fixture
            .database
            .fork_branch(&command, TimestampMillis::new(200))
            .expect("retry");
        assert_eq!(
            forked.value.branch.parent_branch_id,
            Some(fixture.branch_id)
        );
    }

    fn memory_source(
        fixture: &Fixture,
        message_id: MessageId,
    ) -> lettuce_memory::DynamicMemorySourceMessage {
        let (role, revision, candidate, effective_time): (String, Option<String>, Option<String>, i64) =
            fixture
                .database
                .connection()
                .expect("connection")
                .query_row(
                    "SELECT role, active_revision_id, active_candidate_id, effective_time FROM conversation_messages WHERE conversation_id = ?1 AND id = ?2",
                    params![fixture.conversation_id.to_string(), message_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .expect("message");
        lettuce_memory::DynamicMemorySourceMessage {
            message_id,
            role: if role == "user" {
                MessageRole::User
            } else {
                MessageRole::Assistant
            },
            render_source: match candidate {
                Some(candidate) => lettuce_conversations::MessageRenderSource::Candidate(
                    candidate.parse().expect("candidate id"),
                ),
                None => lettuce_conversations::MessageRenderSource::Revision(
                    revision.expect("revision").parse().expect("revision id"),
                ),
            },
            effective_time: TimestampMillis::new(effective_time),
        }
    }

    fn summary_view(
        database: &Database,
        conversation_id: ConversationId,
        branch_id: ConversationBranchId,
    ) -> Option<(String, u64, u64)> {
        use lettuce_memory::{MemoryRepository, MemorySummaryRepository};
        let space = database
            .get_for_branch(conversation_id, branch_id)
            .expect("memory")
            .expect("space")
            .id;
        database
            .get_summary(space)
            .expect("summary")
            .map(|summary| (summary.text, summary.window_start, summary.window_end))
    }

    struct InheritedScenario {
        fixture: Fixture,
        root: ConversationBranchId,
        parent: ConversationBranchId,
        child: ConversationBranchId,
        root_last: MessageId,
        parent_user: MessageId,
        parent_assistant: MessageId,
        child_user: MessageId,
    }

    fn user_messages(fixture: &mut Fixture, key: &str, count: i64, at: i64) -> Vec<MessageId> {
        (0..count)
            .map(|index| {
                let id = fixture
                    .database
                    .append_user_message(
                        &send_command(
                            fixture,
                            &format!("{key}-{index}"),
                            "ab",
                            text("memory test"),
                        ),
                        TimestampMillis::new(at + index),
                    )
                    .expect("user message")
                    .value
                    .id;
                fixture.revision = conversation_revision(fixture);
                id
            })
            .collect()
    }

    const INHERITED_SUMMARY: (&str, u64, u64) = ("Parent summary", 2, 4);

    fn fork_at(
        fixture: &mut Fixture,
        source: ConversationBranchId,
        at: MessageId,
        key: &str,
        now: i64,
    ) -> ConversationBranchId {
        let branch = fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: source,
                    at_message_id: Some(at),
                    expected_revision: fixture.revision,
                    operation: token(key, "ab"),
                },
                TimestampMillis::new(now),
            )
            .expect("fork")
            .value
            .branch
            .id;
        fixture.revision = conversation_revision(fixture);
        branch
    }

    fn select(fixture: &mut Fixture, branch_id: ConversationBranchId, key: &str, now: i64) {
        fixture
            .database
            .select_branch(
                &SelectBranch {
                    conversation_id: fixture.conversation_id,
                    branch_id,
                    expected_revision: fixture.revision,
                    operation: token(key, "ab"),
                },
                TimestampMillis::new(now),
            )
            .expect("select branch");
        fixture.revision = conversation_revision(fixture);
    }

    fn inherited_scenario() -> InheritedScenario {
        use crate::memory::dynamic_memory_run_adapter::tests::{checkpointed_window, finish};
        use lettuce_memory::MemoryRepository;
        let mut fixture = direct_fixture();
        let messages = user_messages(&mut fixture, "inherit", 4, 20);
        let root = fixture.branch_id;
        {
            let mut connection = fixture.database.connection().expect("connection");
            let transaction = connection.transaction().expect("transaction");
            crate::memory::memory_adapter::create_conversation_space_in(
                &transaction,
                fixture.conversation_id,
                root,
            )
            .expect("root memory");
            transaction.commit().expect("commit");
        }
        let parent = fork_at(&mut fixture, root, messages[1], "inherit-parent", 300);
        fixture.branch_id = parent;
        let parent_pair = user_messages(&mut fixture, "inherit-parent", 2, 310);
        let (parent_user, parent_assistant) = (parent_pair[0], parent_pair[1]);
        let parent_space = fixture
            .database
            .get_for_branch(fixture.conversation_id, parent)
            .expect("memory")
            .expect("space")
            .id;
        let parent_run = checkpointed_window(
            &fixture.database,
            fixture.conversation_id,
            parent_space,
            &[
                memory_source(&fixture, parent_user),
                memory_source(&fixture, parent_assistant),
            ],
            "Parent summary",
            330,
            2,
        );
        finish(&fixture.database, &parent_run, true, 335);
        let child = fork_at(&mut fixture, parent, parent_assistant, "inherit-child", 340);
        fixture.branch_id = child;
        let child_pair = user_messages(&mut fixture, "inherit-child", 2, 350);
        let (child_user, child_assistant) = (child_pair[0], child_pair[1]);
        let child_space = fixture
            .database
            .get_for_branch(fixture.conversation_id, child)
            .expect("memory")
            .expect("space")
            .id;
        let child_run = checkpointed_window(
            &fixture.database,
            fixture.conversation_id,
            child_space,
            &[
                memory_source(&fixture, child_user),
                memory_source(&fixture, child_assistant),
            ],
            "Child summary",
            370,
            4,
        );
        finish(&fixture.database, &child_run, true, 375);
        select(&mut fixture, root, "inherit-select-root", 380);
        InheritedScenario {
            fixture,
            root,
            parent,
            child,
            root_last: messages[3],
            parent_user,
            parent_assistant,
            child_user,
        }
    }

    fn delete_inherited_parent(scenario: &mut InheritedScenario) {
        let fixture = &mut scenario.fixture;
        fixture
            .database
            .delete_branch(
                &lettuce_conversations::DeleteBranch {
                    conversation_id: fixture.conversation_id,
                    branch_id: scenario.parent,
                    expected_revision: fixture.revision,
                    operation: token("inherit-delete-parent", "ab"),
                },
                TimestampMillis::new(420),
            )
            .expect("delete parent");
        fixture.revision = conversation_revision(fixture);
    }

    fn forked_summary(
        scenario: &mut InheritedScenario,
        key: &str,
        now: i64,
    ) -> Option<(String, u64, u64)> {
        let child = scenario.child;
        let at = scenario.child_user;
        let branch = fork_at(&mut scenario.fixture, child, at, key, now);
        summary_view(
            &scenario.fixture.database,
            scenario.fixture.conversation_id,
            branch,
        )
    }

    fn copied_summary(scenario: &InheritedScenario) -> Option<(String, u64, u64)> {
        let fixture = &scenario.fixture;
        let mut copy = direct_fixture_on(fixture.database.clone());
        let copy_messages = user_messages(&mut copy, "inherit-copy", 2, 20);
        let map: std::collections::HashMap<MessageId, MessageId> = [
            (scenario.parent_user, copy_messages[0]),
            (scenario.parent_assistant, copy_messages[1]),
        ]
        .into_iter()
        .collect();
        let mut connection = fixture.database.connection().expect("connection");
        let transaction = connection.transaction().expect("transaction");
        crate::memory::memory_branch_adapter::seed_new_conversation_space_in(
            &transaction,
            fixture.conversation_id,
            scenario.child,
            (copy.conversation_id, copy.branch_id),
            Some(scenario.child_user),
            &map,
        )
        .expect("copy seed");
        let space: String = transaction
            .query_row(
                "SELECT space_id FROM conversation_memory_spaces WHERE conversation_id = ?1 AND branch_id = ?2 AND pooled = 0",
                params![copy.conversation_id.to_string(), copy.branch_id.to_string()],
                |row| row.get(0),
            )
            .expect("copy space");
        let summary = crate::memory::memory_adapter::get_summary_in(
            &transaction,
            space.parse().expect("space id"),
        )
        .expect("summary");
        transaction.commit().expect("commit");
        summary.map(|summary| (summary.text, summary.window_start, summary.window_end))
    }

    fn expected_inherited_summary() -> Option<(String, u64, u64)> {
        Some((
            INHERITED_SUMMARY.0.to_owned(),
            INHERITED_SUMMARY.1,
            INHERITED_SUMMARY.2,
        ))
    }

    #[test]
    fn deleting_a_parent_branch_keeps_the_summary_its_child_inherited() {
        let mut scenario = inherited_scenario();
        assert_eq!(
            forked_summary(&mut scenario, "inherit-before", 400),
            expected_inherited_summary()
        );
        assert_eq!(copied_summary(&scenario), expected_inherited_summary());
        let root = scenario.root;
        select(&mut scenario.fixture, root, "inherit-reselect-root", 410);
        delete_inherited_parent(&mut scenario);
        assert_eq!(
            forked_summary(&mut scenario, "inherit-after", 430),
            expected_inherited_summary()
        );
        assert_eq!(copied_summary(&scenario), expected_inherited_summary());
        let child = scenario.child;
        let at = scenario.parent_assistant;
        let orphan = fork_at(&mut scenario.fixture, child, at, "inherit-orphan", 440);
        assert_eq!(
            summary_view(
                &scenario.fixture.database,
                scenario.fixture.conversation_id,
                orphan
            ),
            expected_inherited_summary()
        );
        let parent_of_orphan: String = scenario
            .fixture
            .database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT parent_branch_id FROM conversation_branches WHERE id = ?1",
                [orphan.to_string()],
                |row| row.get(0),
            )
            .expect("orphan parent");
        assert_eq!(parent_of_orphan, scenario.parent.to_string());
    }

    #[test]
    fn a_restored_backup_keeps_the_summary_inherited_from_a_deleted_branch() {
        let mut scenario = inherited_scenario();
        let root = scenario.root;
        delete_inherited_parent(&mut scenario);
        let (graph, restored) = crate::backup::restore_writer::tests::backup_round_trip(
            scenario.fixture.database.as_ref(),
            |_| {},
        );
        assert!(!graph.dynamic_memory.runs.is_empty());
        assert!(
            graph
                .memory
                .spaces
                .iter()
                .any(|space| space.inherited_summary.is_some())
        );
        let tampered = |edit: &dyn Fn(&mut lettuce_memory::MemorySummary)| {
            let mut broken = graph.clone();
            let summary = broken
                .memory
                .spaces
                .iter_mut()
                .find_map(|space| space.inherited_summary.as_mut())
                .expect("inherited summary");
            edit(summary);
            lettuce_transfer::canonicalize_and_validate(&mut broken)
        };
        let mut on_root = graph.clone();
        let moved = on_root
            .memory
            .spaces
            .iter_mut()
            .find_map(|space| space.inherited_summary.take())
            .expect("inherited summary");
        let root_space = on_root
            .memory
            .spaces
            .iter_mut()
            .find(|space| space.branch_id == Some(root))
            .expect("root space");
        root_space.inherited_summary = Some(lettuce_memory::MemorySummary {
            origin: lettuce_memory::MemoryOrigin::Model,
            space_id: root_space.snapshot.id,
            branch_id: root,
            ..moved
        });
        assert!(lettuce_transfer::canonicalize_and_validate(&mut on_root).is_err());
        assert!(tampered(&|_| {}).is_ok());
        assert!(tampered(&|summary| summary.branch_id = ConversationBranchId::new()).is_err());
        assert!(
            tampered(&|summary| summary.space_id = lettuce_types::MemorySpaceId::new()).is_err()
        );
        assert!(tampered(&|summary| summary.source_message_ids = vec![MessageId::new()]).is_err());
        let mut restored_scenario = InheritedScenario {
            fixture: Fixture {
                database: std::rc::Rc::new(restored),
                conversation_id: scenario.fixture.conversation_id,
                branch_id: scenario.fixture.branch_id,
                user_participant: scenario.fixture.user_participant,
                characters: scenario.fixture.characters.clone(),
                revision: scenario.fixture.revision,
            },
            ..scenario
        };
        restored_scenario.fixture.revision = conversation_revision(&restored_scenario.fixture);
        assert_eq!(
            forked_summary(&mut restored_scenario, "restored-fork", 500),
            expected_inherited_summary()
        );
        assert_eq!(
            copied_summary(&restored_scenario),
            expected_inherited_summary()
        );
    }

    #[test]
    fn a_synced_inherited_summary_for_a_root_branch_is_rejected() {
        let mut scenario = inherited_scenario();
        delete_inherited_parent(&mut scenario);
        let conversation_id = scenario.fixture.conversation_id;
        let mut connection = scenario.fixture.database.connection().expect("connection");
        let transaction = connection.transaction().expect("transaction");
        let child_owner = format!("conversation:{conversation_id}:branch:{}", scenario.child);
        let root_owner = format!("conversation:{conversation_id}:branch:{}", scenario.root);
        let inherited = crate::sync::memory_sync_adapter::sync_load_inherited_summary(
            &transaction,
            &child_owner,
        )
        .expect("load")
        .expect("child inherited summary");
        let result = crate::sync::memory_sync_adapter::sync_replace_inherited_summary(
            &transaction,
            &root_owner,
            &lettuce_memory::MemorySummary {
                branch_id: scenario.root,
                ..inherited
            },
        );
        assert!(matches!(
            result,
            Err(lettuce_memory::MemoryRepositoryError::Invalid(_))
        ));
        let stored: i64 = transaction
            .query_row(
                "SELECT count(*) FROM memory_inherited_summaries WHERE branch_id = ?1",
                [scenario.root.to_string()],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(stored, 0);
    }

    #[test]
    fn a_stray_inherited_summary_on_a_root_branch_never_reaches_its_forks() {
        use lettuce_memory::MemoryRepository;
        let mut scenario = inherited_scenario();
        let (conversation_id, root) = (scenario.fixture.conversation_id, scenario.root);
        let root_space = scenario
            .fixture
            .database
            .get_for_branch(conversation_id, root)
            .expect("memory")
            .expect("root space")
            .id;
        {
            let mut connection = scenario.fixture.database.connection().expect("connection");
            let transaction = connection.transaction().expect("transaction");
            crate::memory::memory_branch_adapter::store_materialised_summary_in(
                &transaction,
                conversation_id,
                root,
                root_space,
                &lettuce_memory::MemorySummary {
                    origin: lettuce_memory::MemoryOrigin::Model,
                    space_id: root_space,
                    branch_id: root,
                    text: "Injected".into(),
                    token_count: Some(1),
                    window_start: 0,
                    window_end: 1,
                    source_message_ids: vec![scenario.parent_user],
                    updated_at: TimestampMillis::new(1),
                },
            )
            .expect("stray row");
            transaction.commit().expect("commit");
        }
        let at = scenario.root_last;
        let fork = fork_at(&mut scenario.fixture, root, at, "stray-root-fork", 450);
        assert_eq!(
            summary_view(&scenario.fixture.database, conversation_id, fork),
            None
        );
    }

    #[test]
    fn a_synced_peer_keeps_the_summary_inherited_from_a_deleted_branch() {
        let mut scenario = inherited_scenario();
        delete_inherited_parent(&mut scenario);
        let peer = Database::open_in_memory().expect("peer");
        sync_all(scenario.fixture.database.as_ref(), &peer, 500);
        let mut peer_scenario = InheritedScenario {
            fixture: Fixture {
                database: std::rc::Rc::new(peer),
                conversation_id: scenario.fixture.conversation_id,
                branch_id: scenario.fixture.branch_id,
                user_participant: scenario.fixture.user_participant,
                characters: scenario.fixture.characters.clone(),
                revision: scenario.fixture.revision,
            },
            ..scenario
        };
        peer_scenario.fixture.revision = conversation_revision(&peer_scenario.fixture);
        assert_eq!(
            forked_summary(&mut peer_scenario, "peer-fork", 600),
            expected_inherited_summary()
        );
        assert_eq!(copied_summary(&peer_scenario), expected_inherited_summary());
    }

    #[test]
    fn a_send_on_a_headless_fork_keeps_the_inherited_ancestry() {
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "fork-send");
        let forked = fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: fixture.branch_id,
                    at_message_id: Some(messages[1]),
                    expected_revision: fixture.revision,
                    operation: token("fork-send-point", "cd"),
                },
                TimestampMillis::new(200),
            )
            .expect("fork");
        fixture.branch_id = forked.value.branch.id;
        fixture.revision = conversation_revision(&fixture);
        assert_eq!(forked.value.branch.head_message_id, None);

        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "fork-send-user", "cd", text("on the fork")),
                TimestampMillis::new(201),
            )
            .expect("send on the fork");
        let GenerationInput::UserMessage { message_id } = send.value.turn.input else {
            panic!("expected a user message");
        };
        let user = load_message_for_test(&fixture, message_id);
        assert_eq!(
            user.parent_message_id,
            Some(messages[1]),
            "the first message on a fork hangs off the fork point"
        );
        let (assistant, _) = settle_succeeded(&fixture, &send.value.turn, 202);
        fixture.revision = conversation_revision(&fixture);

        let timeline = ConversationReader::timeline_page(
            fixture.database.as_ref(),
            fixture.conversation_id,
            fixture.branch_id,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(20),
            },
        )
        .expect("forked timeline");
        let rendered: Vec<MessageId> = timeline.items.iter().map(|item| item.message.id).collect();
        assert_eq!(
            rendered,
            vec![assistant, message_id, messages[1], messages[0]],
            "the inherited ancestry survives the first send"
        );
        for pair in timeline.items.windows(2) {
            assert_eq!(
                pair[0].message.parent_message_id,
                Some(pair[1].message.id),
                "the parent chain is unbroken"
            );
        }
    }

    #[test]
    fn deleting_messages_caps_the_memory_progress_taken_over_from_elsewhere() {
        for (stored, expected) in [(4_i64, 2_i64), (1, 1)] {
            let mut fixture = direct_fixture();
            let messages = conversation_with_two_exchanges(&mut fixture, "cursor-cap");
            let conversation = fixture.conversation_id.to_string();
            let branch = fixture.branch_id.to_string();
            let visible: i64 = scalar(
                &fixture.database,
                "SELECT count(*) FROM conversation_messages WHERE conversation_id = ?1 AND role IN ('user','assistant') AND visibility = 'visible'",
                &conversation,
            );
            assert_eq!(visible, 4);
            fixture
                .database
                .connection()
                .expect("connection")
                .execute(
                    "INSERT INTO memory_synced_cursors (conversation_id, branch_id, window_end) VALUES (?1, ?2, ?3)",
                    params![conversation, branch, stored],
                )
                .expect("synced cursor");
            let deleted = fixture
                .database
                .tombstone_message(
                    &TombstoneMessage {
                        conversation_id: fixture.conversation_id,
                        message_id: messages[2],
                        expected_revision: fixture.revision,
                        operation: token("cursor-cap-delete", "cd"),
                        descendants: DescendantPolicy::Tombstone,
                    },
                    TimestampMillis::new(300),
                )
                .expect("delete from the third message on");
            assert_eq!(deleted.value.descendant_count, 1);
            let window_end: i64 = scalar(
                &fixture.database,
                "SELECT window_end FROM memory_synced_cursors WHERE branch_id = ?1",
                &branch,
            );
            assert_eq!(window_end, expected, "cursor stored as {stored}");
        }
    }

    #[test]
    fn tombstone_policies_preserve_cascade_and_fork() {
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "tomb-preserve");
        let preserved = fixture
            .database
            .tombstone_message(
                &TombstoneMessage {
                    conversation_id: fixture.conversation_id,
                    message_id: messages[3],
                    expected_revision: fixture.revision,
                    operation: token("tombstone-preserve", "cd"),
                    descendants: DescendantPolicy::Preserve,
                },
                TimestampMillis::new(200),
            )
            .expect("preserve");
        assert_eq!(preserved.value.descendant_count, 0);
        assert_eq!(
            preserved.value.message.visibility,
            MessageVisibility::Tombstoned
        );
        assert_eq!(preserved.value.forked_branch, None);
        assert!(matches!(
            preserved.outbox[0].event,
            ConversationOutboxEvent::MessageTombstoned { .. }
        ));
        outbox_reads_back(&fixture, &preserved.outbox);
        fixture.revision = conversation_revision(&fixture);
        assert_eq!(
            fixture.database.tombstone_message(
                &TombstoneMessage {
                    conversation_id: fixture.conversation_id,
                    message_id: messages[3],
                    expected_revision: fixture.revision,
                    operation: token("tombstone-again", "cd"),
                    descendants: DescendantPolicy::Preserve,
                },
                TimestampMillis::new(201),
            ),
            Err(ConversationRepositoryError::Conflict)
        );

        let mut cascade = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut cascade, "tomb-cascade");
        let tombstoned = cascade
            .database
            .tombstone_message(
                &TombstoneMessage {
                    conversation_id: cascade.conversation_id,
                    message_id: messages[2],
                    expected_revision: cascade.revision,
                    operation: token("tombstone-cascade", "cd"),
                    descendants: DescendantPolicy::Tombstone,
                },
                TimestampMillis::new(200),
            )
            .expect("cascade");
        assert_eq!(tombstoned.value.descendant_count, 1);
        let ConversationOutboxEvent::MessageTombstoned {
            affected_message_ids,
            ..
        } = &tombstoned.outbox[0].event
        else {
            panic!("expected a tombstone event");
        };
        assert_eq!(affected_message_ids, &vec![messages[3]]);
        let hidden: i64 = scalar(
            &cascade.database,
            "SELECT count(*) FROM conversation_messages WHERE conversation_id = ?1 AND visibility = 'tombstoned'",
            &cascade.conversation_id.to_string(),
        );
        assert_eq!(hidden, 2);

        let mut partial = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut partial, "tomb-partial");
        partial
            .database
            .tombstone_message(
                &TombstoneMessage {
                    conversation_id: partial.conversation_id,
                    message_id: messages[3],
                    expected_revision: partial.revision,
                    operation: token("tombstone-leaf", "cd"),
                    descendants: DescendantPolicy::Preserve,
                },
                TimestampMillis::new(200),
            )
            .expect("leaf");
        partial.revision = conversation_revision(&partial);
        let ancestor = partial
            .database
            .tombstone_message(
                &TombstoneMessage {
                    conversation_id: partial.conversation_id,
                    message_id: messages[2],
                    expected_revision: partial.revision,
                    operation: token("tombstone-ancestor", "cd"),
                    descendants: DescendantPolicy::Tombstone,
                },
                TimestampMillis::new(201),
            )
            .expect("ancestor");
        assert_eq!(
            ancestor.value.descendant_count, 0,
            "an already tombstoned descendant is not retired twice"
        );

        let mut forked = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut forked, "tomb-fork");
        assert_eq!(
            forked.database.tombstone_message(
                &TombstoneMessage {
                    conversation_id: forked.conversation_id,
                    message_id: messages[0],
                    expected_revision: forked.revision,
                    operation: token("tombstone-root-fork", "cd"),
                    descendants: DescendantPolicy::Fork,
                },
                TimestampMillis::new(200),
            ),
            Err(ConversationRepositoryError::Conflict),
            "a root message has no parent to fork from"
        );
        let result = forked
            .database
            .tombstone_message(
                &TombstoneMessage {
                    conversation_id: forked.conversation_id,
                    message_id: messages[1],
                    expected_revision: forked.revision,
                    operation: token("tombstone-fork", "cd"),
                    descendants: DescendantPolicy::Fork,
                },
                TimestampMillis::new(201),
            )
            .expect("fork tombstone");
        let branch = result.value.forked_branch.clone().expect("forked branch");
        assert_eq!(branch.fork_message_id, Some(messages[0]));
        assert_eq!(branch.parent_branch_id, Some(forked.branch_id));
        assert_eq!(result.value.conversation.active_branch_id, branch.id);
        assert_eq!(result.value.descendant_count, 0);
        assert_eq!(result.outbox.len(), 2);
        assert!(matches!(
            result.outbox[1].event,
            ConversationOutboxEvent::BranchForked { .. }
        ));
        forked.revision = conversation_revision(&forked);

        let replay = forked
            .database
            .tombstone_message(
                &TombstoneMessage {
                    conversation_id: forked.conversation_id,
                    message_id: messages[1],
                    expected_revision: Revision::new(99),
                    operation: token("tombstone-fork", "cd"),
                    descendants: DescendantPolicy::Fork,
                },
                TimestampMillis::new(202),
            )
            .expect("replay");
        assert_eq!(replay.outbox, result.outbox);
        assert_eq!(
            replay.value.forked_branch.map(|branch| branch.id),
            Some(branch.id)
        );
    }

    #[test]
    fn a_tombstoned_message_takes_no_further_content_changes() {
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "tomb-guard");
        fixture
            .database
            .tombstone_message(
                &TombstoneMessage {
                    conversation_id: fixture.conversation_id,
                    message_id: messages[3],
                    expected_revision: fixture.revision,
                    operation: token("tombstone-guard", "cd"),
                    descendants: DescendantPolicy::Preserve,
                },
                TimestampMillis::new(200),
            )
            .expect("tombstone");
        fixture.revision = conversation_revision(&fixture);
        let draft = |scene_edited: bool| lettuce_conversations::MessageEditDraft {
            parts: text("edited"),
            visibility: MessageVisibility::Visible,
            pinned: false,
            scene_edited,
        };
        assert_eq!(
            fixture.database.edit_message(
                &EditMessage {
                    conversation_id: fixture.conversation_id,
                    message_id: messages[3],
                    expected_revision: fixture.revision,
                    operation: token("edit-tombstoned", "cd"),
                    draft: draft(false),
                },
                TimestampMillis::new(201),
            ),
            Err(ConversationRepositoryError::Conflict)
        );
        assert_eq!(
            fixture.database.update_message_flags(
                &UpdateMessageFlags {
                    conversation_id: fixture.conversation_id,
                    message_id: messages[3],
                    expected_revision: fixture.revision,
                    operation: token("flags-tombstoned", "cd"),
                    pinned: Some(true),
                    visibility: None,
                },
                TimestampMillis::new(202),
            ),
            Err(ConversationRepositoryError::Conflict)
        );
        assert_eq!(
            fixture.database.edit_message(
                &EditMessage {
                    conversation_id: fixture.conversation_id,
                    message_id: messages[2],
                    expected_revision: fixture.revision,
                    operation: token("edit-scene-flag", "cd"),
                    draft: draft(true),
                },
                TimestampMillis::new(203),
            ),
            Err(invalid("message_edit.scene_edited")),
            "scene editing belongs to scene messages"
        );
    }

    fn load_message_for_test(fixture: &Fixture, message_id: MessageId) -> Message {
        let mut connection = fixture.database.connection().expect("connection");
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
            .expect("transaction");
        let message =
            load_message(&transaction, fixture.conversation_id, message_id).expect("message");
        transaction.commit().expect("commit");
        message
    }

    fn active_candidate(fixture: &Fixture, message_id: MessageId) -> MessageCandidateId {
        let value: String = scalar(
            &fixture.database,
            "SELECT active_candidate_id FROM conversation_messages WHERE id = ?1",
            &message_id.to_string(),
        );
        value.parse().expect("candidate id")
    }

    fn media_state(fixture: &Fixture, candidate_id: MessageCandidateId) -> String {
        scalar(
            &fixture.database,
            "SELECT state FROM candidate_media_refs WHERE candidate_id = ?1",
            &candidate_id.to_string(),
        )
    }

    #[test]
    fn a_tombstoned_message_refuses_a_candidate_choice() {
        let mut fixture = direct_fixture();
        let asset_id = stage_media_asset(&fixture.database, "44");
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-tomb-choose", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let revision = drive(
            &fixture,
            send.value.turn.id,
            send.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-tomb-choose",
            21,
        );
        let finalized = fixture
            .database
            .finalize_generation(
                send.value.turn.id,
                send.value.attempt.id,
                conversation_revision(&fixture),
                revision,
                &token("finalize-tomb-choose", "cd"),
                finalization_draft(
                    vec![MessagePart::MediaAsset {
                        asset_id,
                        role: lettuce_conversations::MediaAssetRole::Inline,
                    }],
                    0,
                ),
                UsageEventId::new(),
                TimestampMillis::new(30),
            )
            .expect("finalize");
        let message_id = finalized.value.assistant_message.id;
        let candidate_id = finalized.value.candidate.id;
        assert_eq!(media_state(&fixture, candidate_id), "active");
        fixture.revision = conversation_revision(&fixture);

        fixture
            .database
            .tombstone_message(
                &TombstoneMessage {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    expected_revision: fixture.revision,
                    operation: token("tombstone-before-choose", "cd"),
                    descendants: DescendantPolicy::Preserve,
                },
                TimestampMillis::new(31),
            )
            .expect("tombstone");
        assert_eq!(media_state(&fixture, candidate_id), "historical");
        fixture.revision = conversation_revision(&fixture);

        assert_eq!(
            fixture.database.choose_candidate(
                &ChooseCandidate {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    candidate_id,
                    expected_revision: fixture.revision,
                    operation: token("choose-tombstoned", "cd"),
                },
                TimestampMillis::new(32),
            ),
            Err(ConversationRepositoryError::Conflict)
        );
        assert_eq!(
            media_state(&fixture, candidate_id),
            "historical",
            "a refused choice reinstates nothing"
        );
        assert_eq!(conversation_revision(&fixture), fixture.revision);
    }

    #[test]
    fn a_live_turn_blocks_content_and_branch_admission() {
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "live-guard");
        let candidate_id = active_candidate(&fixture, messages[3]);
        let turn_id = chosen_turn(&fixture, candidate_id);
        let regenerate = fixture
            .database
            .begin_regenerate(
                &RegenerateCandidate {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    message_id: messages[3],
                    turn_id,
                    expected_revision: fixture.revision,
                    expected_turn_revision: turn_revision(&fixture, turn_id),
                    operation: token("live-guard-regen", "cd"),
                    active_candidate_id: candidate_id,
                    guidance: None,
                    model_override: None,
                    forced_speaker: None,
                    swap_roles: false,
                },
                TimestampMillis::new(200),
            )
            .expect("regenerate");
        fixture.revision = conversation_revision(&fixture);

        assert_eq!(
            fixture.database.tombstone_message(
                &TombstoneMessage {
                    conversation_id: fixture.conversation_id,
                    message_id: messages[0],
                    expected_revision: fixture.revision,
                    operation: token("live-guard-tombstone", "cd"),
                    descendants: DescendantPolicy::Tombstone,
                },
                TimestampMillis::new(201),
            ),
            Err(ConversationRepositoryError::Conflict),
            "a descendant is still being regenerated"
        );
        assert_eq!(
            fixture.database.fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: fixture.branch_id,
                    at_message_id: None,
                    expected_revision: fixture.revision,
                    operation: token("live-guard-fork", "cd"),
                },
                TimestampMillis::new(202),
            ),
            Err(ConversationRepositoryError::Conflict)
        );
        assert_eq!(
            fixture.database.select_branch(
                &SelectBranch {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    expected_revision: fixture.revision,
                    operation: token("live-guard-select", "cd"),
                },
                TimestampMillis::new(203),
            ),
            Err(ConversationRepositoryError::Conflict)
        );

        settle_failed(&fixture, &regenerate.value.turn, 210);
        fixture.revision = conversation_revision(&fixture);
        let forked = fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: fixture.branch_id,
                    at_message_id: None,
                    expected_revision: fixture.revision,
                    operation: token("live-guard-fork-after", "cd"),
                },
                TimestampMillis::new(220),
            )
            .expect("a settled conversation forks");
        fixture.branch_id = forked.value.branch.id;
        fixture.revision = conversation_revision(&fixture);

        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "live-guard-send", "cd", text("pending")),
                TimestampMillis::new(230),
            )
            .expect("send");
        let GenerationInput::UserMessage { message_id } = send.value.turn.input else {
            panic!("expected a user message");
        };
        fixture.revision = conversation_revision(&fixture);
        assert_eq!(
            fixture.database.tombstone_message(
                &TombstoneMessage {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    expected_revision: fixture.revision,
                    operation: token("live-guard-tombstone-input", "cd"),
                    descendants: DescendantPolicy::Preserve,
                },
                TimestampMillis::new(231),
            ),
            Err(ConversationRepositoryError::Conflict),
            "the live turn reads this user message"
        );
        assert_eq!(
            fixture.database.edit_message(
                &EditMessage {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    expected_revision: fixture.revision,
                    operation: token("live-guard-edit-input", "cd"),
                    draft: lettuce_conversations::MessageEditDraft {
                        parts: text("rewritten"),
                        visibility: MessageVisibility::Visible,
                        pinned: false,
                        scene_edited: false,
                    },
                },
                TimestampMillis::new(232),
            ),
            Err(ConversationRepositoryError::Conflict)
        );
    }

    #[test]
    fn a_replayed_choice_reports_the_current_render_source() {
        let mut fixture = direct_fixture();
        let (message_id, first, second) = two_candidates(&mut fixture, "choose-replay");
        let choice = |candidate_id, key: &str, revision| ChooseCandidate {
            conversation_id: fixture.conversation_id,
            message_id,
            candidate_id,
            expected_revision: revision,
            operation: token(key, "cd"),
        };
        let earlier = fixture
            .database
            .choose_candidate(
                &choice(first, "choose-earlier", fixture.revision),
                TimestampMillis::new(100),
            )
            .expect("choose the first candidate");
        fixture.revision = conversation_revision(&fixture);
        fixture
            .database
            .choose_candidate(
                &choice(second, "choose-later", fixture.revision),
                TimestampMillis::new(101),
            )
            .expect("choose the second candidate");
        fixture.revision = conversation_revision(&fixture);

        let replay = fixture
            .database
            .choose_candidate(
                &choice(first, "choose-earlier", Revision::new(99)),
                TimestampMillis::new(102),
            )
            .expect("the earlier choice still replays");
        assert_eq!(replay.operation, earlier.operation);
        assert_eq!(replay.outbox, earlier.outbox);
        assert_eq!(
            replay.value.active_render_source,
            lettuce_conversations::MessageRenderSource::Candidate(second),
            "a replay reports current state"
        );
    }

    #[test]
    fn archive_and_restore_follow_the_lifecycle_transitions() {
        let mut fixture = direct_fixture();
        let archived = fixture
            .database
            .archive(
                &ArchiveConversation {
                    conversation_id: fixture.conversation_id,
                    expected_revision: fixture.revision,
                    operation: token("archive-one", "cd"),
                },
                TimestampMillis::new(20),
            )
            .expect("archive");
        assert_eq!(archived.value.lifecycle, ConversationLifecycle::Archived);
        assert!(matches!(
            archived.outbox[0].event,
            ConversationOutboxEvent::ConversationLifecycleChanged {
                lifecycle: ConversationLifecycle::Archived,
                ..
            }
        ));
        fixture.revision = conversation_revision(&fixture);

        assert_eq!(
            fixture.database.archive(
                &ArchiveConversation {
                    conversation_id: fixture.conversation_id,
                    expected_revision: fixture.revision,
                    operation: token("archive-two", "cd"),
                },
                TimestampMillis::new(22),
            ),
            Err(ConversationRepositoryError::Conflict)
        );

        let restored = fixture
            .database
            .restore(
                &RestoreConversation {
                    conversation_id: fixture.conversation_id,
                    expected_revision: fixture.revision,
                    operation: token("restore-one", "cd"),
                },
                TimestampMillis::new(23),
            )
            .expect("restore");
        assert_eq!(restored.value.lifecycle, ConversationLifecycle::Active);
        fixture.revision = conversation_revision(&fixture);
        assert_eq!(
            fixture.database.restore(
                &RestoreConversation {
                    conversation_id: fixture.conversation_id,
                    expected_revision: fixture.revision,
                    operation: token("restore-two", "cd"),
                },
                TimestampMillis::new(24),
            ),
            Err(ConversationRepositoryError::Conflict)
        );
        fixture
            .database
            .begin_send(
                &send_command(&fixture, "send-restored", "cd", text("hello")),
                TimestampMillis::new(25),
            )
            .expect("the restored conversation accepts work again");

        let replay = fixture.database.archive(
            &ArchiveConversation {
                conversation_id: fixture.conversation_id,
                expected_revision: Revision::new(99),
                operation: token("archive-one", "cd"),
            },
            TimestampMillis::new(26),
        );
        assert_eq!(
            replay,
            Err(ConversationRepositoryError::Conflict),
            "the archive replay no longer describes an archived conversation"
        );
    }

    #[test]
    fn rename_updates_revision_and_replays_historical_title() {
        let mut fixture = direct_fixture();
        let first_command = RenameConversation {
            conversation_id: fixture.conversation_id,
            expected_revision: fixture.revision,
            operation: token("rename-first", "cd"),
            title: "First title".into(),
        };
        let first = fixture
            .database
            .rename(&first_command, TimestampMillis::new(20))
            .expect("rename");
        assert_eq!(first.value.title, "First title");
        assert_eq!(first.value.revision, Revision::new(2));
        assert!(matches!(
            first.outbox.as_slice(),
            [ConversationOutboxRecord {
                event: ConversationOutboxEvent::TitleChanged { title, .. },
                ..
            }] if title == "First title"
        ));
        outbox_reads_back(&fixture, &first.outbox);
        fixture.revision = conversation_revision(&fixture);

        let replay = fixture
            .database
            .rename(
                &RenameConversation {
                    expected_revision: Revision::new(99),
                    ..first_command.clone()
                },
                TimestampMillis::new(21),
            )
            .expect("replay");
        assert_eq!(replay.operation, first.operation);
        assert_eq!(replay.outbox, first.outbox);
        assert_eq!(replay.value.title, "First title");

        let second = fixture
            .database
            .rename(
                &RenameConversation {
                    conversation_id: fixture.conversation_id,
                    expected_revision: fixture.revision,
                    operation: token("rename-second", "cd"),
                    title: "Second title".into(),
                },
                TimestampMillis::new(22),
            )
            .expect("second rename");
        assert_eq!(second.value.title, "Second title");
        fixture.revision = conversation_revision(&fixture);
        let replay_after_later_rename = fixture
            .database
            .rename(
                &RenameConversation {
                    expected_revision: Revision::new(1),
                    ..first_command
                },
                TimestampMillis::new(23),
            )
            .expect("historical replay");
        assert_eq!(replay_after_later_rename.outbox, first.outbox);
        assert_eq!(replay_after_later_rename.value.title, "Second title");
        outbox_reads_back(&fixture, &first.outbox);

        assert_eq!(
            fixture.database.rename(
                &RenameConversation {
                    conversation_id: fixture.conversation_id,
                    expected_revision: Revision::INITIAL,
                    operation: token("rename-stale", "cd"),
                    title: "Stale title".into(),
                },
                TimestampMillis::new(24),
            ),
            Err(ConversationRepositoryError::StaleRevision {
                expected: Revision::INITIAL,
                actual: fixture.revision,
            })
        );

        let archived = fixture
            .database
            .archive(
                &ArchiveConversation {
                    conversation_id: fixture.conversation_id,
                    expected_revision: fixture.revision,
                    operation: token("rename-archive", "cd"),
                },
                TimestampMillis::new(25),
            )
            .expect("archive");
        let renamed_archived = fixture
            .database
            .rename(
                &RenameConversation {
                    conversation_id: fixture.conversation_id,
                    expected_revision: archived.value.revision,
                    operation: token("rename-archived", "cd"),
                    title: "Archived title".into(),
                },
                TimestampMillis::new(26),
            )
            .expect("an archived conversation can be renamed");
        assert_eq!(
            renamed_archived.value.lifecycle,
            ConversationLifecycle::Archived
        );
    }

    #[test]
    fn group_rename_uses_the_same_conversation_mutation_path() {
        let fixture = group_fixture();
        let renamed = fixture
            .database
            .rename(
                &RenameConversation {
                    conversation_id: fixture.conversation_id,
                    expected_revision: fixture.revision,
                    operation: token("group-rename", "cd"),
                    title: "Group renamed".into(),
                },
                TimestampMillis::new(20),
            )
            .expect("group rename");
        assert_eq!(renamed.value.title, "Group renamed");
        assert!(matches!(
            renamed.outbox[0].event,
            ConversationOutboxEvent::TitleChanged { ref title, .. } if title == "Group renamed"
        ));
        outbox_reads_back(&fixture, &renamed.outbox);
    }

    #[test]
    fn participant_policy_accepts_a_newly_staged_model() {
        let mut fixture = group_fixture();
        let participant_id = fixture.characters[1];
        let muted = fixture
            .database
            .update_participant_policy(
                &UpdateParticipantPolicy {
                    conversation_id: fixture.conversation_id,
                    participant_id,
                    expected_revision: fixture.revision,
                    operation: token("policy-mute", "cd"),
                    enabled: None,
                    muted: Some(true),
                    model_override: None,
                    materialize: Vec::new(),
                    overrides: Default::default(),
                },
                TimestampMillis::new(20),
            )
            .expect("mute");
        let participant = |conversation: &lettuce_conversations::Conversation| {
            conversation
                .participants
                .iter()
                .find(|participant| participant.id == participant_id)
                .expect("participant")
                .clone()
        };
        assert!(participant(&muted.value).muted);
        assert!(participant(&muted.value).enabled);
        assert!(matches!(
            muted.outbox[0].event,
            ConversationOutboxEvent::ParticipantPolicyChanged { .. }
        ));
        fixture.revision = conversation_revision(&fixture);

        let model = staged_model(fixture.database.as_ref());
        let updated = fixture
            .database
            .update_participant_policy(
                &UpdateParticipantPolicy {
                    conversation_id: fixture.conversation_id,
                    participant_id,
                    expected_revision: fixture.revision,
                    operation: token("policy-model", "cd"),
                    enabled: Some(false),
                    muted: None,
                    model_override: Some(SnapshotSelection::Explicit(model.clone())),
                    materialize: Vec::new(),
                    overrides: Default::default(),
                },
                TimestampMillis::new(21),
            )
            .expect("model override");
        assert!(!participant(&updated.value).enabled);
        assert!(participant(&updated.value).muted);
        assert_eq!(
            participant(&updated.value).model_selection,
            SnapshotSelection::Explicit(model.clone())
        );
        let attached: i64 = fixture
            .database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT count(*) FROM conversation_snapshot_refs WHERE conversation_id = ?1 AND artifact_id = ?2",
                params![
                    fixture.conversation_id.to_string(),
                    model.snapshot_ref.artifact_id.to_string()
                ],
                |row| row.get(0),
            )
            .expect("snapshot ref");
        assert_eq!(
            attached, 1,
            "a post-launch model override joins the snapshot refs"
        );
        ConversationReader::get(fixture.database.as_ref(), fixture.conversation_id)
            .expect("a policy model outside the launch set still hydrates");
        fixture.revision = conversation_revision(&fixture);

        assert!(matches!(
            fixture.database.update_participant_policy(
                &UpdateParticipantPolicy {
                    conversation_id: fixture.conversation_id,
                    participant_id,
                    expected_revision: fixture.revision,
                    operation: token("policy-unstaged", "cd"),
                    enabled: None,
                    muted: Some(false),
                    model_override: Some(SnapshotSelection::Explicit(model_snapshot())),
                    materialize: Vec::new(),
                    overrides: Default::default(),
                },
                TimestampMillis::new(22),
            ),
            Err(ConversationRepositoryError::ArtifactReference(_))
        ));
        assert!(matches!(
            fixture.database.update_participant_policy(
                &UpdateParticipantPolicy {
                    conversation_id: fixture.conversation_id,
                    participant_id: fixture.user_participant,
                    expected_revision: fixture.revision,
                    operation: token("policy-user", "cd"),
                    enabled: Some(false),
                    muted: None,
                    model_override: None,
                    materialize: Vec::new(),
                    overrides: Default::default(),
                },
                TimestampMillis::new(23),
            ),
            Err(ConversationRepositoryError::Invalid(_))
        ));
    }

    #[test]
    fn settings_are_created_once_then_compare_and_swapped() {
        let fixture = direct_fixture();
        let patch = |author_note: PatchValue<String>, model: PatchValue<ModelSelectionSnapshot>| {
            CurrentConversationSettingsPatch {
                author_note,
                memory: PatchValue::Keep,
                model_override: model,
                voice: PatchValue::Keep,
                prompt: PatchValue::Keep,
                lorebooks: PatchValue::Keep,
                persona: PatchValue::Keep,
                scene: PatchValue::Keep,
                speaker_selection: PatchValue::Keep,
                companion_clock: PatchValue::Keep,
                background: PatchValue::Keep,
                model_settings: PatchValue::Keep,
                disable_character_lorebooks: Default::default(),
                disable_character_notes: Default::default(),
                companion_mode: Default::default(),
                companion_pause: Default::default(),
                follow_group_members: false,
                follow_group_member_models: false,
            }
        };
        let prepared = |command: UpdateConversationSettings| {
            PreparedConversationSettingsUpdate::new(command, Vec::new()).expect("prepared settings")
        };
        let created = fixture
            .database
            .update_settings(
                prepared(UpdateConversationSettings {
                    conversation_id: fixture.conversation_id,
                    expected_settings_revision: None,
                    operation: token("settings-create", "cd"),
                    patch: patch(PatchValue::Set("be brief".into()), PatchValue::Keep),
                }),
                TimestampMillis::new(20),
            )
            .expect("create settings");
        let settings = created
            .value
            .current_settings
            .clone()
            .expect("settings materialized");
        assert_eq!(settings.revision, Revision::INITIAL);
        assert_eq!(settings.author_note.as_deref(), Some("be brief"));
        assert_eq!(
            settings.author_note_provenance,
            lettuce_conversations::SettingProvenance::CurrentOverride
        );
        assert_eq!(
            settings.model_provenance,
            lettuce_conversations::SettingProvenance::LaunchInherited
        );
        assert!(matches!(
            created.outbox[0].event,
            ConversationOutboxEvent::SettingsChanged { .. }
        ));
        outbox_reads_back(&fixture, &created.outbox);

        assert_eq!(
            fixture.database.update_settings(
                prepared(UpdateConversationSettings {
                    conversation_id: fixture.conversation_id,
                    expected_settings_revision: None,
                    operation: token("settings-create-again", "cd"),
                    patch: patch(PatchValue::Keep, PatchValue::Keep),
                }),
                TimestampMillis::new(21),
            ),
            Err(ConversationRepositoryError::Conflict)
        );
        assert_eq!(
            fixture.database.update_settings(
                prepared(UpdateConversationSettings {
                    conversation_id: fixture.conversation_id,
                    expected_settings_revision: Some(Revision::new(7)),
                    operation: token("settings-stale", "cd"),
                    patch: patch(PatchValue::Keep, PatchValue::Keep),
                }),
                TimestampMillis::new(22),
            ),
            Err(ConversationRepositoryError::StaleRevision {
                expected: Revision::new(7),
                actual: Revision::INITIAL,
            })
        );
        assert!(matches!(
            fixture.database.update_settings(
                prepared(UpdateConversationSettings {
                    conversation_id: fixture.conversation_id,
                    expected_settings_revision: Some(Revision::INITIAL),
                    operation: token("settings-unstaged-model", "cd"),
                    patch: patch(PatchValue::Keep, PatchValue::Set(model_snapshot())),
                }),
                TimestampMillis::new(23),
            ),
            Err(ConversationRepositoryError::ArtifactReference(_))
        ));

        let model = staged_model(fixture.database.as_ref());
        fixture
            .database
            .connection()
            .expect("database lock")
            .execute(
                "INSERT INTO conversation_snapshot_refs (conversation_id, artifact_id) VALUES (?1, ?2)",
                params![
                    fixture.conversation_id.to_string(),
                    model.snapshot_ref.artifact_id.to_string()
                ],
            )
            .expect("attach existing model artifact");
        let updated = fixture
            .database
            .update_settings(
                prepared(UpdateConversationSettings {
                    conversation_id: fixture.conversation_id,
                    expected_settings_revision: Some(Revision::INITIAL),
                    operation: token("settings-update", "cd"),
                    patch: patch(PatchValue::Clear, PatchValue::Set(model.clone())),
                }),
                TimestampMillis::new(24),
            )
            .expect("update settings");
        let settings = updated
            .value
            .current_settings
            .clone()
            .expect("settings present");
        assert_eq!(settings.revision, Revision::new(2));
        assert_eq!(settings.author_note, None);
        assert_eq!(
            settings.author_note_provenance,
            lettuce_conversations::SettingProvenance::Disabled
        );
        assert_eq!(settings.model_override, Some(model));
        ConversationReader::get(fixture.database.as_ref(), fixture.conversation_id)
            .expect("settings hydrate with a freshly staged model");

        let replay = fixture
            .database
            .update_settings(
                prepared(UpdateConversationSettings {
                    conversation_id: fixture.conversation_id,
                    expected_settings_revision: Some(Revision::INITIAL),
                    operation: token("settings-update", "cd"),
                    patch: patch(PatchValue::Clear, PatchValue::Keep),
                }),
                TimestampMillis::new(25),
            )
            .expect("replay");
        assert_eq!(replay.outbox, updated.outbox);
        assert_eq!(
            replay.value.current_settings.expect("settings").revision,
            Revision::new(2)
        );
    }

    #[test]
    fn companion_clock_settings_survive_reopen_and_reset_without_losing_other_settings() {
        use lettuce_conversations::{ConversationClockSettings, ConversationTimeOverride};
        let path = std::env::temp_dir().join(format!(
            "lettuce-companion-clock-{}.db",
            ConversationId::new()
        ));
        let fixture = direct_fixture_on(std::rc::Rc::new(Database::open(&path).expect("database")));
        let clock = ConversationClockSettings {
            time_awareness_enabled: true,
            time_override: ConversationTimeOverride::Ticking {
                anchor_at: TimestampMillis::new(100),
                set_at: TimestampMillis::new(20),
            },
        };
        let command = UpdateConversationSettings {
            conversation_id: fixture.conversation_id,
            expected_settings_revision: None,
            operation: token("clock-create", "cd"),
            patch: CurrentConversationSettingsPatch {
                companion_clock: PatchValue::Set(clock),
                companion_pause: PatchValue::Set(true),
                author_note: PatchValue::Set("Keep the harbor in view.".into()),
                ..Default::default()
            },
        };
        let prepare = |command| {
            PreparedConversationSettingsUpdate::new(command, Vec::new()).expect("prepare")
        };
        let saved = fixture
            .database
            .update_settings(prepare(command.clone()), TimestampMillis::new(20))
            .expect("save");
        let id = fixture.conversation_id;
        drop(fixture);
        let reopened = Database::open(&path).expect("reopen");
        let settings = ConversationReader::get(&reopened, id)
            .expect("read")
            .conversation
            .current_settings
            .expect("settings");
        assert_eq!(settings.companion_clock, Some(clock));
        assert!(settings.companion_pause);
        let replay = reopened
            .update_settings(prepare(command), TimestampMillis::new(30))
            .expect("replay");
        assert_eq!(replay.outbox, saved.outbox);
        let reset = reopened
            .update_settings(
                prepare(UpdateConversationSettings {
                    conversation_id: id,
                    expected_settings_revision: Some(settings.revision),
                    operation: token("clock-reset", "cd"),
                    patch: CurrentConversationSettingsPatch {
                        companion_clock: PatchValue::Clear,
                        ..Default::default()
                    },
                }),
                TimestampMillis::new(31),
            )
            .expect("reset");
        let settings = reset.value.current_settings.expect("settings");
        assert_eq!(settings.companion_clock, None);
        assert!(settings.companion_pause);
        assert_eq!(
            settings.author_note.as_deref(),
            Some("Keep the harbor in view.")
        );
        assert!(matches!(
            reopened.update_settings(
                prepare(UpdateConversationSettings {
                    conversation_id: id,
                    expected_settings_revision: Some(Revision::INITIAL),
                    operation: token("clock-stale", "cd"),
                    patch: CurrentConversationSettingsPatch {
                        companion_clock: PatchValue::Set(clock),
                        ..Default::default()
                    },
                }),
                TimestampMillis::new(32)
            ),
            Err(ConversationRepositoryError::StaleRevision { .. })
        ));
        drop(reopened);
        std::fs::remove_file(path).expect("remove test database");
    }

    #[test]
    fn messages_take_their_effective_time_from_the_stored_clock_in_any_direct_chat() {
        use lettuce_conversations::{ConversationClockSettings, ConversationTimeOverride};
        let mut fixture = direct_fixture();
        let settings = fixture
            .database
            .update_settings(
                PreparedConversationSettingsUpdate::new(
                    UpdateConversationSettings {
                        conversation_id: fixture.conversation_id,
                        expected_settings_revision: None,
                        operation: token("clock-frozen", "cd"),
                        patch: CurrentConversationSettingsPatch {
                            companion_clock: PatchValue::Set(ConversationClockSettings {
                                time_awareness_enabled: true,
                                time_override: ConversationTimeOverride::Frozen {
                                    anchor_at: TimestampMillis::new(5_000),
                                },
                            }),
                            ..Default::default()
                        },
                    },
                    Vec::new(),
                )
                .expect("prepare clock"),
                TimestampMillis::new(10),
            )
            .expect("save clock");
        assert!(settings.value.current_settings.is_some());
        let effective_time = |fixture: &Fixture, message_id: MessageId| -> i64 {
            fixture
                .database
                .connection()
                .expect("connection")
                .query_row(
                    "SELECT effective_time FROM conversation_messages WHERE conversation_id = ?1 AND id = ?2",
                    params![fixture.conversation_id.to_string(), message_id.to_string()],
                    |row| row.get(0),
                )
                .expect("effective time")
        };
        let turn = |fixture: &mut Fixture, key: &str, at: i64| {
            fixture.revision = conversation_revision(fixture);
            let send = fixture
                .database
                .begin_send(
                    &send_command(fixture, &format!("{key}-send"), "cd", text("hello")),
                    TimestampMillis::new(at),
                )
                .expect("send");
            let GenerationTarget::NewAssistant {
                message_id,
                parent_message_id: Some(user_message),
                ..
            } = send.value.turn.target
            else {
                panic!("expected a new assistant target");
            };
            let revision = drive(
                fixture,
                send.value.turn.id,
                send.value.attempt.id,
                &[
                    GenerationTurnStatus::Preparing,
                    GenerationTurnStatus::ContextPrepared,
                    GenerationTurnStatus::Running,
                ],
                &format!("{key}-drive"),
                at + 1,
            );
            let finalized = fixture
                .database
                .finalize_generation(
                    send.value.turn.id,
                    send.value.attempt.id,
                    conversation_revision(fixture),
                    revision,
                    &token(&format!("{key}-finalize"), "cd"),
                    finalization_draft(text("reply"), 0),
                    UsageEventId::new(),
                    TimestampMillis::new(at + 10),
                )
                .expect("finalize");
            let ConversationOutboxEvent::TurnFinalized {
                effective_time: event_time,
                ..
            } = finalized.outbox[0].event
            else {
                panic!("expected a finalized turn event");
            };
            assert_eq!(event_time.get(), at + 10);
            (user_message, message_id)
        };
        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "INSERT INTO characters (id,status,name,normalized_name,profile_json,provenance_json,defaults_json,interaction_mode,memory_policy,voice_autoplay,presentation_json,revision,created_at,updated_at) SELECT source_id,'active','Ada','ada','{}','{}','{}','roleplay','manual',0,'{}',1,1,1 FROM conversation_participants WHERE conversation_id = ?1 AND source_kind = 'character'",
                [fixture.conversation_id.to_string()],
            )
            .expect("roleplay character");
        let (user, assistant) = turn(&mut fixture, "roleplay", 20);
        assert_eq!(effective_time(&fixture, user), 5_000);
        assert_eq!(effective_time(&fixture, assistant), 5_000);
        let raw = fixture.database.connection().expect("connection");
        raw.execute(
            "INSERT INTO companion_session_states (conversation_id,character_id,persona_key,persona_id,initial_hash,created_at,updated_at) SELECT conversation_id,source_id,'__default__',NULL,zeroblob(32),1,1 FROM conversation_participants WHERE conversation_id = ?1 AND source_kind = 'character'",
            [fixture.conversation_id.to_string()],
        )
        .expect("session state");
        drop(raw);
        let (user, assistant) = turn(&mut fixture, "session-state", 30);
        assert_eq!(effective_time(&fixture, user), 5_000);
        assert_eq!(effective_time(&fixture, assistant), 5_000);
        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "DELETE FROM companion_session_states WHERE conversation_id = ?1",
                [fixture.conversation_id.to_string()],
            )
            .expect("remove session state");
        let updated = fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE characters SET interaction_mode = 'companion' WHERE id IN (SELECT source_id FROM conversation_participants WHERE conversation_id = ?1 AND source_kind = 'character')",
                [fixture.conversation_id.to_string()],
            )
            .expect("companion character");
        assert_eq!(updated, 1);
        let clock_json: Option<String> = scalar(
            &fixture.database,
            "SELECT companion_clock_json FROM conversation_settings WHERE conversation_id = ?1",
            &fixture.conversation_id.to_string(),
        );
        assert!(clock_json.is_some());
        let (user, assistant) = turn(&mut fixture, "companion", 40);
        assert_eq!(effective_time(&fixture, user), 5_000);
        assert_eq!(effective_time(&fixture, assistant), 5_000);
        let settings_revision =
            ConversationReader::get(fixture.database.as_ref(), fixture.conversation_id)
                .expect("aggregate")
                .conversation
                .current_settings
                .expect("settings")
                .revision;
        fixture
            .database
            .update_settings(
                PreparedConversationSettingsUpdate::new(
                    UpdateConversationSettings {
                        conversation_id: fixture.conversation_id,
                        expected_settings_revision: Some(settings_revision),
                        operation: token("clock-clear", "cd"),
                        patch: CurrentConversationSettingsPatch {
                            companion_clock: PatchValue::Clear,
                            ..Default::default()
                        },
                    },
                    Vec::new(),
                )
                .expect("prepare clear"),
                TimestampMillis::new(60),
            )
            .expect("clear clock");
        let (user, assistant) = turn(&mut fixture, "cleared", 70);
        assert_eq!(effective_time(&fixture, user), 70);
        assert_eq!(effective_time(&fixture, assistant), 80);
    }

    #[test]
    fn group_messages_take_their_effective_time_from_the_stored_clock() {
        use lettuce_conversations::{ConversationClockSettings, ConversationTimeOverride};
        let fixture = group_fixture();
        let effective_now = |fixture: &Fixture| {
            let mut connection = fixture.database.connection().expect("connection");
            let transaction = connection.transaction().expect("transaction");
            message_effective_time(
                &transaction,
                fixture.conversation_id,
                TimestampMillis::new(20),
            )
            .expect("effective time")
        };
        assert_eq!(effective_now(&fixture), TimestampMillis::new(20));
        fixture
            .database
            .update_settings(
                PreparedConversationSettingsUpdate::new(
                    UpdateConversationSettings {
                        conversation_id: fixture.conversation_id,
                        expected_settings_revision: None,
                        operation: token("group-clock-frozen", "cd"),
                        patch: CurrentConversationSettingsPatch {
                            companion_clock: PatchValue::Set(ConversationClockSettings {
                                time_awareness_enabled: true,
                                time_override: ConversationTimeOverride::Frozen {
                                    anchor_at: TimestampMillis::new(5_000),
                                },
                            }),
                            ..Default::default()
                        },
                    },
                    Vec::new(),
                )
                .expect("prepare clock"),
                TimestampMillis::new(10),
            )
            .expect("save the group clock");
        assert_eq!(effective_now(&fixture), TimestampMillis::new(5_000));
    }

    #[test]
    fn conversation_background_persists_an_image_or_hidden_override() {
        let fixture = direct_fixture();
        let asset = stage_media_asset(&fixture.database, "b1");
        let update = |key: &str, background| {
            let current =
                ConversationReader::get(fixture.database.as_ref(), fixture.conversation_id)
                    .expect("aggregate")
                    .conversation
                    .current_settings;
            fixture.database.update_settings(
                PreparedConversationSettingsUpdate::new(
                    UpdateConversationSettings {
                        conversation_id: fixture.conversation_id,
                        expected_settings_revision: current.map(|settings| settings.revision),
                        operation: token(key, "be"),
                        patch: CurrentConversationSettingsPatch {
                            background,
                            ..Default::default()
                        },
                    },
                    Vec::new(),
                )
                .expect("prepare background"),
                TimestampMillis::new(50),
            )
        };
        let background = || {
            ConversationReader::get(fixture.database.as_ref(), fixture.conversation_id)
                .expect("aggregate")
                .conversation
                .current_settings
                .and_then(|settings| settings.background)
        };
        let image = lettuce_conversations::ConversationBackground::Image { asset_id: asset };
        update("background-image", PatchValue::Set(image)).expect("set image");
        assert_eq!(background(), Some(image));
        update(
            "background-hidden",
            PatchValue::Set(lettuce_conversations::ConversationBackground::Hidden),
        )
        .expect("hide background");
        assert_eq!(
            background(),
            Some(lettuce_conversations::ConversationBackground::Hidden)
        );
        assert!(
            update(
                "background-missing",
                PatchValue::Set(lettuce_conversations::ConversationBackground::Image {
                    asset_id: AssetId::new(),
                }),
            )
            .is_err()
        );
        update("background-clear", PatchValue::Clear).expect("clear background");
        assert_eq!(background(), None);

        let mut connection = fixture.database.connection().expect("connection");
        let transaction = connection.transaction().expect("transaction");
        let mut root = crate::sync::conversation_sync_adapter::sync_load_conversation_root(
            &transaction,
            &fixture.conversation_id.to_string(),
        )
        .expect("load root")
        .expect("root");
        root.conversation
            .current_settings
            .as_mut()
            .expect("settings")
            .background = Some(lettuce_conversations::ConversationBackground::Image {
            asset_id: AssetId::new(),
        });
        assert_eq!(
            crate::sync::conversation_sync_adapter::sync_replace_conversation_root(
                &transaction,
                &root
            ),
            Err(lettuce_conversations::ConversationRepositoryError::NotFound)
        );
        root.conversation
            .current_settings
            .as_mut()
            .expect("settings")
            .background = Some(image);
        crate::sync::conversation_sync_adapter::sync_replace_conversation_root(&transaction, &root)
            .expect("apply with a present background");
    }

    #[test]
    fn settings_context_artifacts_are_atomic_and_historical_refs_survive_reset() {
        let fixture = direct_fixture();
        let prompt_id = lettuce_types::PromptDocumentId::new();
        let (prompt_ref, prompt_draft) = artifact(SnapshotSource::Prompt(prompt_id), b"prompt");
        let prompt = lettuce_conversations::PromptLaunchSnapshot {
            snapshot_ref: prompt_ref.clone(),
            source_id: prompt_id,
            source_revision: Revision::INITIAL,
            title: "Prompt".into(),
            purpose: lettuce_conversations::PromptPurposeSnapshot::Direct,
        };
        let patch = |prompt: PatchValue<lettuce_conversations::PromptLaunchSnapshot>| {
            CurrentConversationSettingsPatch {
                companion_clock: PatchValue::Keep,
                background: PatchValue::Keep,
                model_settings: PatchValue::Keep,
                author_note: PatchValue::Keep,
                memory: PatchValue::Keep,
                model_override: PatchValue::Keep,
                voice: PatchValue::Keep,
                prompt,
                lorebooks: PatchValue::Keep,
                persona: PatchValue::Keep,
                scene: PatchValue::Keep,
                speaker_selection: PatchValue::Keep,
                disable_character_lorebooks: Default::default(),
                disable_character_notes: Default::default(),
                companion_mode: Default::default(),
                companion_pause: Default::default(),
                follow_group_members: false,
                follow_group_member_models: false,
            }
        };
        let create = fixture
            .database
            .update_settings(
                PreparedConversationSettingsUpdate::new(
                    UpdateConversationSettings {
                        conversation_id: fixture.conversation_id,
                        expected_settings_revision: None,
                        operation: token("settings-context-create", "cd"),
                        patch: patch(PatchValue::Set(prompt.clone())),
                    },
                    vec![prompt_draft],
                )
                .expect("prepared context settings"),
                TimestampMillis::new(20),
            )
            .expect("create context settings");
        let settings = create.value.current_settings.expect("settings present");
        assert_eq!(settings.prompt, Some(prompt.clone()));
        assert_eq!(
            settings.prompt_provenance,
            lettuce_conversations::SettingProvenance::CurrentOverride
        );
        let attached: i64 = fixture
            .database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT count(*) FROM conversation_snapshot_refs WHERE conversation_id = ?1 AND artifact_id = ?2",
                params![fixture.conversation_id.to_string(), prompt_ref.artifact_id.to_string()],
                |row| row.get(0),
            )
            .expect("attached ref");
        assert_eq!(attached, 1);

        let reset = fixture
            .database
            .update_settings(
                PreparedConversationSettingsUpdate::new(
                    UpdateConversationSettings {
                        conversation_id: fixture.conversation_id,
                        expected_settings_revision: Some(Revision::INITIAL),
                        operation: token("settings-context-reset", "ef"),
                        patch: patch(PatchValue::UseLaunchDefault),
                    },
                    Vec::new(),
                )
                .expect("prepared reset"),
                TimestampMillis::new(21),
            )
            .expect("reset context settings");
        let settings = reset.value.current_settings.expect("settings present");
        assert_eq!(settings.revision, Revision::new(2));
        assert_eq!(settings.prompt, None);
        assert_eq!(
            settings.prompt_provenance,
            lettuce_conversations::SettingProvenance::LaunchInherited
        );
        let historical: i64 = fixture
            .database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT count(*) FROM conversation_snapshot_refs WHERE conversation_id = ?1 AND artifact_id = ?2",
                params![fixture.conversation_id.to_string(), prompt_ref.artifact_id.to_string()],
                |row| row.get(0),
            )
            .expect("historical ref");
        assert_eq!(historical, 1);
        ConversationReader::get(fixture.database.as_ref(), fixture.conversation_id)
            .expect("historical refs do not invalidate reads");

        let bad_id = lettuce_types::PromptDocumentId::new();
        let (bad_ref, bad_draft) = artifact(SnapshotSource::Prompt(bad_id), b"bad prompt");
        let mut bad_prompt = prompt.clone();
        bad_prompt.snapshot_ref = bad_ref.clone();
        bad_prompt.source_id = bad_id;
        bad_prompt.purpose = lettuce_conversations::PromptPurposeSnapshot::GroupRoleplay;
        let failed = fixture.database.update_settings(
            PreparedConversationSettingsUpdate::new(
                UpdateConversationSettings {
                    conversation_id: fixture.conversation_id,
                    expected_settings_revision: Some(Revision::new(2)),
                    operation: token("settings-context-rollback", "12"),
                    patch: patch(PatchValue::Set(bad_prompt)),
                },
                vec![bad_draft],
            )
            .expect("prepared invalid context settings"),
            TimestampMillis::new(22),
        );
        assert!(matches!(
            failed,
            Err(ConversationRepositoryError::Invalid(_))
        ));
        let artifact_count: i64 = fixture
            .database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT count(*) FROM conversation_snapshot_artifacts WHERE artifact_id = ?1",
                [bad_ref.artifact_id.to_string()],
                |row| row.get(0),
            )
            .expect("rollback artifact count");
        assert_eq!(artifact_count, 0);
    }

    #[test]
    fn group_settings_reject_prompt_but_accept_scene() {
        let fixture = group_fixture();
        assert!(matches!(
            ConversationReader::get(&*fixture.database, fixture.conversation_id)
                .expect("conversation")
                .conversation
                .kind,
            ConversationKind::Group(_)
        ));
        let prompt_id = lettuce_types::PromptDocumentId::new();
        let (prompt_ref, prompt_draft) =
            artifact(SnapshotSource::Prompt(prompt_id), b"group prompt");
        let prompt = lettuce_conversations::PromptLaunchSnapshot {
            snapshot_ref: prompt_ref.clone(),
            source_id: prompt_id,
            source_revision: Revision::INITIAL,
            title: "Group prompt".into(),
            purpose: lettuce_conversations::PromptPurposeSnapshot::GroupRoleplay,
        };
        let patch =
            |prompt: PatchValue<lettuce_conversations::PromptLaunchSnapshot>,
             scene: PatchValue<lettuce_conversations::SceneLaunchSnapshot>| {
                CurrentConversationSettingsPatch {
                    companion_clock: PatchValue::Keep,
                    background: PatchValue::Keep,
                    model_settings: PatchValue::Keep,
                    author_note: PatchValue::Keep,
                    memory: PatchValue::Keep,
                    model_override: PatchValue::Keep,
                    voice: PatchValue::Keep,
                    prompt,
                    lorebooks: PatchValue::Keep,
                    persona: PatchValue::Keep,
                    scene,
                    speaker_selection: PatchValue::Keep,
                    disable_character_lorebooks: Default::default(),
                    disable_character_notes: Default::default(),
                    companion_mode: Default::default(),
                    companion_pause: Default::default(),
                    follow_group_members: false,
                    follow_group_member_models: false,
                }
            };
        let result = fixture.database.update_settings(
            PreparedConversationSettingsUpdate::new(
                UpdateConversationSettings {
                    conversation_id: fixture.conversation_id,
                    expected_settings_revision: None,
                    operation: token("group-settings-prompt", "34"),
                    patch: patch(PatchValue::Set(prompt), PatchValue::Keep),
                },
                vec![prompt_draft],
            )
            .expect("prepared group prompt"),
            TimestampMillis::new(20),
        );
        assert!(
            matches!(result, Err(ConversationRepositoryError::Invalid(_))),
            "{result:?}"
        );
        let prompt_artifact_count: i64 = fixture
            .database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT count(*) FROM conversation_snapshot_artifacts WHERE artifact_id = ?1",
                [prompt_ref.artifact_id.to_string()],
                |row| row.get(0),
            )
            .expect("prompt rollback");
        assert_eq!(prompt_artifact_count, 0);

        let scene_id = lettuce_types::SceneId::new();
        let (scene_ref, scene_draft) = artifact(SnapshotSource::Scene(scene_id), b"group scene");
        let scene = lettuce_conversations::SceneLaunchSnapshot {
            snapshot_ref: scene_ref.clone(),
            source_id: scene_id,
            source_revision: Revision::INITIAL,
            title: "Group scene".into(),
        };
        let result = fixture.database.update_settings(
            PreparedConversationSettingsUpdate::new(
                UpdateConversationSettings {
                    conversation_id: fixture.conversation_id,
                    expected_settings_revision: None,
                    operation: token("group-settings-scene", "56"),
                    patch: CurrentConversationSettingsPatch {
                        ..patch(PatchValue::Keep, PatchValue::Set(scene))
                    },
                },
                vec![scene_draft],
            )
            .expect("prepared group scene"),
            TimestampMillis::new(21),
        );
        result.expect("a group accepts a scene");
        let artifact_count: i64 = fixture
            .database
            .connection()
            .expect("connection")
            .query_row(
                "SELECT count(*) FROM conversation_snapshot_artifacts WHERE artifact_id = ?1",
                [scene_ref.artifact_id.to_string()],
                |row| row.get(0),
            )
            .expect("scene artifact");
        assert_eq!(artifact_count, 1);

        fixture
            .database
            .update_settings(
                PreparedConversationSettingsUpdate::new(
                    UpdateConversationSettings {
                        conversation_id: fixture.conversation_id,
                        expected_settings_revision: Some(Revision::INITIAL),
                        operation: token("group-settings-speaker", "78"),
                        patch: CurrentConversationSettingsPatch {
                            speaker_selection: PatchValue::Set(
                                lettuce_conversations::GroupSpeakerSelectionSnapshot::Director,
                            ),
                            ..CurrentConversationSettingsPatch::default()
                        },
                    },
                    Vec::new(),
                )
                .expect("prepared speaker selection"),
                TimestampMillis::new(22),
            )
            .expect("speaker selection");
        let conversation = ConversationReader::get(&*fixture.database, fixture.conversation_id)
            .expect("conversation")
            .conversation;
        assert_eq!(
            lettuce_conversations::effective_speaker_selection(&conversation),
            Some(lettuce_conversations::GroupSpeakerSelectionSnapshot::Director)
        );
        let settings = conversation.current_settings.expect("settings");
        assert_eq!(settings.revision, Revision::new(2));
        assert!(settings.prompt.is_none());
        assert!(settings.scene.is_some());
    }

    #[test]
    fn a_group_turn_without_a_speaker_cannot_finalize_but_still_settles() {
        let mut fixture = group_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "group-no-speaker", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("group send");
        let revision = drive(
            &fixture,
            send.value.turn.id,
            send.value.attempt.id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-group-no-speaker",
            21,
        );
        assert_eq!(
            fixture.database.finalize_generation(
                send.value.turn.id,
                send.value.attempt.id,
                conversation_revision(&fixture),
                revision,
                &token("group-no-speaker-finalize", "cd"),
                finalization_draft(text("generated"), 0),
                UsageEventId::new(),
                TimestampMillis::new(30),
            ),
            Err(ConversationRepositoryError::Conflict),
            "a group cast has no sole character to author the candidate"
        );
        let failed = fixture
            .database
            .fail_generation(
                send.value.turn.id,
                send.value.attempt.id,
                conversation_revision(&fixture),
                revision,
                &token("group-no-speaker-fail", "cd"),
                GenerationFailureCode::SpeakerUnavailable,
                UsageEventId::new(),
                TimestampMillis::new(31),
            )
            .expect("fail recovers the stuck turn");
        assert_eq!(failed.value.turn.status, GenerationTurnStatus::Failed);

        fixture.revision = conversation_revision(&fixture);
        let second = fixture
            .database
            .begin_send(
                &send_command(&fixture, "group-no-speaker-two", "cd", text("again")),
                TimestampMillis::new(40),
            )
            .expect("second group send");
        settle_cancelled(&fixture, &second.value.turn, 41);
        assert_eq!(
            turn_status(&fixture, second.value.turn.id),
            GenerationTurnStatus::Cancelled
        );
    }

    fn snapshot_drafts(database: &Database) -> Vec<SnapshotArtifactDraft> {
        let connection = database.connection().expect("connection");
        let mut statement = connection
            .prepare("SELECT artifact_id, source_kind, source_id, source_revision, digest, schema_version, byte_size, bytes FROM conversation_snapshot_artifacts ORDER BY artifact_id")
            .expect("prepare");
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, Vec<u8>>(7)?,
                ))
            })
            .expect("query")
            .map(|row| {
                let (id, kind, source_id, revision, digest, schema, size, bytes) =
                    row.expect("row");
                SnapshotArtifactDraft {
                    source: crate::conversation::conversation_artifact_adapter::source_from_parts(
                        &kind, &source_id,
                    )
                    .expect("source"),
                    source_revision: Revision::new(u64::try_from(revision).expect("revision")),
                    artifact_id: id.parse().expect("artifact id"),
                    digest: ContentHash::parse(digest).expect("digest"),
                    schema_version: u32::try_from(schema).expect("schema"),
                    byte_size: u64::try_from(size).expect("size"),
                    codec: ArtifactCodec::Json,
                    retention: ArtifactRetention::Conversation,
                    bytes: ProtectedArtifactBytes::new(bytes).expect("bytes"),
                }
            })
            .collect()
    }

    #[test]
    fn historical_writer_restores_an_exported_conversation_with_regenerated_candidates() {
        let mut fixture = direct_fixture();
        let send = fixture
            .database
            .begin_send(
                &send_command(&fixture, "history-send", "cd", text("hello")),
                TimestampMillis::new(20),
            )
            .expect("send");
        let (message_id, first_candidate) = settle_succeeded(&fixture, &send.value.turn, 21);
        fixture.revision = conversation_revision(&fixture);
        let regenerate = fixture
            .database
            .begin_regenerate(
                &RegenerateCandidate {
                    conversation_id: fixture.conversation_id,
                    branch_id: fixture.branch_id,
                    message_id,
                    turn_id: send.value.turn.id,
                    expected_revision: fixture.revision,
                    expected_turn_revision: turn_revision(&fixture, send.value.turn.id),
                    operation: token("history-regen", "cd"),
                    active_candidate_id: first_candidate,
                    guidance: None,
                    model_override: None,
                    forced_speaker: None,
                    swap_roles: false,
                },
                TimestampMillis::new(80),
            )
            .expect("regenerate");
        let attempt_id = regenerate.value.attempt.id;
        let revision = drive(
            &fixture,
            regenerate.value.turn.id,
            attempt_id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "history-drive",
            81,
        );
        fixture
            .database
            .finalize_generation(
                regenerate.value.turn.id,
                attempt_id,
                conversation_revision(&fixture),
                revision,
                &token("history-finalize", "cd"),
                finalization_draft(text("second take"), 1),
                UsageEventId::new(),
                TimestampMillis::new(90),
            )
            .expect("finalize regenerate");

        let source = lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(
            fixture.database.as_ref(),
        )
        .expect("source graph");
        let history = source.conversation_history.conversations[0].clone();
        let turns = source.conversation_runtime.conversations[0]
            .turns
            .iter()
            .map(|turn| turn.turn.clone())
            .collect::<Vec<_>>();
        let usage = source
            .conversation_usage
            .events
            .iter()
            .map(|event| event.event.clone())
            .collect::<Vec<_>>();
        assert_eq!(turns.len(), 2);

        let target = std::rc::Rc::new(Database::open_in_memory().expect("target database"));
        {
            let mut connection = target.connection().expect("connection");
            let transaction = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .expect("transaction");
            crate::conversation::conversation_history_writer::insert_historical_conversation(
                &transaction,
                crate::conversation::conversation_history_writer::HistoricalConversation {
                    history: &history,
                    turns: &turns,
                    usage: &usage,
                    snapshots: snapshot_drafts(&fixture.database),
                    creation: crate::conversation::conversation_history_writer::HistoricalCreation::Generated(
                        token("history-restore", "ef"),
                    ),
                    memory: None,
                    memory_projections: &[],
                    runtime: &[],
                    companion: None,
                },
            )
            .expect("restore conversation");
            transaction.commit().expect("commit");
        }

        let restored =
            lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(target.as_ref())
                .expect("restored graph");
        assert_eq!(restored.conversation_history.conversations, vec![history]);
        assert_eq!(
            restored.conversation_runtime.conversations[0]
                .turns
                .iter()
                .map(|turn| turn.turn.clone())
                .collect::<Vec<_>>(),
            turns
        );
        assert_eq!(
            restored
                .conversation_usage
                .events
                .iter()
                .map(|event| event.event.clone())
                .collect::<Vec<_>>(),
            usage
        );

        let mut live = Fixture {
            database: target,
            conversation_id: fixture.conversation_id,
            branch_id: fixture.branch_id,
            user_participant: fixture.user_participant,
            characters: fixture.characters.clone(),
            revision: fixture.revision,
        };
        live.revision = conversation_revision(&live);
        live.database
            .begin_send(
                &send_command(&live, "history-live-send", "cd", text("after restore")),
                TimestampMillis::new(120),
            )
            .expect("live send after restore");
    }

    /// Deleting a conversation removes its memory embeddings, messages,
    /// variants and companion turn effects; usage records stay.
    #[test]
    fn purging_a_conversation_deletes_its_history_and_keeps_usage_and_shared_media() {
        use crate::purge::tests::remaining_rows;
        let mut fixture = direct_fixture();
        let own_user = stage_media_asset(&fixture.database, "31");
        let own_reply = stage_media_asset(&fixture.database, "32");
        let shared = stage_media_asset(&fixture.database, "33");
        let mut other = direct_fixture_on(fixture.database.clone());
        conversation_with_two_exchanges(&mut fixture, "purge");
        let media = |asset_id| MessagePart::MediaAsset {
            asset_id,
            role: lettuce_conversations::MediaAssetRole::Inline,
        };
        let send = fixture
            .database
            .begin_send(
                &send_command(
                    &fixture,
                    "purge-media",
                    "cd",
                    vec![media(own_user), media(shared)],
                ),
                TimestampMillis::new(400),
            )
            .expect("send media");
        let attempt_id = send.value.attempt.id;
        let revision = drive(
            &fixture,
            send.value.turn.id,
            attempt_id,
            &[
                GenerationTurnStatus::Preparing,
                GenerationTurnStatus::ContextPrepared,
                GenerationTurnStatus::Running,
            ],
            "drive-purge-media",
            401,
        );
        fixture
            .database
            .finalize_generation(
                send.value.turn.id,
                attempt_id,
                conversation_revision(&fixture),
                revision,
                &token("finalize-purge-media", "cd"),
                finalization_draft(vec![media(own_reply)], 0),
                recorded_usage(&fixture, send.value.turn.id, attempt_id, 450),
                TimestampMillis::new(450),
            )
            .expect("finalize media reply");
        fixture.revision = conversation_revision(&fixture);
        fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: fixture.branch_id,
                    at_message_id: None,
                    expected_revision: fixture.revision,
                    operation: token("purge-fork", "cd"),
                },
                TimestampMillis::new(500),
            )
            .expect("fork");
        let other_send = other
            .database
            .begin_send(
                &send_command(&other, "other-media", "cd", vec![media(shared)]),
                TimestampMillis::new(600),
            )
            .expect("other send");
        settle_succeeded(&other, &other_send.value.turn, 601);
        other.revision = conversation_revision(&other);
        let id = fixture.conversation_id.to_string();
        let usage_events = remaining_rows(&fixture.database, "conversation_id", &id)
            .into_iter()
            .find(|(table, _)| table == "usage_events")
            .expect("usage events");
        assert_eq!(usage_events.1, 3);
        let other_before = ConversationReader::get(other.database.as_ref(), other.conversation_id)
            .expect("other conversation");

        let receipt = fixture
            .database
            .purge_conversation(fixture.conversation_id, TimestampMillis::new(700))
            .expect("purge");
        assert_eq!(receipt.conversations, vec![fixture.conversation_id]);
        assert_eq!(receipt.media_candidates, 3);
        assert_eq!(
            remaining_rows(&fixture.database, "conversation_id", &id),
            vec![("conversation_changes".to_owned(), 1), usage_events]
        );
        assert_eq!(remaining_rows(&fixture.database, "id", &id), Vec::new());
        assert_eq!(
            ConversationReader::get(other.database.as_ref(), other.conversation_id)
                .expect("other conversation after"),
            other_before
        );

        let mut released: Vec<String> = fixture
            .database
            .collect_media_garbage(TimestampMillis::new(701))
            .expect("collect")
            .into_iter()
            .map(|object| object.content_hash.as_str().to_owned())
            .collect();
        released.sort();
        assert_eq!(released, vec!["31".repeat(32), "32".repeat(32)]);
        let assets: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM media_assets WHERE id = ?1",
            &shared.to_string(),
        );
        assert_eq!(assets, 1);
    }

    #[test]
    fn backup_round_trips_usage_after_its_conversation_is_purged() {
        let mut fixture = direct_fixture();
        conversation_with_two_exchanges(&mut fixture, "purged-backup");
        fixture
            .database
            .purge_conversation(fixture.conversation_id, TimestampMillis::new(700))
            .expect("purge");
        let (graph, restored) = crate::backup::restore_writer::tests::backup_round_trip(
            fixture.database.as_ref(),
            |_| {},
        );
        assert_eq!(graph.conversation_usage.events.len(), 2);
        let id = fixture.conversation_id.to_string();
        assert_eq!(
            scalar::<i64>(
                &restored,
                "SELECT count(*) FROM usage_events WHERE conversation_id = ?1",
                &id
            ),
            2
        );
        assert_eq!(
            scalar::<i64>(
                &restored,
                "SELECT count(*) FROM conversations WHERE id = ?1",
                &id
            ),
            0
        );
        let guard = "usage_events_require_attempt";
        let trigger = scalar::<String>(
            &fixture.database,
            "SELECT sql FROM sqlite_master WHERE name = ?1",
            guard,
        );
        assert_eq!(
            scalar::<String>(
                &restored,
                "SELECT sql FROM sqlite_master WHERE name = ?1",
                guard
            ),
            trigger
        );
        let failing = Database::open_in_memory().expect("failing target");
        failing.connection().expect("connection").execute_batch("CREATE TRIGGER fail_restore_usage BEFORE INSERT ON usage_events BEGIN SELECT RAISE(ABORT, 'test restore rollback'); END;").expect("failure trigger");
        assert!(
            lettuce_transfer::ProviderBackupRestoreWriter::restore_provider_backup_graph(
                &failing,
                &graph,
                &[]
            )
            .is_err()
        );
        assert_eq!(
            scalar::<String>(
                &failing,
                "SELECT sql FROM sqlite_master WHERE name = ?1",
                guard
            ),
            trigger
        );
        assert_eq!(
            scalar::<i64>(
                &failing,
                "SELECT count(*) FROM usage_events WHERE conversation_id = ?1",
                &id
            ),
            0
        );
    }

    #[test]
    fn backup_rejects_usage_with_a_wrong_or_missing_retained_owner() {
        let mut fixture = direct_fixture();
        conversation_with_two_exchanges(&mut fixture, "usage-owner");
        let graph = lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(
            fixture.database.as_ref(),
        )
        .expect("graph");
        let mut wrong = graph.clone();
        wrong.conversation_usage.events[0].conversation_id = Some(ConversationId::new());
        assert!(lettuce_transfer::canonicalize_and_validate(&mut wrong).is_err());
        let mut missing = graph.clone();
        missing.conversation_usage.events[0].event.record.attempt_id = GenerationAttemptId::new();
        assert!(lettuce_transfer::canonicalize_and_validate(&mut missing).is_err());
        let mut unidentified = graph;
        unidentified.conversation_usage.events[0].conversation_id = None;
        assert!(lettuce_transfer::canonicalize_and_validate(&mut unidentified).is_err());
    }

    #[test]
    fn older_usage_backups_resolve_their_conversation_from_retained_attempts() {
        let mut fixture = direct_fixture();
        conversation_with_two_exchanges(&mut fixture, "older-usage");
        let graph = lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(
            fixture.database.as_ref(),
        )
        .expect("graph");
        for version in [1, 2, 3] {
            let mut older = graph.clone();
            older.conversation_usage.version = version;
            for event in &mut older.conversation_usage.events {
                event.conversation_id = None;
            }
            lettuce_transfer::canonicalize_and_validate(&mut older)
                .expect("older usage remains valid");
            assert!(
                older
                    .conversation_usage
                    .events
                    .iter()
                    .all(|event| event.conversation_id == Some(fixture.conversation_id))
            );
        }
    }

    #[test]
    fn backup_round_trips_continue_after_a_rewind_or_an_inherited_fork_head() {
        for inherited in [false, true] {
            let mut fixture = direct_fixture();
            let messages = conversation_with_two_exchanges(&mut fixture, "backup-continue");
            let branch_id = if inherited {
                fixture
                    .database
                    .fork_branch(
                        &ForkBranch {
                            conversation_id: fixture.conversation_id,
                            source_branch_id: fixture.branch_id,
                            at_message_id: Some(messages[1]),
                            expected_revision: fixture.revision,
                            operation: token("backup-continue-fork", "cd"),
                        },
                        TimestampMillis::new(300),
                    )
                    .expect("fork")
                    .value
                    .branch
                    .id
            } else {
                fixture
                    .database
                    .tombstone_message(
                        &TombstoneMessage {
                            conversation_id: fixture.conversation_id,
                            message_id: messages[2],
                            expected_revision: fixture.revision,
                            operation: token("backup-continue-rewind", "cd"),
                            descendants: DescendantPolicy::Tombstone,
                        },
                        TimestampMillis::new(300),
                    )
                    .expect("rewind");
                fixture.branch_id
            };
            let continued = fixture
                .database
                .begin_continue(
                    &ContinueConversation {
                        conversation_id: fixture.conversation_id,
                        branch_id,
                        expected_revision: conversation_revision(&fixture),
                        forced_speaker: None,
                        swap_roles: false,
                        operation: token("backup-continue", "cd"),
                    },
                    TimestampMillis::new(301),
                )
                .expect("continue");
            settle_succeeded(&fixture, &continued.value.turn, 302);
            store_fixture_model_snapshots(&fixture.database);
            crate::backup::restore_writer::tests::assert_backup_round_trip(
                fixture.database.as_ref(),
            );
        }
    }

    #[test]
    fn backup_round_trips_a_reply_that_never_arrived_on_a_fresh_fork() {
        for cancelled in [false, true] {
            for answered_later in [false, true] {
                let mut fixture = direct_fixture();
                let messages = conversation_with_two_exchanges(&mut fixture, "fresh-fork");
                let branch_id = fixture
                    .database
                    .fork_branch(
                        &ForkBranch {
                            conversation_id: fixture.conversation_id,
                            source_branch_id: fixture.branch_id,
                            at_message_id: Some(messages[1]),
                            expected_revision: fixture.revision,
                            operation: token("fresh-fork-create", "cd"),
                        },
                        TimestampMillis::new(300),
                    )
                    .expect("fork")
                    .value
                    .branch
                    .id;
                let begin = |key: &str, now: i64| {
                    fixture
                        .database
                        .begin_continue(
                            &ContinueConversation {
                                conversation_id: fixture.conversation_id,
                                branch_id,
                                expected_revision: conversation_revision(&fixture),
                                forced_speaker: None,
                                swap_roles: false,
                                operation: token(key, "cd"),
                            },
                            TimestampMillis::new(now),
                        )
                        .expect("continue")
                        .value
                        .turn
                };
                let unanswered = begin("fresh-fork-unanswered", 301);
                if cancelled {
                    settle_cancelled(&fixture, &unanswered, 302);
                } else {
                    settle_failed(&fixture, &unanswered, 302);
                }
                if answered_later {
                    settle_succeeded(&fixture, &begin("fresh-fork-answered", 400), 401);
                }
                store_fixture_model_snapshots(&fixture.database);
                crate::backup::restore_writer::tests::assert_backup_round_trip(
                    fixture.database.as_ref(),
                );
            }
        }
    }

    fn remember_in(
        database: &Database,
        space: &lettuce_memory::MemorySpaceSnapshot,
        message_id: MessageId,
        role: MessageRole,
        text: &str,
    ) {
        use lettuce_memory::{MemoryItem, MemoryShortId};
        let id = lettuce_types::MemoryId::new();
        let mut item = MemoryItem::written(
            id,
            MemoryShortId::derived(id),
            text.into(),
            TimestampMillis::new(20),
        );
        item.origin = lettuce_memory::MemoryOrigin::Model;
        item.source_message_id = Some(message_id);
        item.source_role = Some(role);
        item.observed_at = Some(TimestampMillis::new(20));
        item.observed_time_precision = Some("turn".into());
        let mut connection = database.connection().expect("connection");
        let transaction = connection.transaction().expect("transaction");
        crate::memory::memory_adapter::insert_item_at(
            &transaction,
            space.id,
            i64::try_from(space.items.len()).expect("ordinal"),
            &item,
        )
        .expect("memory item");
        transaction
            .execute(
                "UPDATE memory_spaces SET revision = revision + 1 WHERE id = ?1",
                [space.id.to_string()],
            )
            .expect("space revision");
        transaction.commit().expect("commit");
    }

    fn remember(
        fixture: &Fixture,
        branch_id: ConversationBranchId,
        message_id: MessageId,
        text: &str,
    ) {
        use lettuce_memory::MemoryRepository;
        let space = fixture
            .database
            .get_for_branch(fixture.conversation_id, branch_id)
            .expect("memory")
            .expect("space");
        let role = memory_source(fixture, message_id).role;
        remember_in(&fixture.database, &space, message_id, role, text);
    }

    fn delete_message_on(
        fixture: &mut Fixture,
        message_id: MessageId,
        key: &str,
        now: i64,
    ) -> DeleteMessageOutcome {
        let outcome = fixture
            .database
            .delete_message(
                &TombstoneMessage {
                    conversation_id: fixture.conversation_id,
                    message_id,
                    expected_revision: fixture.revision,
                    operation: token(key, "ab"),
                    descendants: DescendantPolicy::Preserve,
                },
                TimestampMillis::new(now),
            )
            .expect("delete message")
            .value;
        fixture.revision = conversation_revision(fixture);
        outcome
    }

    fn delete_branch_on(
        fixture: &mut Fixture,
        branch_id: ConversationBranchId,
        key: &str,
        now: i64,
    ) {
        fixture
            .database
            .delete_branch(
                &lettuce_conversations::DeleteBranch {
                    conversation_id: fixture.conversation_id,
                    branch_id,
                    expected_revision: fixture.revision,
                    operation: token(key, "ab"),
                },
                TimestampMillis::new(now),
            )
            .expect("delete branch");
        fixture.revision = conversation_revision(fixture);
    }

    fn store_character(database: &Database, character_id: CharacterId) {
        use lettuce_characters::{Character, CharacterRepository};
        CharacterRepository::create(
            database,
            lettuce_characters::CreateCharacterPlan {
                character: Character::new(
                    character_id,
                    lettuce_characters::CharacterProfile {
                        name: "Ada".into(),
                        nickname: None,
                        description: None,
                        definition: None,
                        design_description: None,
                        scenario: None,
                    },
                    Default::default(),
                    Default::default(),
                    Default::default(),
                    None,
                    Default::default(),
                    TimestampMillis::new(10),
                )
                .expect("character"),
                scenes: Vec::new(),
                variants: Vec::new(),
                starters: Vec::new(),
            },
        )
        .expect("store character");
    }

    fn summarize(
        database: &Database,
        space_id: lettuce_types::MemorySpaceId,
        branch_id: ConversationBranchId,
        sources: &[MessageId],
        text: &str,
    ) {
        let mut connection = database.connection().expect("connection");
        let transaction = connection.transaction().expect("transaction");
        crate::memory::memory_adapter::replace_summary_in(
            &transaction,
            space_id,
            Some(&lettuce_memory::MemorySummary {
                origin: lettuce_memory::MemoryOrigin::Model,
                space_id,
                branch_id,
                text: text.into(),
                token_count: Some(3),
                window_start: 0,
                window_end: u64::try_from(sources.len()).expect("window"),
                source_message_ids: sources.to_vec(),
                updated_at: TimestampMillis::new(50),
            }),
        )
        .expect("summary");
        transaction.commit().expect("commit");
    }

    fn manual_add(fixture: &Fixture, space_id: lettuce_types::MemorySpaceId, text: &str) {
        use lettuce_memory::{
            MemoryItem, MemoryManualEdit, MemoryManualMutation, MemoryRepository, MemoryShortId,
        };
        let space = MemoryRepository::get(fixture.database.as_ref(), space_id)
            .expect("memory")
            .expect("space");
        let id = lettuce_types::MemoryId::new();
        let item = MemoryItem::written(
            id,
            MemoryShortId::derived(id),
            text.into(),
            TimestampMillis::new(60),
        );
        let edit = MemoryManualEdit {
            id: lettuce_types::OperationId::new(),
            conversation_id: fixture.conversation_id,
            branch_id: fixture.branch_id,
            conversation_revision: conversation_revision(fixture),
            expected_revision: space.revision,
            space_id,
            context_revisions: Vec::new(),
            mutation: MemoryManualMutation::Add { item },
            at: TimestampMillis::new(60),
        };
        fixture
            .database
            .commit_api_operation(
                "memory_add",
                &format!("manual-{text}"),
                "ab",
                edit.at,
                |scope| {
                    scope
                        .apply_memory_manual_edit(&edit, None)
                        .map(|_| ())
                        .map_err(|_| crate::ApiOperationError::Storage {
                            reason: "manual edit",
                        })
                },
            )
            .expect("manual edit");
    }

    fn own_space(
        fixture: &Fixture,
        branch_id: ConversationBranchId,
    ) -> lettuce_types::MemorySpaceId {
        use lettuce_memory::MemoryRepository;
        fixture
            .database
            .get_for_branch(fixture.conversation_id, branch_id)
            .expect("memory")
            .expect("space")
            .id
    }

    fn with_space(fixture: &Fixture) {
        let mut connection = fixture.database.connection().expect("connection");
        let transaction = connection.transaction().expect("transaction");
        crate::memory::memory_adapter::create_conversation_space_in(
            &transaction,
            fixture.conversation_id,
            fixture.branch_id,
        )
        .expect("memory space");
        transaction.commit().expect("commit");
    }

    fn duplicate_with_messages(fixture: &Fixture, key: &str, now: i64) -> ConversationId {
        let command = lettuce_conversations::DuplicateConversation {
            source_conversation_id: fixture.conversation_id,
            conversation_id: ConversationId::new(),
            title: None,
            with_messages: true,
            operation: token(key, "ab"),
        };
        fixture
            .database
            .commit_api_operation("duplicate", key, "ab", TimestampMillis::new(now), |scope| {
                scope
                    .duplicate_conversation(&command, TimestampMillis::new(now))
                    .map(|value| value.value.conversation.id)
                    .map_err(|_| crate::ApiOperationError::Storage {
                        reason: "duplicate",
                    })
            })
            .expect("duplicate")
    }

    #[test]
    fn backup_round_trips_group_perspective_memory_through_forks_deletes_and_copies() {
        let mut fixture = group_fixture();
        let character_id = CharacterId::new();
        store_character(&fixture.database, character_id);
        let messages = user_messages(&mut fixture, "perspective", 4, 20);
        with_space(&fixture);
        let root = fixture.branch_id;
        let perspective = {
            let mut connection = fixture.database.connection().expect("connection");
            let transaction = connection.transaction().expect("transaction");
            let space = crate::memory::memory_adapter::create_perspective_space_in(
                &transaction,
                fixture.conversation_id,
                root,
                character_id,
            )
            .expect("perspective space");
            transaction.commit().expect("commit");
            space
        };
        let snapshot = |space| {
            lettuce_memory::MemoryRepository::get(fixture.database.as_ref(), space)
                .expect("memory")
                .expect("space")
        };
        remember_in(
            &fixture.database,
            &snapshot(perspective),
            messages[0],
            MessageRole::User,
            "Ada saw the letter",
        );
        remember(&fixture, root, messages[1], "The group met at noon");
        summarize(
            &fixture.database,
            own_space(&fixture, root),
            root,
            &messages[..2],
            "Group summary",
        );
        round_trip_twice(&fixture.database);

        let child = fork_at(&mut fixture, root, messages[2], "perspective-fork", 300);
        fixture.branch_id = child;
        let child_pair = user_messages(&mut fixture, "perspective-child", 2, 310);
        remember(&fixture, child, child_pair[0], "Child-branch fact");
        round_trip_twice(&fixture.database);

        let copy = duplicate_with_messages(&fixture, "perspective-duplicate", 320);
        let copied_inherited = scalar::<i64>(
            fixture.database.as_ref(),
            "SELECT count(*) FROM memory_inherited_summaries WHERE conversation_id = ?1",
            &copy.to_string(),
        );
        assert_eq!(copied_inherited, 0, "a copy's root branch inherits nothing");
        round_trip_twice(&fixture.database);

        let DeleteMessageOutcome::Branched(around) =
            delete_message_on(&mut fixture, messages[1], "perspective-delete-shared", 330)
        else {
            panic!("the root branch still shows the message");
        };
        fixture.branch_id = around.branch.id;
        round_trip_twice(&fixture.database);

        select(&mut fixture, root, "perspective-select-root", 340);
        fixture.branch_id = root;
        delete_branch_on(&mut fixture, child, "perspective-delete-child", 341);
        round_trip_twice(&fixture.database);

        fixture
            .database
            .purge_conversation(fixture.conversation_id, TimestampMillis::new(350))
            .expect("purge source");
        round_trip_twice(&fixture.database);
    }

    #[test]
    fn backup_round_trips_manual_memory_edits_after_their_branch_or_anchor_goes_away() {
        let mut fixture = direct_fixture();
        let messages = user_messages(&mut fixture, "manual", 4, 20);
        with_space(&fixture);
        let root = fixture.branch_id;
        manual_add(&fixture, own_space(&fixture, root), "Root note");
        let child = fork_at(&mut fixture, root, messages[1], "manual-fork", 300);
        fixture.branch_id = child;
        user_messages(&mut fixture, "manual-child", 2, 310);
        manual_add(&fixture, own_space(&fixture, child), "Child note");
        round_trip_twice(&fixture.database);

        select(&mut fixture, root, "manual-select-root", 320);
        fixture.branch_id = root;
        delete_branch_on(&mut fixture, child, "manual-delete-child", 321);
        round_trip_twice(&fixture.database);

        manual_add(&fixture, own_space(&fixture, root), "Note on the head");
        assert!(matches!(
            delete_message_on(&mut fixture, messages[3], "manual-delete-head", 330),
            DeleteMessageOutcome::Tombstoned(_)
        ));
        round_trip_twice(&fixture.database);

        fixture
            .database
            .tombstone_message(
                &TombstoneMessage {
                    conversation_id: fixture.conversation_id,
                    message_id: messages[1],
                    expected_revision: fixture.revision,
                    operation: token("manual-rewind", "ab"),
                    descendants: DescendantPolicy::Tombstone,
                },
                TimestampMillis::new(340),
            )
            .expect("rewind");
        fixture.revision = conversation_revision(&fixture);
        round_trip_twice(&fixture.database);
    }

    #[test]
    fn backup_round_trips_memory_sourced_from_regenerated_and_edited_replies() {
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "regenerated");
        with_space(&fixture);
        let root = fixture.branch_id;
        remember(&fixture, root, messages[1], "First reply fact");
        remember(&fixture, root, messages[3], "Last reply fact");
        summarize(
            &fixture.database,
            own_space(&fixture, root),
            root,
            &messages,
            "Two exchanges",
        );
        let regenerated = fixture
            .database
            .begin_regenerate(
                &regenerate_command(&fixture, messages[3], "regenerated-again"),
                TimestampMillis::new(400),
            )
            .expect("regenerate");
        settle_succeeded(&fixture, &regenerated.value.turn, 401);
        fixture.revision = conversation_revision(&fixture);
        store_fixture_model_snapshots(&fixture.database);
        round_trip_twice(&fixture.database);

        let child = fork_at(&mut fixture, root, messages[1], "regenerated-fork", 500);
        fixture.branch_id = child;
        remember(&fixture, child, messages[1], "Fact kept on the fork");
        let copy = duplicate_with_messages(&fixture, "regenerated-duplicate", 510);
        assert_ne!(copy, fixture.conversation_id);
        round_trip_twice(&fixture.database);
    }

    #[test]
    fn a_backup_refuses_a_memory_whose_source_is_not_a_message_of_its_chat() {
        let database = std::rc::Rc::new(Database::open_in_memory().expect("database"));
        let mut owner = direct_fixture_for(database.clone(), CharacterId::new());
        let mut other = direct_fixture_for(database.clone(), CharacterId::new());
        let own = user_messages(&mut owner, "source-own", 1, 20)[0];
        let foreign = user_messages(&mut other, "source-foreign", 1, 40)[0];
        with_space(&owner);
        remember(&owner, owner.branch_id, own, "Remember this");
        let graph = crate::backup::restore_writer::tests::assert_backup_round_trip(&database);
        let refused = |source: MessageId, role: MessageRole| {
            let mut changed = graph.clone();
            let item = changed
                .memory
                .spaces
                .iter_mut()
                .find(|space| space.conversation_id == owner.conversation_id)
                .and_then(|space| space.snapshot.items.first_mut())
                .expect("memory");
            item.source_message_id = Some(source);
            item.source_role = Some(role);
            lettuce_transfer::canonicalize_and_validate(&mut changed).is_err()
        };
        assert!(!refused(own, MessageRole::User));
        assert!(refused(own, MessageRole::Assistant), "another role");
        assert!(
            refused(foreign, MessageRole::User),
            "a message of another chat"
        );
        assert!(
            refused(MessageId::new(), MessageRole::User),
            "a message that does not exist"
        );
    }

    fn round_trip_twice(database: &Database) {
        let (_, restored) =
            crate::backup::restore_writer::tests::backup_round_trip(database, |_| {});
        crate::backup::restore_writer::tests::assert_backup_round_trip(&restored);
    }

    #[test]
    fn backup_round_trips_branch_memory_through_deletes_forks_and_restores() {
        let mut scenario = inherited_scenario();
        let (root, parent, child) = (scenario.root, scenario.parent, scenario.child);
        remember(&scenario.fixture, root, scenario.root_last, "Root fact");
        remember(
            &scenario.fixture,
            parent,
            scenario.parent_user,
            "Parent fact",
        );
        remember(
            &scenario.fixture,
            child,
            scenario.parent_assistant,
            "Fact from the parent branch",
        );
        remember(&scenario.fixture, child, scenario.child_user, "Child fact");
        round_trip_twice(&scenario.fixture.database);

        let fixture = &mut scenario.fixture;
        select(fixture, child, "history-select-child", 400);
        assert!(matches!(
            delete_message_on(fixture, scenario.child_user, "history-delete-own", 401),
            DeleteMessageOutcome::Tombstoned(_)
        ));
        round_trip_twice(&fixture.database);

        let DeleteMessageOutcome::Branched(around) = delete_message_on(
            fixture,
            scenario.parent_assistant,
            "history-delete-shared",
            402,
        ) else {
            panic!("the parent branch still shows the message");
        };
        remember(
            fixture,
            around.branch.id,
            scenario.parent_user,
            "Fact on the branch around a delete",
        );
        round_trip_twice(&fixture.database);

        select(fixture, root, "history-select-root", 403);
        delete_branch_on(fixture, parent, "history-delete-parent", 404);
        round_trip_twice(&fixture.database);

        let orphan = fork_at(
            fixture,
            child,
            scenario.parent_assistant,
            "history-orphan",
            405,
        );
        remember(
            fixture,
            orphan,
            scenario.parent_user,
            "Fact under a deleted parent",
        );
        delete_branch_on(fixture, child, "history-delete-child", 406);
        round_trip_twice(&fixture.database);
    }

    #[test]
    fn backup_round_trips_a_copy_of_a_forked_conversation_after_its_source_is_purged() {
        let mut scenario = inherited_scenario();
        let child = scenario.child;
        remember(
            &scenario.fixture,
            child,
            scenario.parent_assistant,
            "Fact from the parent branch",
        );
        remember(&scenario.fixture, child, scenario.child_user, "Child fact");
        select(&mut scenario.fixture, child, "copy-select-child", 400);
        let source = &scenario.fixture;
        let command = lettuce_conversations::DuplicateConversation {
            source_conversation_id: source.conversation_id,
            conversation_id: ConversationId::new(),
            title: None,
            with_messages: true,
            operation: token("history-duplicate", "ab"),
        };
        source
            .database
            .commit_api_operation(
                "duplicate",
                "duplicate",
                "ab",
                TimestampMillis::new(410),
                |scope| {
                    scope
                        .duplicate_conversation(&command, TimestampMillis::new(410))
                        .map(|_| ())
                        .map_err(|_| crate::ApiOperationError::Storage {
                            reason: "duplicate",
                        })
                },
            )
            .expect("duplicate");
        round_trip_twice(&source.database);
        source
            .database
            .purge_conversation(source.conversation_id, TimestampMillis::new(420))
            .expect("purge source");
        round_trip_twice(&source.database);
    }

    #[test]
    fn migration_42_drops_inherited_summaries_left_on_root_branches() {
        use lettuce_memory::MemoryRepository;
        let mut scenario = inherited_scenario();
        delete_inherited_parent(&mut scenario);
        let (conversation_id, root, child) = (
            scenario.fixture.conversation_id,
            scenario.root,
            scenario.child,
        );
        let database = scenario.fixture.database.clone();
        let root_space = database
            .get_for_branch(conversation_id, root)
            .expect("memory")
            .expect("root space")
            .id;
        let child_space = database
            .get_for_branch(conversation_id, child)
            .expect("memory")
            .expect("child space")
            .id;
        {
            let mut connection = database.connection().expect("connection");
            let transaction = connection.transaction().expect("transaction");
            let inherited = crate::memory::memory_branch_adapter::load_materialised_summary_in(
                &transaction,
                child_space,
                child,
            )
            .expect("load")
            .expect("child inherited summary");
            crate::memory::memory_branch_adapter::store_materialised_summary_in(
                &transaction,
                conversation_id,
                root,
                root_space,
                &lettuce_memory::MemorySummary {
                    space_id: root_space,
                    branch_id: root,
                    ..inherited
                },
            )
            .expect("stray root summary");
            transaction.commit().expect("commit");
        }
        let mut graph =
            lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(database.as_ref())
                .expect("graph");
        assert!(lettuce_transfer::canonicalize_and_validate(&mut graph).is_err());
        database
            .connection()
            .expect("connection")
            .execute_batch(include_str!(
                "../../migrations/0042_drop_root_branch_inherited_summaries.sql"
            ))
            .expect("migration 42");
        let count = |branch: ConversationBranchId| {
            scalar::<i64>(
                database.as_ref(),
                "SELECT count(*) FROM memory_inherited_summaries WHERE branch_id = ?1",
                &branch.to_string(),
            )
        };
        assert_eq!(count(root), 0);
        assert_eq!(count(child), 1);
        assert_eq!(
            scalar::<i64>(
                database.as_ref(),
                "SELECT count(*) FROM memory_inherited_summary_source_messages WHERE space_id = ?1",
                &root_space.to_string(),
            ),
            0
        );
        round_trip_twice(&database);
    }

    fn sync_all(from: &Database, to: &Database, at: i64) {
        use lettuce_sync::{IncomingBatchState, IncomingChangeRepository, LocalChangeJournal};
        from.journal_current_state(TimestampMillis::new(at))
            .expect("scan source");
        to.journal_current_state(TimestampMillis::new(at))
            .expect("scan target");
        loop {
            let batch = from
                .outbound_changes(
                    &to.local_frontier().expect("frontier"),
                    lettuce_sync::MAX_OUTBOUND_CHANGES,
                    lettuce_sync::MAX_OUTBOUND_PAYLOAD_BYTES,
                )
                .expect("outbound");
            if batch.changes.is_empty() {
                return;
            }
            let complete = crate::backup::restore_writer::tests::can_be_backed_up(&[from, to]);
            let id = lettuce_types::OperationId::new();
            to.stage_incoming_batch(
                lettuce_sync::SyncDeviceId::new(),
                id,
                &lettuce_sync::canonical_batch_hash(&batch.changes),
                &batch.changes,
                TimestampMillis::new(at),
            )
            .expect("stage");
            assert_eq!(
                to.apply_incoming_batch(id, TimestampMillis::new(at))
                    .expect("apply")
                    .state,
                IncomingBatchState::Committed
            );
            if complete {
                crate::backup::restore_writer::tests::assert_backup_valid(to);
            }
        }
    }

    fn restart_sync_journal(database: &Database) {
        database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE sync_journal_format SET schema_fingerprint = ?1",
                ["00".repeat(32)],
            )
            .expect("an update that changed payload schemas");
    }

    #[test]
    fn a_refused_delete_waiting_to_be_sent_back_is_not_carried_across_a_restart() {
        use lettuce_sync::{
            CanonicalChange, ChangeOperation, HybridTimestamp, IncomingBatchState,
            IncomingChangeRepository, LocalChangeJournal, SyncChangeId, SyncDeviceId, SyncEntity,
        };
        let fixture = direct_fixture();
        let asset = stage_media_asset(&fixture.database, "51");
        let send = fixture
            .database
            .begin_send(
                &send_command(
                    &fixture,
                    "refused-carry",
                    "cd",
                    vec![MessagePart::MediaAsset {
                        asset_id: asset,
                        role: lettuce_conversations::MediaAssetRole::Inline,
                    }],
                ),
                TimestampMillis::new(20),
            )
            .expect("send");
        settle_succeeded(&fixture, &send.value.turn, 21);
        let id = fixture.conversation_id.to_string();
        fixture
            .database
            .journal_current_state(TimestampMillis::new(100))
            .expect("journal the chat");
        let root: String = scalar(
            &fixture.database,
            "SELECT payload_hash FROM sync_changes
             WHERE entity_kind = 'conversation' AND entity_id = ?1",
            &id,
        );
        fixture
            .database
            .connection()
            .expect("connection")
            .execute(
                "UPDATE media_blobs SET state = 'staged'
                 WHERE id = (SELECT blob_id FROM media_assets WHERE id = ?1)",
                [asset.to_string()],
            )
            .expect("unfinished blob");
        let delete = CanonicalChange::new(
            SyncChangeId::new(),
            SyncDeviceId::new(),
            1,
            HybridTimestamp::new(TimestampMillis::new(10), 0),
            lettuce_sync::CausalFrontier::new(),
            SyncEntity::new("conversation", id.clone()).expect("entity"),
            ChangeOperation::Delete,
            Some(ContentHash::parse(root).expect("root hash")),
            None,
        )
        .expect("delete");
        let batch = lettuce_types::OperationId::new();
        let delivered = [delete];
        fixture
            .database
            .stage_incoming_batch(
                SyncDeviceId::new(),
                batch,
                &lettuce_sync::canonical_batch_hash(&delivered),
                &delivered,
                TimestampMillis::new(110),
            )
            .expect("stage");
        assert_eq!(
            fixture
                .database
                .apply_incoming_batch(batch, TimestampMillis::new(110))
                .expect("apply")
                .state,
            IncomingBatchState::Committed
        );
        let rejournals: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM purge_rejournals WHERE entity_id = ?1",
            &id,
        );
        assert_eq!(
            rejournals, 1,
            "the refused delete waits to send the chat back"
        );

        restart_sync_journal(&fixture.database);
        fixture
            .database
            .journal_current_state(TimestampMillis::new(200))
            .expect("scan after the restart");
        let deletes: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM sync_changes WHERE operation = 'delete' AND ?1 <> ''",
            &id,
        );
        assert_eq!(
            deletes, 0,
            "a refused delete never goes out as this device's own"
        );
        assert!(
            ConversationReader::get(fixture.database.as_ref(), fixture.conversation_id).is_ok()
        );
    }

    #[test]
    fn a_purged_chat_with_branches_stays_deleted_across_a_restart_on_both_devices() {
        use lettuce_sync::LocalChangeJournal;
        let mut fixture = direct_fixture();
        let messages = conversation_with_two_exchanges(&mut fixture, "restart-chat");
        let forked = fixture
            .database
            .fork_branch(
                &ForkBranch {
                    conversation_id: fixture.conversation_id,
                    source_branch_id: fixture.branch_id,
                    at_message_id: Some(messages[1]),
                    expected_revision: fixture.revision,
                    operation: token("restart-chat-fork", "cd"),
                },
                TimestampMillis::new(300),
            )
            .expect("fork");
        fixture.revision = conversation_revision(&fixture);
        fixture.branch_id = forked.value.branch.id;
        let send = fixture
            .database
            .begin_send(
                &send_command(
                    &fixture,
                    "restart-chat-fork-send",
                    "cd",
                    text("on the fork"),
                ),
                TimestampMillis::new(310),
            )
            .expect("send on the fork");
        settle_succeeded(&fixture, &send.value.turn, 311);
        let a = fixture.database.as_ref();
        let b = Database::open_in_memory().expect("b");
        sync_all(a, &b, 1_000);
        sync_all(&b, a, 1_010);
        let id = fixture.conversation_id.to_string();
        let held = |database: &Database| -> (i64, i64, i64) {
            (
                scalar(
                    database,
                    "SELECT count(*) FROM conversations WHERE id = ?1",
                    &id,
                ),
                scalar(
                    database,
                    "SELECT count(*) FROM conversation_messages WHERE conversation_id = ?1",
                    &id,
                ),
                scalar(
                    database,
                    "SELECT count(*) FROM conversation_branches WHERE conversation_id = ?1",
                    &id,
                ),
            )
        };
        let before = held(&b);
        assert_eq!(before.0, 1);
        assert!(before.1 >= 6 && before.2 == 2, "{before:?}");

        a.purge_conversation(fixture.conversation_id, TimestampMillis::new(400))
            .expect("purge on a while b is offline");
        a.journal_current_state(TimestampMillis::new(1_100))
            .expect("a journals the delete");
        restart_sync_journal(a);
        restart_sync_journal(&b);
        for (from, to, at) in [
            (&b, a, 2_000),
            (a, &b, 2_010),
            (&b, a, 2_020),
            (a, &b, 2_030),
        ] {
            sync_all(from, to, at);
        }

        for database in [a, &b] {
            assert_eq!(held(database), (0, 0, 0));
            let notices = database.purge_notices().expect("notices");
            assert!(notices.is_empty(), "{notices:?}");
            assert_eq!(
                database
                    .journal_current_state(TimestampMillis::new(3_000))
                    .expect("rescan"),
                0
            );
        }
    }

    #[test]
    fn a_re_journal_waiting_for_unfinished_media_is_sent_without_it_after_bounded_attempts() {
        use lettuce_sync::LocalChangeJournal;
        let fixture = direct_fixture();
        let asset = stage_media_asset(&fixture.database, "41");
        let send = fixture
            .database
            .begin_send(
                &send_command(
                    &fixture,
                    "rejournal-media",
                    "cd",
                    vec![MessagePart::MediaAsset {
                        asset_id: asset,
                        role: lettuce_conversations::MediaAssetRole::Inline,
                    }],
                ),
                TimestampMillis::new(20),
            )
            .expect("send");
        settle_succeeded(&fixture, &send.value.turn, 21);
        let id = fixture.conversation_id.to_string();
        {
            let connection = fixture.database.connection().expect("connection");
            connection
                .execute(
                    "UPDATE media_blobs SET state = 'staged'
                     WHERE id = (SELECT blob_id FROM media_assets WHERE id = ?1)",
                    [asset.to_string()],
                )
                .expect("unfinished blob");
            connection
                .execute(
                    "INSERT INTO purge_rejournals (entity_kind, entity_id) VALUES ('conversation', ?1)",
                    [&id],
                )
                .expect("pending re-journal");
        }
        let journaled = || -> i64 {
            scalar(
                &fixture.database,
                "SELECT count(*) FROM sync_changes WHERE entity_id = ?1 OR entity_id LIKE ?1 || ':%'",
                &id,
            )
        };
        let pending = || -> i64 {
            scalar(
                &fixture.database,
                "SELECT count(*) FROM purge_rejournals WHERE entity_id = ?1",
                &id,
            )
        };
        for at in 0..4 {
            fixture
                .database
                .journal_current_state(TimestampMillis::new(100 + at))
                .expect("scan");
            assert_eq!(journaled(), 0, "nothing the conversation owns goes out yet");
            assert_eq!(pending(), 1);
        }
        let notices = fixture.database.purge_notices().expect("notices");
        assert_eq!(notices.len(), 1);
        assert_eq!(
            notices[0].reason,
            crate::PurgeNoticeReason::RejournalIncomplete
        );

        fixture
            .database
            .journal_current_state(TimestampMillis::new(200))
            .expect("scan");
        assert_eq!(pending(), 0);
        assert!(journaled() > 0);
        let notices = fixture.database.purge_notices().expect("notices");
        assert!(notices.iter().any(|notice| {
            notice.reason == crate::PurgeNoticeReason::RejournalDropped
                && notice.entity == crate::PurgeNoticeEntity::MediaAsset
                && notice.entity_id == asset.to_string()
        }));
        let media_changes: i64 = scalar(
            &fixture.database,
            "SELECT count(*) FROM sync_changes WHERE entity_kind = 'media_asset' AND entity_id = ?1",
            &asset.to_string(),
        );
        assert_eq!(media_changes, 0);
    }

    fn added_member(
        character: CharacterId,
        payload: &[u8],
    ) -> (GroupMemberLaunchSnapshot, SnapshotArtifactDraft) {
        let (reference, draft) = artifact(SnapshotSource::Character(character), payload);
        (
            GroupMemberLaunchSnapshot {
                character: CharacterLaunchSnapshot {
                    snapshot_ref: reference,
                    source_id: character,
                    source_revision: Revision::INITIAL,
                    name: "Third".into(),
                    nickname: None,
                },
                ordinal: 2,
                enabled: true,
                muted: false,
                model_override: SnapshotSelection::Disabled,
                lorebooks: SnapshotSelection::Disabled,
                prompt: SnapshotSelection::Disabled,
            },
            draft,
        )
    }

    fn add_command(
        fixture: &Fixture,
        expected_revision: Revision,
        operation: OperationToken,
        participant_id: ConversationParticipantId,
        character: CharacterId,
        member: Option<GroupMemberLaunchSnapshot>,
        override_members: bool,
    ) -> lettuce_conversations::AddConversationParticipant {
        lettuce_conversations::AddConversationParticipant {
            conversation_id: fixture.conversation_id,
            expected_revision,
            operation,
            participant_id,
            character_id: character,
            display_name: "Third".into(),
            muted: false,
            member,
            override_members,
        }
    }

    #[test]
    fn a_member_added_after_launch_gets_its_own_row_and_snapshot() {
        let fixture = group_fixture();
        let character = CharacterId::new();
        let participant_id = ConversationParticipantId::new();
        let (member, draft) = added_member(character, b"third");
        let added = fixture
            .database
            .add_participant(
                lettuce_conversations::PreparedParticipantAdd::new(
                    add_command(
                        &fixture,
                        fixture.revision,
                        token("add-third", "a1"),
                        participant_id,
                        character,
                        Some(member.clone()),
                        false,
                    ),
                    vec![draft],
                )
                .expect("prepared add"),
                TimestampMillis::new(30),
            )
            .expect("add");
        let row = added
            .value
            .participants
            .iter()
            .find(|participant| participant.id == participant_id)
            .expect("added row");
        assert_eq!(row.ordinal, 3);
        assert!(row.enabled);
        assert_eq!(row.member_snapshot.as_deref(), Some(&member));
        assert_eq!(row.model_selection, SnapshotSelection::Disabled);
        assert!(
            added.value.current_settings.is_none(),
            "a member the group gained is added without owning the member list"
        );
        let aggregate = ConversationReader::get(&*fixture.database, fixture.conversation_id)
            .expect("aggregate");
        aggregate.validate().expect("valid aggregate");
        assert!(
            lettuce_conversations::resolve_effective_settings(
                &aggregate.conversation,
                Some(participant_id)
            )
            .is_ok(),
            "an added member can speak"
        );

        let (member, draft) = added_member(character, b"third");
        let replay = fixture
            .database
            .add_participant(
                lettuce_conversations::PreparedParticipantAdd::new(
                    add_command(
                        &fixture,
                        fixture.revision,
                        token("add-third", "a1"),
                        participant_id,
                        character,
                        Some(member),
                        false,
                    ),
                    vec![draft],
                )
                .expect("prepared replay"),
                TimestampMillis::new(31),
            )
            .expect("replay");
        assert_eq!(replay.operation, added.operation);
        assert_eq!(
            replay
                .value
                .participants
                .iter()
                .filter(|participant| participant.id == participant_id)
                .count(),
            1
        );
        let (member, draft) = added_member(character, b"third");
        let conflict = fixture.database.add_participant(
            lettuce_conversations::PreparedParticipantAdd::new(
                add_command(
                    &fixture,
                    added.value.revision,
                    token("add-third", "b2"),
                    participant_id,
                    character,
                    Some(member),
                    false,
                ),
                vec![draft],
            )
            .expect("prepared conflict"),
            TimestampMillis::new(32),
        );
        assert_eq!(conflict.err(), Some(ConversationRepositoryError::Conflict));

        let (member, draft) = added_member(character, b"third again");
        let duplicate = fixture.database.add_participant(
            lettuce_conversations::PreparedParticipantAdd::new(
                add_command(
                    &fixture,
                    added.value.revision,
                    token("add-third-again", "c3"),
                    ConversationParticipantId::new(),
                    character,
                    Some(member),
                    false,
                ),
                vec![draft],
            )
            .expect("prepared duplicate"),
            TimestampMillis::new(33),
        );
        assert_eq!(duplicate.err(), Some(ConversationRepositoryError::Conflict));
    }

    #[test]
    fn re_adding_a_removed_member_enables_its_row_and_owns_the_member_list() {
        let fixture = group_fixture();
        let removed = fixture.characters[1];
        let disabled = fixture
            .database
            .update_participant_policy(
                &UpdateParticipantPolicy {
                    conversation_id: fixture.conversation_id,
                    participant_id: removed,
                    expected_revision: fixture.revision,
                    operation: token("remove-second", "d4"),
                    enabled: Some(false),
                    muted: None,
                    model_override: None,
                    materialize: vec![lettuce_conversations::ParticipantPolicyChange {
                        participant_id: fixture.characters[0],
                        enabled: Some(true),
                        muted: None,
                        model_override: None,
                    }],
                    overrides: lettuce_conversations::ParticipantOverrides {
                        members: true,
                        muted: false,
                        member_models: false,
                    },
                },
                TimestampMillis::new(40),
            )
            .expect("remove");
        let settings = disabled.value.current_settings.clone().expect("settings");
        assert!(settings.members_overridden);
        assert!(!settings.muted_overridden);
        assert_eq!(settings.revision, Revision::INITIAL);
        let settings_events = disabled
            .outbox
            .iter()
            .filter(|record| {
                matches!(
                    record.event,
                    ConversationOutboxEvent::SettingsChanged { .. }
                )
            })
            .count();
        assert_eq!(settings_events, 1);
        let character = match disabled
            .value
            .participants
            .iter()
            .find(|participant| participant.id == removed)
            .expect("removed")
            .source
        {
            ParticipantSource::Character(id) => id,
            _ => unreachable!(),
        };
        let readded = fixture
            .database
            .add_participant(
                lettuce_conversations::PreparedParticipantAdd::new(
                    add_command(
                        &fixture,
                        disabled.value.revision,
                        token("readd-second", "e5"),
                        removed,
                        character,
                        None,
                        true,
                    ),
                    Vec::new(),
                )
                .expect("prepared re-add"),
                TimestampMillis::new(41),
            )
            .expect("re-add");
        let row = readded
            .value
            .participants
            .iter()
            .find(|participant| participant.id == removed)
            .expect("row kept");
        assert!(row.enabled);
        assert_eq!(row.ordinal, 2, "the kept row keeps its place");
        assert_eq!(readded.value.participants.len(), 3);
        assert_eq!(
            readded
                .value
                .current_settings
                .as_ref()
                .map(|settings| settings.revision),
            Some(Revision::INITIAL),
            "the member list was already the conversation's own"
        );
    }
}
