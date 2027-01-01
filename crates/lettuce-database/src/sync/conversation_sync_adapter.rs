//! Conversation snapshots exchanged by sync.
//!
//! A conversation root carries what exists from creation on: the
//! conversation with its participants and settings, the root branch and the
//! initial (scene and starter) messages in their creation form. Values that
//! every device keeps for itself (conversation and branch revisions, update
//! times, branch heads, the active branch and timeline ordinals) are left out,
//! so a new message does not rewrite the root on every device.

use std::collections::BTreeSet;

use lettuce_conversations::{
    BranchStatus, Conversation, ConversationAggregate, ConversationBackground, ConversationBranch,
    ConversationParticipant, ConversationRepositoryError, GenerationInput, GenerationTarget,
    GenerationTurn, GenerationTurnStatus, IdempotencyKey, InitialMessageOrigin, Message,
    MessagePart, MessageRenderSource, MessageRevision, MessageVisibility, OperationToken,
    ProtectedSnapshotRef,
};
use lettuce_transfer::{BackupConversation, BackupMessage};
use lettuce_types::{
    AssetId, ConversationBranchId, ConversationId, ConversationParticipantId, MessageId, Revision,
    TimestampMillis,
};
use lettuce_usage::UsageEvent;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::conversation::conversation_history_writer as history;
use crate::conversation::conversation_vertical_slice as slice;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum SyncMemoryBinding {
    None,
    Conversation,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyncInitialMessage {
    pub message: Message,
    pub revision: MessageRevision,
    pub origin: InitialMessageOrigin,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyncConversationRoot {
    pub conversation: Conversation,
    pub root_branch: ConversationBranch,
    pub memory: SyncMemoryBinding,
    pub initial_messages: Vec<SyncInitialMessage>,
}

impl SyncConversationRoot {
    pub(crate) fn background_asset(&self) -> Option<AssetId> {
        match self.conversation.current_settings.as_ref()?.background {
            Some(ConversationBackground::Image { asset_id }) => Some(asset_id),
            _ => None,
        }
    }

    pub(crate) fn initial_media_assets(&self) -> impl Iterator<Item = AssetId> + '_ {
        self.initial_messages
            .iter()
            .flat_map(|initial| &initial.revision.parts)
            .filter_map(|part| match part {
                MessagePart::MediaAsset { asset_id, .. } => Some(*asset_id),
                _ => None,
            })
    }
}

fn storage(error: impl std::fmt::Debug) -> ConversationRepositoryError {
    ConversationRepositoryError::Storage {
        reason: format!("{error:?}"),
    }
}

pub(crate) fn sync_conversation_ids(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare("SELECT id FROM conversations ORDER BY id")?
        .query_map([], |row| row.get(0))?
        .collect()
}

fn normalized_branch(branch: &ConversationBranch) -> ConversationBranch {
    ConversationBranch {
        head_message_id: None,
        revision: Revision::INITIAL,
        updated_at: branch.label_updated_at.unwrap_or(branch.created_at),
        ..branch.clone()
    }
}

fn normalized_initial(backup: &BackupMessage) -> Option<SyncInitialMessage> {
    let origin = backup.initial_origin.clone()?;
    let revision = backup
        .revisions
        .iter()
        .min_by_key(|revision| (revision.sequence, revision.id))?
        .clone();
    Some(SyncInitialMessage {
        message: Message {
            visibility: MessageVisibility::Visible,
            pinned: false,
            scene_edited: false,
            active_render_source: MessageRenderSource::Revision(revision.id),
            revision: Revision::INITIAL,
            updated_at: backup.message.created_at,
            ..backup.message.clone()
        },
        revision,
        origin,
    })
}

fn memory_binding(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<SyncMemoryBinding, ConversationRepositoryError> {
    let owns_space: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM conversation_memory_spaces WHERE conversation_id = ?1 AND pooled = 0)",
            [conversation_id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage)?;
    Ok(if owns_space {
        SyncMemoryBinding::Conversation
    } else {
        SyncMemoryBinding::None
    })
}

pub(crate) fn sync_load_conversation_root(
    transaction: &Transaction<'_>,
    id: &str,
) -> Result<Option<SyncConversationRoot>, ConversationRepositoryError> {
    let id = id.parse::<ConversationId>().map_err(storage)?;
    let exists: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?1)",
            [id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if !exists {
        return Ok(None);
    }
    let aggregate = slice::hydrate_conversation(transaction, id, || {})?;
    let root_branch = aggregate
        .branches
        .iter()
        .find(|branch| branch.parent_branch_id.is_none())
        .ok_or_else(|| ConversationRepositoryError::Storage {
            reason: "sync load conversation root: a required value is missing".to_owned(),
        })?;
    let initial_ids = transaction
        .prepare(
            "SELECT message_id FROM conversation_initial_message_origins WHERE conversation_id = ?1",
        )
        .and_then(|mut statement| {
            statement
                .query_map([id.to_string()], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(storage)?;
    let mut messages = Vec::with_capacity(initial_ids.len());
    for message_id in initial_ids {
        if let Some(message) = crate::backup::backup_adapter::read_conversation_message(
            transaction,
            id,
            message_id.parse().map_err(storage)?,
        )
        .map_err(storage)?
        {
            messages.push(message);
        }
    }
    messages.sort_by_key(|message| (message.timeline_ordinal, message.message.id));
    let conversation = Conversation {
        active_branch_id: root_branch.id,
        revision: Revision::INITIAL,
        updated_at: aggregate.conversation.created_at,
        ..aggregate.conversation.clone()
    };
    Ok(Some(SyncConversationRoot {
        conversation,
        root_branch: normalized_branch(root_branch),
        memory: memory_binding(transaction, id)?,
        initial_messages: messages.iter().filter_map(normalized_initial).collect(),
    }))
}

/// Every launch snapshot the root references.
pub(crate) fn root_snapshot_references(root: &SyncConversationRoot) -> Vec<ProtectedSnapshotRef> {
    let conversation = &root.conversation;
    let mut references =
        lettuce_conversations::conversation_snapshot_references(&conversation.kind)
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
    for participant in &conversation.participants {
        references.extend(participant.snapshot_references().into_iter().cloned());
    }
    if let Some(settings) = &conversation.current_settings {
        references.extend(
            lettuce_conversations::conversation_settings_snapshot_references(settings)
                .into_iter()
                .cloned(),
        );
    }
    for initial in &root.initial_messages {
        match &initial.origin {
            InitialMessageOrigin::SelectedScene { snapshot_ref }
            | InitialMessageOrigin::StarterMessage { snapshot_ref, .. } => {
                references.push(snapshot_ref.clone());
            }
        }
    }
    references
}

fn root_aggregate(root: &SyncConversationRoot) -> ConversationAggregate {
    ConversationAggregate {
        conversation: root.conversation.clone(),
        branches: vec![root.root_branch.clone()],
    }
}

/// Launch members belong to the local immutable snapshot. A speaker only
/// present on the peer needs the same snapshot as a member added after launch.
pub(crate) fn sync_group_participants(
    transaction: &Transaction<'_>,
    incoming: &Conversation,
    incoming_wins: bool,
) -> Result<bool, ConversationRepositoryError> {
    use lettuce_conversations::{ConversationKind, ParticipantSource};
    let ConversationKind::Group(group) = &incoming.kind else {
        return Ok(true);
    };
    incoming.validate()?;
    let mut local = slice::hydrate_conversation(transaction, incoming.id, || {})?.conversation;
    if !matches!(local.kind, ConversationKind::Group(_)) {
        return Ok(false);
    }
    let mut changed = false;
    for participant in &incoming.participants {
        if let Some(stored) = local
            .participants
            .iter_mut()
            .find(|row| row.id == participant.id)
        {
            if stored.source != participant.source {
                return Ok(false);
            }
            if incoming_wins {
                let mut update = participant.clone();
                update.ordinal = stored.ordinal;
                if update.member_snapshot.is_some() != stored.member_snapshot.is_some() {
                    update.member_snapshot = stored.member_snapshot.take();
                }
                *stored = update;
                changed = true;
            }
            continue;
        }
        let ParticipantSource::Character(id) = participant.source else {
            return Ok(false);
        };
        if local
            .participants
            .iter()
            .any(|row| row.source == participant.source)
        {
            return Ok(false);
        }
        let mut addition = participant.clone();
        addition.ordinal = u32::try_from(local.participants.len()).map_err(storage)?;
        if addition.member_snapshot.is_none() {
            let member = group
                .group
                .members
                .iter()
                .find(|member| member.character.source_id == id)
                .ok_or(ConversationRepositoryError::Conflict)?;
            addition.member_snapshot = Some(Box::new(member.clone()));
        }
        for reference in addition.snapshot_references() {
            if !exists(
                transaction,
                "SELECT EXISTS(SELECT 1 FROM conversation_snapshot_artifacts WHERE artifact_id = ?1)",
                [reference.artifact_id.to_string()],
            )? {
                return Err(ConversationRepositoryError::NotFound);
            }
        }
        local.participants.push(addition);
        changed = true;
    }
    if changed {
        local.validate()?;
        slice::save_participants(transaction, &local)?;
        for reference in local
            .participants
            .iter()
            .flat_map(ConversationParticipant::snapshot_references)
        {
            transaction
                .execute(
                    "INSERT OR IGNORE INTO conversation_snapshot_refs (conversation_id, artifact_id) VALUES (?1, ?2)",
                    params![local.id.to_string(), reference.artifact_id.to_string()],
                )
                .map_err(storage)?;
        }
        if !incoming_wins {
            transaction
                .execute(
                    "UPDATE conversations SET revision = revision + 1 WHERE id = ?1",
                    [local.id.to_string()],
                )
                .map_err(storage)?;
        }
    }
    Ok(true)
}

/// Devices that migrated the same group with a different member order use one
/// participant ID for different characters. Messages naming such an ID wait,
/// because their author cannot be told apart here.
fn names_another_speaker(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    participants: &BTreeSet<ConversationParticipantId>,
) -> Result<bool, ConversationRepositoryError> {
    let mut statement = transaction
        .prepare(
            "SELECT incoming_payload FROM sync_conflicts WHERE entity_kind = ?1 AND entity_id = ?2",
        )
        .map_err(storage)?;
    let payloads = statement
        .query_map(
            params![
                lettuce_sync::CONVERSATION_SYNC_KIND,
                conversation_id.to_string()
            ],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .map_err(storage)?;
    for payload in payloads {
        let Ok(root) = serde_json::from_slice::<SyncConversationRoot>(&payload.map_err(storage)?)
        else {
            continue;
        };
        for participant in &root.conversation.participants {
            let (source_kind, source_id) = slice::source_columns(participant.source);
            if participants.contains(&participant.id)
                && exists(
                    transaction,
                    "SELECT EXISTS(SELECT 1 FROM conversation_participants WHERE conversation_id = ?1 AND id = ?2 AND (source_kind IS NOT ?3 OR source_id IS NOT ?4))",
                    params![
                        conversation_id.to_string(),
                        participant.id.to_string(),
                        source_kind,
                        source_id
                    ],
                )?
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Writes a synced conversation root. A new conversation is created with its
/// root branch, initial messages, launch snapshot references, memory binding
/// and create operation; an existing one takes the root's title, lifecycle,
/// participants and settings. Missing snapshot or media dependencies report
/// `NotFound` so sync can retry the root after they arrive. Returns false if
/// a participant ID would change the author of existing messages.
pub(crate) fn sync_replace_conversation_root(
    transaction: &Transaction<'_>,
    root: &SyncConversationRoot,
) -> Result<bool, ConversationRepositoryError> {
    let conversation = &root.conversation;
    for reference in root_snapshot_references(root) {
        let present: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM conversation_snapshot_artifacts WHERE artifact_id = ?1)",
                [reference.artifact_id.to_string()],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if !present {
            return Err(ConversationRepositoryError::NotFound);
        }
    }
    if let Some(asset_id) = root.background_asset()
        && !exists(
            transaction,
            "SELECT EXISTS(SELECT 1 FROM media_assets WHERE id = ?1)",
            [asset_id.to_string()],
        )?
    {
        return Err(ConversationRepositoryError::NotFound);
    }
    let present: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?1)",
            [conversation.id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage)?;
    if present {
        if matches!(
            conversation.kind,
            lettuce_conversations::ConversationKind::Group(_)
        ) {
            if !sync_group_participants(transaction, conversation, true)? {
                return Ok(false);
            }
        } else {
            slice::save_participants(transaction, conversation)?;
        }
        transaction
            .execute(
                "UPDATE conversations SET lifecycle = ?2, title = ?3, revision = revision + 1 WHERE id = ?1",
                params![
                    conversation.id.to_string(),
                    slice::lifecycle_name(conversation.lifecycle),
                    conversation.title,
                ],
            )
            .map_err(storage)?;
        slice::save_settings(transaction, conversation)?;
        if let Some(settings) = &conversation.current_settings {
            for reference in
                lettuce_conversations::conversation_settings_snapshot_references(settings)
            {
                transaction
                    .execute(
                        "INSERT OR IGNORE INTO conversation_snapshot_refs (conversation_id, artifact_id) VALUES (?1, ?2)",
                        params![conversation.id.to_string(), reference.artifact_id.to_string()],
                    )
                    .map_err(storage)?;
            }
        }
        return Ok(true);
    }
    for asset_id in root.initial_media_assets() {
        if !exists(
            transaction,
            "SELECT EXISTS(SELECT 1 FROM media_assets WHERE id = ?1)",
            [asset_id.to_string()],
        )? {
            return Err(ConversationRepositoryError::NotFound);
        }
    }
    slice::save_conversation(transaction, conversation)?;
    match &root.memory {
        SyncMemoryBinding::None => {}
        SyncMemoryBinding::Conversation => {
            crate::memory::memory_adapter::create_conversation_space_in(
                transaction,
                conversation.id,
                root.root_branch.id,
            )?;
        }
    }
    history::insert_branch(transaction, &root.root_branch)?;
    let backups = root
        .initial_messages
        .iter()
        .enumerate()
        .map(|(index, initial)| BackupMessage {
            message: initial.message.clone(),
            timeline_ordinal: u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1),
            initial_origin: Some(initial.origin.clone()),
            copied_scene_source: None,
            revisions: vec![initial.revision.clone()],
            candidates: Vec::new(),
            historical_media_revision_ids: Vec::new(),
            historical_media_candidate_ids: Vec::new(),
        })
        .collect::<Vec<_>>();
    let aggregate = root_aggregate(root);
    history::insert_snapshot_refs(
        transaction,
        &BackupConversation {
            aggregate: aggregate.clone(),
            messages: backups.clone(),
        },
    )?;
    for backup in &backups {
        history::insert_message(transaction, backup)?;
        history::insert_revision(transaction, backup, &backup.revisions[0])?;
        if let Some(origin) = &backup.initial_origin {
            history::insert_origin(transaction, backup, origin)?;
        }
    }
    history::set_branch_head(
        transaction,
        conversation.id,
        root.root_branch.id,
        backups.last().map(|backup| backup.message.id),
    )?;
    transaction
        .execute(
            "UPDATE conversations SET next_timeline_ordinal = ?1 WHERE id = ?2",
            params![
                i64::try_from(backups.len()).map_err(storage)? + 1,
                conversation.id.to_string()
            ],
        )
        .map_err(storage)?;
    let token = OperationToken {
        key: IdempotencyKey::new(format!("sync-create-{}", conversation.id)).map_err(storage)?,
        request_digest: lettuce_types::ContentHash::parse(
            blake3::hash(conversation.id.to_string().as_bytes())
                .to_hex()
                .to_string(),
        )
        .map_err(storage)?,
    };
    history::insert_creation_record(
        transaction,
        &aggregate,
        &backups.iter().collect::<Vec<_>>(),
        &token,
    )?;
    Ok(true)
}

/// One message as sync exchanges it: every revision and candidate, the
/// terminal turns that produced the candidates and their usage. Timeline
/// ordinals, message revisions and provider replay artifacts stay on the
/// device that wrote them, and so does the retry link to a failed turn that
/// produced nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SyncConversationMessage {
    pub message: BackupMessage,
    pub turns: Vec<GenerationTurn>,
    pub usage: Vec<UsageEvent>,
    /// The companion log rows of this message; empty outside companion chats.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub companion_effects: Vec<crate::sync::companion_sync_adapter::SyncCompanionMessageEffect>,
}

pub(crate) fn sync_message_ids(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare(
            "SELECT message.conversation_id || ':' || message.id FROM conversation_messages message
              WHERE NOT EXISTS (
                  SELECT 1 FROM sync_conversation_marks mark
                   WHERE mark.conversation_id = message.conversation_id AND mark.changed = mark.scanned
              )
              ORDER BY message.conversation_id, message.timeline_ordinal, message.id",
        )?
        .query_map([], |row| row.get(0))?
        .collect()
}

pub(crate) fn sync_message_id(id: &str) -> Option<(ConversationId, MessageId)> {
    let (conversation, message) = id.split_once(':')?;
    Some((conversation.parse().ok()?, message.parse().ok()?))
}

fn terminal(status: GenerationTurnStatus) -> bool {
    matches!(
        status,
        GenerationTurnStatus::Succeeded
            | GenerationTurnStatus::Failed
            | GenerationTurnStatus::Cancelled
            | GenerationTurnStatus::Interrupted
    )
}

fn live_turn(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
) -> Result<bool, ConversationRepositoryError> {
    exists(
        transaction,
        "SELECT EXISTS(SELECT 1 FROM conversation_turns WHERE conversation_id = ?1 AND status NOT IN ('succeeded', 'failed', 'cancelled', 'interrupted') AND (target_message_id = ?2 OR user_message_id = ?2 OR head_message_id = ?2 OR candidate_message_id = ?2))",
        params![conversation_id.to_string(), message_id.to_string()],
    )
}

/// The message in its exchanged form, or `None` while a turn on it is still
/// running. Revision sequences and candidate ordinals are numbered by each
/// device, so the exchanged form orders both by creation instead.
pub(crate) fn sync_load_conversation_message(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
) -> Result<Option<SyncConversationMessage>, ConversationRepositoryError> {
    if live_turn(transaction, conversation_id, message_id)? {
        return Ok(None);
    }
    let Some(mut backup) = crate::backup::backup_adapter::read_conversation_message(
        transaction,
        conversation_id,
        message_id,
    )
    .map_err(storage)?
    else {
        return Ok(None);
    };
    let mut turns = crate::backup::backup_adapter::read_candidate_turns(
        transaction,
        conversation_id,
        message_id,
    )
    .map_err(storage)?;
    if turns.iter().any(|turn| !terminal(turn.status)) {
        return Ok(None);
    }
    backup.timeline_ordinal = 0;
    backup.message.revision = Revision::INITIAL;
    backup.message.updated_at = backup.message.created_at;
    backup
        .revisions
        .sort_by_key(|revision| (revision.authored_at, revision.id));
    for revision in &mut backup.revisions {
        revision.provider_replay = None;
        revision.sequence = Revision::INITIAL;
    }
    backup
        .candidates
        .sort_by_key(|candidate| (candidate.created_at, candidate.id));
    for candidate in &mut backup.candidates {
        candidate.provider_replay = None;
        candidate.ordinal = 0;
    }
    let mut usage = Vec::new();
    for turn in &mut turns {
        turn.retry_of_turn_id = None;
        let settled = turn
            .attempts
            .iter()
            .filter_map(|attempt| attempt.usage_event_id)
            .collect::<Vec<_>>();
        usage.extend(
            crate::usage_adapter::load_turn_usage_in(transaction, &turn.id.to_string())
                .map_err(storage)?
                .into_iter()
                .filter(|event| settled.contains(&event.id)),
        );
    }
    let companion_effects = crate::sync::companion_sync_adapter::load_message_effects(
        transaction,
        conversation_id,
        message_id,
    )?;
    Ok(Some(SyncConversationMessage {
        message: backup,
        turns,
        usage,
        companion_effects,
    }))
}

fn exists(
    transaction: &Transaction<'_>,
    sql: &str,
    values: impl rusqlite::Params,
) -> Result<bool, ConversationRepositoryError> {
    transaction
        .query_row(sql, values, |row| row.get(0))
        .map_err(storage)
}

fn require_references(
    transaction: &Transaction<'_>,
    incoming: &SyncConversationMessage,
) -> Result<(), ConversationRepositoryError> {
    let backup = &incoming.message;
    let parts = backup
        .revisions
        .iter()
        .map(|revision| &revision.parts)
        .chain(backup.candidates.iter().map(|candidate| &candidate.parts));
    for parts in parts {
        for (_, asset, _) in history::media_parts(parts)? {
            if !exists(
                transaction,
                "SELECT EXISTS(SELECT 1 FROM media_assets WHERE id = ?1)",
                [asset],
            )? {
                return Err(ConversationRepositoryError::NotFound);
            }
        }
    }
    let message = &backup.message;
    let participants = message
        .author_participant_id
        .into_iter()
        .chain(
            backup
                .candidates
                .iter()
                .map(|candidate| candidate.author_participant_id),
        )
        .chain(incoming.turns.iter().flat_map(|turn| {
            turn.forced_speaker.into_iter().chain(
                turn.selected_speaker
                    .as_ref()
                    .map(|speaker| speaker.participant_id),
            )
        }))
        .collect::<BTreeSet<_>>();
    if names_another_speaker(transaction, message.conversation_id, &participants)? {
        return Err(ConversationRepositoryError::NotFound);
    }
    for participant in participants {
        if !exists(
            transaction,
            "SELECT EXISTS(SELECT 1 FROM conversation_participants WHERE conversation_id = ?1 AND id = ?2)",
            params![message.conversation_id.to_string(), participant.to_string()],
        )? {
            return Err(ConversationRepositoryError::NotFound);
        }
    }
    for turn in &incoming.turns {
        for reference in history::turn_model_references(turn) {
            if !exists(
                transaction,
                "SELECT EXISTS(SELECT 1 FROM conversation_snapshot_artifacts WHERE artifact_id = ?1)",
                [reference.artifact_id.to_string()],
            )? {
                return Err(ConversationRepositoryError::NotFound);
            }
        }
    }
    Ok(())
}

fn invalid_message() -> ConversationRepositoryError {
    ConversationRepositoryError::Invalid(lettuce_conversations::ValidationError::InvalidValue {
        field: "sync.message",
    })
}

/// Merges a synced message. Revisions, candidates and their turns are
/// unioned, the render pointer, author and flags follow the incoming
/// snapshot, and a tombstone is never lifted. A new message takes the next
/// local timeline ordinal and becomes its branch head when it extends the
/// current head. Anything it depends on that has not arrived yet reports
/// `NotFound`.
pub(crate) fn sync_merge_conversation_message(
    transaction: &Transaction<'_>,
    incoming: &SyncConversationMessage,
) -> Result<(), ConversationRepositoryError> {
    let message = &incoming.message.message;
    let conversation_id = message.conversation_id;
    let kind: Option<String> = transaction
        .query_row(
            "SELECT kind FROM conversations WHERE id = ?1",
            [conversation_id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage)?;
    let Some(kind) = kind else {
        return Err(ConversationRepositoryError::NotFound);
    };
    for turn in &incoming.turns {
        turn.validate(kind == "group")
            .map_err(ConversationRepositoryError::Invalid)?;
        if turn.conversation_id != conversation_id || !terminal(turn.status) {
            return Err(invalid_message());
        }
    }
    let local = sync_load_conversation_message(transaction, conversation_id, message.id)?;
    if local.as_ref() == Some(incoming) {
        return Ok(());
    }
    require_references(transaction, incoming)?;
    let evidence = history::Evidence::usage_only(&incoming.usage);
    let exists_locally = exists(
        transaction,
        "SELECT EXISTS(SELECT 1 FROM conversation_messages WHERE conversation_id = ?1 AND id = ?2)",
        params![conversation_id.to_string(), message.id.to_string()],
    )?;
    if exists_locally {
        let Some(local) = local else {
            return Err(ConversationRepositoryError::NotFound);
        };
        merge_message(transaction, incoming, &local, &evidence)?;
        refresh_copies(transaction, conversation_id, message.id)?;
    } else {
        insert_synced_message(transaction, incoming, &evidence)?;
    }
    crate::sync::companion_sync_adapter::replace_message_effects(
        transaction,
        conversation_id,
        message.id,
        &incoming.companion_effects,
    )?;
    history::insert_turn_snapshot_refs(transaction, conversation_id, &incoming.turns, &[])?;
    let tombstoned = exists(
        transaction,
        "SELECT EXISTS(SELECT 1 FROM conversation_messages WHERE conversation_id = ?1 AND id = ?2 AND visibility = 'tombstoned')",
        params![conversation_id.to_string(), message.id.to_string()],
    )?;
    if tombstoned {
        crate::conversation::conversation_mutations::retreat_branch_head(
            transaction,
            conversation_id,
            message.branch_id,
            incoming.message.message.updated_at,
        )?;
    }
    let backup = &incoming.message;
    for revision in &backup.revisions {
        let historical = tombstoned || backup.historical_media_revision_ids.contains(&revision.id);
        transaction
            .execute(
                "UPDATE revision_media_refs SET state = ?3 WHERE conversation_id = ?1 AND message_revision_id = ?2",
                params![
                    conversation_id.to_string(),
                    revision.id.to_string(),
                    if historical { "historical" } else { "active" },
                ],
            )
            .map_err(storage)?;
    }
    for candidate in &backup.candidates {
        let historical = tombstoned
            || backup
                .historical_media_candidate_ids
                .contains(&candidate.id);
        transaction
            .execute(
                "UPDATE candidate_media_refs SET state = ?3 WHERE conversation_id = ?1 AND candidate_id = ?2",
                params![
                    conversation_id.to_string(),
                    candidate.id.to_string(),
                    if historical { "historical" } else { "active" },
                ],
            )
            .map_err(storage)?;
    }
    transaction
        .execute(
            "UPDATE conversations SET revision = revision + 1 WHERE id = ?1",
            [conversation_id.to_string()],
        )
        .map_err(storage)?;
    Ok(())
}

fn insert_synced_message(
    transaction: &Transaction<'_>,
    incoming: &SyncConversationMessage,
    evidence: &history::Evidence<'_>,
) -> Result<(), ConversationRepositoryError> {
    let message = &incoming.message.message;
    let conversation_id = message.conversation_id;
    if incoming.message.initial_origin.is_some() {
        return Err(ConversationRepositoryError::NotFound);
    }
    let branch: Option<(Option<String>, Option<String>)> = transaction
        .query_row(
            "SELECT head_message_id, fork_message_id FROM conversation_branches WHERE conversation_id = ?1 AND id = ?2",
            params![conversation_id.to_string(), message.branch_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(storage)?;
    let Some((head, fork)) = branch else {
        return Err(ConversationRepositoryError::NotFound);
    };
    let head = head
        .map(|id| id.parse::<MessageId>())
        .transpose()
        .map_err(storage)?;
    let fork = fork
        .map(|id| id.parse::<MessageId>())
        .transpose()
        .map_err(storage)?;
    if let Some(parent) = message.parent_message_id
        && !exists(
            transaction,
            "SELECT EXISTS(SELECT 1 FROM conversation_messages WHERE conversation_id = ?1 AND id = ?2)",
            params![conversation_id.to_string(), parent.to_string()],
        )?
    {
        return Err(ConversationRepositoryError::NotFound);
    }
    let next: i64 = transaction
        .query_row(
            "SELECT next_timeline_ordinal FROM conversations WHERE id = ?1",
            [conversation_id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage)?;
    let mut backup = incoming.message.clone();
    backup.timeline_ordinal = u64::try_from(next).map_err(storage)?;
    for (index, revision) in backup.revisions.iter_mut().enumerate() {
        revision.sequence = Revision::new(u64::try_from(index).map_err(storage)? + 1);
    }
    for (index, candidate) in backup.candidates.iter_mut().enumerate() {
        candidate.ordinal = u16::try_from(index).map_err(storage)?;
    }
    let continued = incoming.turns.iter().find_map(|turn| match turn.input {
        GenerationInput::ExistingHead { head_message_id }
            if matches!(turn.target, GenerationTarget::NewAssistant { .. }) =>
        {
            Some(head_message_id)
        }
        _ => None,
    });
    if continued.is_some() {
        history::set_branch_head(transaction, conversation_id, message.branch_id, continued)?;
    }
    let turns = incoming.turns.iter().collect::<Vec<_>>();
    history::insert_message_with_turns(transaction, &backup, &turns, evidence)?;
    let extends =
        head == message.parent_message_id || (head.is_none() && message.parent_message_id == fork);
    history::set_branch_head(
        transaction,
        conversation_id,
        message.branch_id,
        if extends { Some(message.id) } else { head },
    )?;
    transaction
        .execute(
            "UPDATE conversations SET next_timeline_ordinal = ?1 WHERE id = ?2",
            params![next + 1, conversation_id.to_string()],
        )
        .map_err(storage)?;
    if !extends {
        settle_concurrent_message(transaction, message, head)?;
    }
    Ok(())
}

/// Takes the incoming content of a revision or candidate both devices hold
/// with other contents, as after separate 2.x edits of a migrated message.
fn replace_parts(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    (table, media_table, media_owner): (&str, &str, &str),
    id: &str,
    parts: &[MessagePart],
    created_at: TimestampMillis,
) -> Result<(), ConversationRepositoryError> {
    let conversation_id = conversation_id.to_string();
    transaction
        .execute(
            &format!("UPDATE {table} SET parts_json = ?3 WHERE conversation_id = ?1 AND id = ?2"),
            params![conversation_id, id, slice::encode(&parts)?],
        )
        .map_err(storage)?;
    transaction
        .execute(
            &format!("DELETE FROM {media_table} WHERE conversation_id = ?1 AND {media_owner} = ?2"),
            params![conversation_id, id],
        )
        .map_err(storage)?;
    for (ordinal, asset_id, role) in history::media_parts(parts)? {
        transaction
            .execute(
                &format!("INSERT INTO {media_table} (conversation_id, {media_owner}, part_ordinal, asset_id, media_role, state, created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'active', ?6)"),
                params![conversation_id, id, ordinal, asset_id, role, created_at.get()],
            )
            .map_err(storage)?;
    }
    Ok(())
}

/// Merges a message both devices hold. The local parent stays when they
/// disagree on it, as after one of them deleted the message in between.
fn merge_message(
    transaction: &Transaction<'_>,
    incoming: &SyncConversationMessage,
    local: &SyncConversationMessage,
    evidence: &history::Evidence<'_>,
) -> Result<(), ConversationRepositoryError> {
    let message = &incoming.message.message;
    let current = &local.message.message;
    if incoming.message.copied_scene_source != local.message.copied_scene_source
        || message.branch_id != current.branch_id
        || message.role != current.role
        || message.created_at != current.created_at
    {
        return Err(invalid_message());
    }
    let conversation_id = message.conversation_id;
    for turn in &incoming.turns {
        if matches!(turn.target, GenerationTarget::NewAssistant { .. })
            && !local.turns.iter().any(|known| known.id == turn.id)
        {
            return Ok(());
        }
    }
    let (last_sequence, last_ordinal): (i64, i64) = transaction
        .query_row(
            "SELECT (SELECT COALESCE(max(sequence), 0) FROM conversation_message_revisions WHERE conversation_id = ?1 AND message_id = ?2), (SELECT COALESCE(max(ordinal), -1) FROM conversation_message_candidates WHERE conversation_id = ?1 AND message_id = ?2)",
            params![conversation_id.to_string(), message.id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(storage)?;
    let known_candidates = local
        .message
        .candidates
        .iter()
        .map(|candidate| candidate.id)
        .collect::<Vec<_>>();
    let mut numbered = incoming.message.clone();
    let mut ordinal = last_ordinal;
    for candidate in &mut numbered.candidates {
        if !known_candidates.contains(&candidate.id) {
            ordinal += 1;
            candidate.ordinal = u16::try_from(ordinal).map_err(storage)?;
        }
    }
    let mut sequence = u64::try_from(last_sequence).map_err(storage)?;
    for turn in &incoming.turns {
        let present = exists(
            transaction,
            "SELECT EXISTS(SELECT 1 FROM conversation_turns WHERE conversation_id = ?1 AND id = ?2)",
            params![conversation_id.to_string(), turn.id.to_string()],
        )?;
        if present {
            continue;
        }
        if matches!(turn.target, GenerationTarget::NewAssistant { .. }) {
            return Err(invalid_message());
        }
        history::insert_turn(transaction, turn)?;
        history::settle_turn(transaction, Some(&numbered), turn, evidence)?;
    }
    for candidate in &incoming.message.candidates {
        let known = local
            .message
            .candidates
            .iter()
            .find(|known| known.id == candidate.id);
        if known.is_some_and(|known| known.parts != candidate.parts) {
            replace_parts(
                transaction,
                conversation_id,
                (
                    "conversation_message_candidates",
                    "candidate_media_refs",
                    "candidate_id",
                ),
                &candidate.id.to_string(),
                &candidate.parts,
                candidate.created_at,
            )?;
        }
    }
    for revision in &incoming.message.revisions {
        let known = local
            .message
            .revisions
            .iter()
            .find(|known| known.id == revision.id);
        if let Some(known) = known {
            if known.parts != revision.parts {
                replace_parts(
                    transaction,
                    conversation_id,
                    (
                        "conversation_message_revisions",
                        "revision_media_refs",
                        "message_revision_id",
                    ),
                    &revision.id.to_string(),
                    &revision.parts,
                    revision.authored_at,
                )?;
            }
        } else {
            sequence += 1;
            history::insert_revision(
                transaction,
                &incoming.message,
                &MessageRevision {
                    sequence: Revision::new(sequence),
                    ..revision.clone()
                },
            )?;
        }
    }
    let (revision_id, candidate_id) = match message.active_render_source {
        MessageRenderSource::Revision(id) => (Some(id.to_string()), None),
        MessageRenderSource::Candidate(id) => (None, Some(id.to_string())),
    };
    let visibility = if current.visibility == MessageVisibility::Tombstoned {
        MessageVisibility::Tombstoned
    } else {
        message.visibility
    };
    transaction
        .execute(
            "UPDATE conversation_messages SET author_participant_id = ?3, active_revision_id = ?4, active_candidate_id = ?5, visibility = ?6, pinned = ?7, scene_edited = ?8, logical_time = ?9, effective_time = ?10, revision = revision + 1 WHERE conversation_id = ?1 AND id = ?2",
            params![
                conversation_id.to_string(),
                message.id.to_string(),
                message.author_participant_id.map(|id| id.to_string()),
                revision_id,
                candidate_id,
                crate::conversation::conversation_mutation_kernel::message_visibility_name(visibility),
                i64::from(message.pinned),
                i64::from(message.scene_edited),
                message.logical_time.get(),
                message.effective_time.get(),
            ],
        )
        .map_err(crate::conversation::conversation_mutation_kernel::map_constraint)?;
    Ok(())
}

pub(crate) fn sync_branch_ids(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare(
            "SELECT conversation_id || ':' || id FROM conversation_branches WHERE parent_branch_id IS NOT NULL ORDER BY conversation_id, created_at, id",
        )?
        .query_map([], |row| row.get(0))?
        .collect()
}

pub(crate) fn sync_branch_id(id: &str) -> Option<(ConversationId, ConversationBranchId)> {
    let (conversation, branch) = id.split_once(':')?;
    Some((conversation.parse().ok()?, branch.parse().ok()?))
}

/// A forked branch in its creation form; its head follows the messages that
/// arrive on it.
pub(crate) fn sync_load_branch(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
) -> Result<Option<ConversationBranch>, ConversationRepositoryError> {
    let exists = exists(
        transaction,
        "SELECT EXISTS(SELECT 1 FROM conversation_branches WHERE conversation_id = ?1 AND id = ?2 AND parent_branch_id IS NOT NULL)",
        params![conversation_id.to_string(), branch_id.to_string()],
    )?;
    if !exists {
        return Ok(None);
    }
    let aggregate = slice::hydrate_conversation(transaction, conversation_id, || {})?;
    Ok(aggregate
        .branches
        .iter()
        .find(|branch| branch.id == branch_id)
        .map(normalized_branch))
}

pub(crate) fn sync_insert_branch(
    transaction: &Transaction<'_>,
    branch: &ConversationBranch,
) -> Result<(), ConversationRepositoryError> {
    let conversation_id = branch.conversation_id.to_string();
    if exists(
        transaction,
        "SELECT EXISTS(SELECT 1 FROM conversation_branches WHERE conversation_id = ?1 AND id = ?2)",
        params![conversation_id, branch.id.to_string()],
    )? {
        let current = sync_load_branch(transaction, branch.conversation_id, branch.id)?
            .ok_or_else(|| ConversationRepositoryError::Storage {
                reason: "sync insert branch: a required value is missing".to_owned(),
            })?;
        if current.parent_branch_id != branch.parent_branch_id
            || current.fork_message_id != branch.fork_message_id
            || current.created_at != branch.created_at
        {
            return Err(ConversationRepositoryError::Conflict);
        }
        branch
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        transaction.execute(
            "UPDATE conversation_branches SET label = ?3, label_updated_at = ?4, status = CASE WHEN status = 'tombstoned' OR ?5 = 'tombstoned' THEN 'tombstoned' ELSE 'active' END, revision = revision + 1, updated_at = max(updated_at, COALESCE(?4, updated_at), ?6) WHERE conversation_id = ?1 AND id = ?2",
            params![
                conversation_id,
                branch.id.to_string(),
                branch.label,
                branch.label_updated_at.map(TimestampMillis::get),
                if branch.status == BranchStatus::Tombstoned { "tombstoned" } else { "active" },
                branch.updated_at.get(),
            ],
        ).map_err(storage)?;
        if branch.status == BranchStatus::Tombstoned || current.status == BranchStatus::Tombstoned {
            crate::purge::purge_branch_memory_in(
                transaction,
                branch.conversation_id,
                branch.id,
                branch.updated_at,
            )
            .map_err(|error| match error {
                crate::purge::PurgeError::Busy => ConversationRepositoryError::Busy,
                _ => ConversationRepositoryError::Storage {
                    reason: "sync insert branch: a stored value is not recognised".to_owned(),
                },
            })?;
            transaction.execute("UPDATE conversations SET active_branch_id = (SELECT id FROM conversation_branches WHERE conversation_id = ?1 AND parent_branch_id IS NULL) WHERE id = ?1 AND active_branch_id = ?2",params![conversation_id,branch.id.to_string()]).map_err(storage)?;
        }
        transaction
            .execute(
                "UPDATE conversations SET revision = revision + 1 WHERE id = ?1",
                [conversation_id],
            )
            .map_err(storage)?;
        return Ok(());
    }
    let (Some(parent), Some(fork)) = (branch.parent_branch_id, branch.fork_message_id) else {
        return Err(invalid_message());
    };
    if !exists(
        transaction,
        "SELECT EXISTS(SELECT 1 FROM conversation_messages WHERE conversation_id = ?1 AND id = ?2 AND branch_id = ?3)",
        params![conversation_id, fork.to_string(), parent.to_string()],
    )? {
        return Err(ConversationRepositoryError::NotFound);
    }
    history::insert_branch(transaction, &normalized_branch(branch))?;
    if branch.status == BranchStatus::Active {
        crate::memory::memory_branch_adapter::create_empty_branch_space_in(
            transaction,
            branch.conversation_id,
            parent,
            branch.id,
        )?;
    }
    transaction
        .execute(
            "UPDATE conversations SET revision = revision + 1 WHERE id = ?1",
            [conversation_id],
        )
        .map_err(storage)?;
    Ok(())
}

type MessageLink = (Option<MessageId>, ConversationBranchId, TimestampMillis);

fn message_link(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    message_id: MessageId,
) -> Result<MessageLink, ConversationRepositoryError> {
    let (parent, branch, created_at): (Option<String>, String, i64) = transaction
        .query_row(
            "SELECT parent_message_id, branch_id, created_at FROM conversation_messages WHERE conversation_id = ?1 AND id = ?2",
            params![conversation_id.to_string(), message_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(storage)?;
    Ok((
        parent.map(|id| id.parse()).transpose().map_err(storage)?,
        branch.parse().map_err(storage)?,
        TimestampMillis::new(created_at),
    ))
}

fn fork_branch_id(conversation_id: ConversationId, first: MessageId) -> ConversationBranchId {
    ConversationBranchId::from_uuid(uuid::Uuid::new_v5(
        &conversation_id.as_uuid(),
        format!("sync-fork:{first}").as_bytes(),
    ))
}

fn fork_copy_id(branch_id: ConversationBranchId, original: MessageId) -> MessageId {
    MessageId::from_uuid(uuid::Uuid::new_v5(
        &branch_id.as_uuid(),
        original.to_string().as_bytes(),
    ))
}

/// The conversation that holds a chain which lost the start of an empty
/// conversation, and its root branch, named after the chain's first message
/// so every device builds the same one.
fn root_fork_ids(
    conversation_id: ConversationId,
    first: MessageId,
) -> (ConversationId, ConversationBranchId) {
    let fork = ConversationId::from_uuid(uuid::Uuid::new_v5(
        &conversation_id.as_uuid(),
        format!("sync-root-fork:{first}").as_bytes(),
    ));
    let branch = ConversationBranchId::from_uuid(uuid::Uuid::new_v5(
        &fork.as_uuid(),
        b"sync-root-fork-branch",
    ));
    (fork, branch)
}

/// Resolves a synced message that does not extend its branch head. When it
/// and the local path answer the same message, the lower message id keeps
/// the path and the other chain is copied, flattened to what it shows, into
/// a fork branch named after the chain's first message, so every device
/// builds the same fork; the user is told when one side is this device's
/// own. Two chains that both start an empty conversation have no message to
/// fork from, so the losing chain is copied into a conversation of its own
/// (the source's participants and settings, titled as a branch). A message
/// that continues a chain already moved to a fork is copied after its
/// parent's nearest copy. Nothing moves while a generation runs.
fn settle_concurrent_message(
    transaction: &Transaction<'_>,
    message: &Message,
    head: Option<MessageId>,
) -> Result<(), ConversationRepositoryError> {
    let conversation_id = message.conversation_id;
    let Some(head) = head else {
        return Ok(());
    };
    if exists(
        transaction,
        "SELECT EXISTS(SELECT 1 FROM conversation_turns WHERE conversation_id = ?1 AND status NOT IN ('succeeded', 'failed', 'cancelled', 'interrupted'))",
        [conversation_id.to_string()],
    )? {
        return Err(ConversationRepositoryError::NotFound);
    }
    let Some(parent) = message.parent_message_id else {
        return settle_concurrent_root(transaction, message, head);
    };
    let mut path = Vec::new();
    let mut cursor = Some(head);
    while let Some(id) = cursor {
        let (next, branch, _) = message_link(transaction, conversation_id, id)?;
        if branch != message.branch_id {
            break;
        }
        path.push((id, next));
        cursor = next;
    }
    if let Some(index) = path.iter().position(|(_, next)| *next == Some(parent)) {
        let contender = path[..=index]
            .iter()
            .rev()
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        let local = authored_locally(transaction, conversation_id, &contender)?;
        if message.id < contender[0] {
            history::set_branch_head(
                transaction,
                conversation_id,
                message.branch_id,
                Some(message.id),
            )?;
            return copy_chain(
                transaction,
                conversation_id,
                parent,
                &contender,
                local.then_some(true),
            );
        }
        return copy_chain(
            transaction,
            conversation_id,
            parent,
            &[message.id],
            local.then_some(false),
        );
    }
    let on_path = |id: MessageId| {
        path.iter().any(|(step, _)| *step == id)
            || path.last().and_then(|(_, next)| *next) == Some(id)
    };
    let mut ancestor = parent;
    loop {
        let (above, branch, _) = message_link(transaction, conversation_id, ancestor)?;
        if branch != message.branch_id {
            return Ok(());
        }
        let fork = fork_branch_id(conversation_id, ancestor);
        let copied_parent = fork_copy_id(fork, parent);
        if exists(
            transaction,
            "SELECT EXISTS(SELECT 1 FROM conversation_messages WHERE conversation_id = ?1 AND id = ?2)",
            params![conversation_id.to_string(), copied_parent.to_string()],
        )? {
            return copy_messages(
                transaction,
                conversation_id,
                fork,
                copied_parent,
                &[message.id],
            );
        }
        match above {
            Some(above) if !on_path(above) => ancestor = above,
            Some(_) => return Ok(()),
            None => {
                let (fork_conversation, fork_branch) = root_fork_ids(conversation_id, ancestor);
                let copied_parent = fork_copy_id(fork_branch, parent);
                if exists(
                    transaction,
                    "SELECT EXISTS(SELECT 1 FROM conversation_messages WHERE conversation_id = ?1 AND id = ?2)",
                    params![fork_conversation.to_string(), copied_parent.to_string()],
                )? {
                    return copy_messages_into(
                        transaction,
                        conversation_id,
                        fork_conversation,
                        fork_branch,
                        Some(copied_parent),
                        &[message.id],
                    );
                }
                return Ok(());
            }
        }
    }
}

/// A synced first message of a conversation whose path already starts with
/// another first message: the lower id keeps the path and the other chain
/// moves to a root fork conversation.
fn settle_concurrent_root(
    transaction: &Transaction<'_>,
    message: &Message,
    head: MessageId,
) -> Result<(), ConversationRepositoryError> {
    let conversation_id = message.conversation_id;
    let mut contender = Vec::new();
    let mut cursor = Some(head);
    while let Some(id) = cursor {
        let (next, branch, _) = message_link(transaction, conversation_id, id)?;
        if branch != message.branch_id {
            return Ok(());
        }
        contender.push(id);
        cursor = next;
    }
    contender.reverse();
    let Some(first) = contender.first().copied() else {
        return Ok(());
    };
    if exists(
        transaction,
        "SELECT EXISTS(SELECT 1 FROM conversation_initial_message_origins WHERE conversation_id = ?1 AND message_id = ?2)",
        params![conversation_id.to_string(), first.to_string()],
    )? {
        return Ok(());
    }
    let local = authored_locally(transaction, conversation_id, &contender)?;
    if message.id < first {
        history::set_branch_head(
            transaction,
            conversation_id,
            message.branch_id,
            Some(message.id),
        )?;
        return copy_root_chain(
            transaction,
            conversation_id,
            &contender,
            local.then_some(true),
        );
    }
    copy_root_chain(
        transaction,
        conversation_id,
        &[message.id],
        local.then_some(false),
    )
}

/// Copies a chain that lost the start of a conversation into its root fork
/// conversation, creating that conversation from the source's root (same
/// participants, settings and memory binding, no initial messages).
fn copy_root_chain(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    chain: &[MessageId],
    notice: Option<bool>,
) -> Result<(), ConversationRepositoryError> {
    let Some(first) = chain.first().copied() else {
        return Ok(());
    };
    let (fork_conversation, fork_branch) = root_fork_ids(conversation_id, first);
    if !exists(
        transaction,
        "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?1)",
        [fork_conversation.to_string()],
    )? {
        let source = sync_load_conversation_root(transaction, &conversation_id.to_string())?
            .ok_or(ConversationRepositoryError::NotFound)?;
        let mut conversation = Conversation {
            id: fork_conversation,
            active_branch_id: fork_branch,
            title: format!("{} (branch)", source.conversation.title),
            ..source.conversation.clone()
        };
        if conversation.validate().is_err() {
            conversation.title.clone_from(&source.conversation.title);
        }
        sync_replace_conversation_root(
            transaction,
            &SyncConversationRoot {
                conversation,
                root_branch: ConversationBranch {
                    label: None,
                    label_updated_at: None,
                    id: fork_branch,
                    conversation_id: fork_conversation,
                    ..source.root_branch
                },
                memory: source.memory,
                initial_messages: Vec::new(),
            },
        )?;
    }
    if let Some(holds_local) = notice {
        transaction
            .execute(
                "INSERT OR IGNORE INTO sync_conversation_forks (conversation_id, branch_id, holds_local, detected_at) VALUES (?1, ?2, ?3, ?4)",
                params![
                    fork_conversation.to_string(),
                    fork_branch.to_string(),
                    i64::from(holds_local),
                    TimestampMillis::now().map_err(storage)?.get(),
                ],
            )
            .map_err(storage)?;
    }
    copy_messages_into(
        transaction,
        conversation_id,
        fork_conversation,
        fork_branch,
        None,
        chain,
    )
}

/// Shows the losing version of a message two devices changed concurrently as
/// a fork: a branch from the message's parent holding a copy of the message
/// with that content, flagged for the user to choose like a synced fork.
/// Returns whether a fork was written; a message that is missing or has no
/// parent to fork from gets none.
pub(crate) fn fork_losing_message_version(
    transaction: &Transaction<'_>,
    message_id: MessageId,
    conflict_key: &str,
    content: &str,
    detected_at: TimestampMillis,
) -> Result<bool, ConversationRepositoryError> {
    let located = transaction
        .query_row(
            "SELECT conversation_id FROM conversation_messages WHERE id = ?1",
            [message_id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(storage)?;
    let Some(conversation_id) = located else {
        return Ok(false);
    };
    let conversation_id: ConversationId = conversation_id.parse().map_err(storage)?;
    let (Some(parent), branch_id, _) = message_link(transaction, conversation_id, message_id)?
    else {
        return Ok(false);
    };
    let copy_id = MessageId::from_uuid(uuid::Uuid::new_v5(
        &message_id.as_uuid(),
        format!("legacy-conflict:{conflict_key}").as_bytes(),
    ));
    let fork = fork_branch_id(conversation_id, copy_id);
    if exists(
        transaction,
        "SELECT EXISTS(SELECT 1 FROM conversation_messages WHERE conversation_id = ?1 AND id = ?2)",
        params![conversation_id.to_string(), copy_id.to_string()],
    )? {
        return Ok(false);
    }
    let source = crate::backup::backup_adapter::read_conversation_message(
        transaction,
        conversation_id,
        message_id,
    )
    .map_err(storage)?
    .ok_or(ConversationRepositoryError::NotFound)?;
    let parts = vec![lettuce_conversations::MessagePart::Text {
        text: content.to_owned(),
    }];
    let revision = MessageRevision {
        id: lettuce_types::MessageRevisionId::from_uuid(uuid::Uuid::new_v5(
            &copy_id.as_uuid(),
            &slice::encode(&parts)?.into_bytes(),
        )),
        message_id: copy_id,
        sequence: Revision::INITIAL,
        parts,
        authored_at: source.message.created_at,
        source_turn_id: None,
        provider_replay: None,
        supersedes_candidate_id: None,
    };
    history::insert_branch(
        transaction,
        &ConversationBranch {
            label: Some(history::default_branch_label_in(
                transaction,
                conversation_id,
            )?),
            label_updated_at: Some(source.message.created_at),
            id: fork,
            conversation_id,
            parent_branch_id: Some(branch_id),
            fork_message_id: Some(parent),
            head_message_id: None,
            status: BranchStatus::Active,
            revision: Revision::INITIAL,
            created_at: source.message.created_at,
            updated_at: source.message.created_at,
        },
    )?;
    crate::memory::memory_branch_adapter::seed_branch_space_in(
        transaction,
        conversation_id,
        branch_id,
        fork,
        parent,
        true,
    )?;
    let next: i64 = transaction
        .query_row(
            "SELECT next_timeline_ordinal FROM conversations WHERE id = ?1",
            [conversation_id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage)?;
    history::insert_message_with_turns(
        transaction,
        &BackupMessage {
            message: Message {
                id: copy_id,
                branch_id: fork,
                parent_message_id: Some(parent),
                active_render_source: MessageRenderSource::Revision(revision.id),
                revision: Revision::INITIAL,
                updated_at: source.message.created_at,
                ..source.message.clone()
            },
            timeline_ordinal: u64::try_from(next).map_err(storage)?,
            initial_origin: None,
            copied_scene_source: None,
            revisions: vec![revision],
            candidates: Vec::new(),
            historical_media_revision_ids: Vec::new(),
            historical_media_candidate_ids: Vec::new(),
        },
        &[],
        &history::Evidence::usage_only(&[]),
    )?;
    transaction
        .execute(
            "UPDATE conversations SET next_timeline_ordinal = ?1 WHERE id = ?2",
            params![next + 1, conversation_id.to_string()],
        )
        .map_err(storage)?;
    history::set_branch_head(transaction, conversation_id, fork, Some(copy_id))?;
    transaction
        .execute(
            "INSERT OR IGNORE INTO sync_conversation_forks (conversation_id, branch_id, holds_local, detected_at) VALUES (?1, ?2, 0, ?3)",
            params![conversation_id.to_string(), fork.to_string(), detected_at.get()],
        )
        .map_err(storage)?;
    Ok(true)
}

fn authored_locally(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    messages: &[MessageId],
) -> Result<bool, ConversationRepositoryError> {
    for message in messages {
        if exists(
            transaction,
            "SELECT EXISTS(SELECT 1 FROM sync_changes change JOIN sync_local_state local ON local.device_id = change.origin_device_id WHERE change.entity_kind = 'conversation_message' AND change.operation = 'insert' AND change.entity_id = ?1)",
            [format!("{conversation_id}:{message}")],
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Copies a chain into its fork. `notice` records the fork for the user
/// (whether it holds this device's former path) when either side is this
/// device's own.
fn copy_chain(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    fork_point: MessageId,
    chain: &[MessageId],
    notice: Option<bool>,
) -> Result<(), ConversationRepositoryError> {
    let Some(first) = chain.first().copied() else {
        return Ok(());
    };
    let fork = fork_branch_id(conversation_id, first);
    let (_, fork_point_branch, _) = message_link(transaction, conversation_id, fork_point)?;
    let (_, _, created_at) = message_link(transaction, conversation_id, first)?;
    let branch = ConversationBranch {
        label: Some(history::default_branch_label_in(
            transaction,
            conversation_id,
        )?),
        label_updated_at: Some(created_at),
        id: fork,
        conversation_id,
        parent_branch_id: Some(fork_point_branch),
        fork_message_id: Some(fork_point),
        head_message_id: None,
        status: BranchStatus::Active,
        revision: Revision::INITIAL,
        created_at,
        updated_at: created_at,
    };
    if !exists(
        transaction,
        "SELECT EXISTS(SELECT 1 FROM conversation_branches WHERE conversation_id = ?1 AND id = ?2)",
        params![conversation_id.to_string(), fork.to_string()],
    )? {
        history::insert_branch(transaction, &branch)?;
        crate::memory::memory_branch_adapter::seed_branch_space_in(
            transaction,
            conversation_id,
            fork_point_branch,
            fork,
            fork_point,
            true,
        )?;
    }
    if let Some(holds_local) = notice {
        transaction
            .execute(
                "INSERT OR IGNORE INTO sync_conversation_forks (conversation_id, branch_id, holds_local, detected_at) VALUES (?1, ?2, ?3, ?4)",
                params![
                    conversation_id.to_string(),
                    fork.to_string(),
                    i64::from(holds_local),
                    TimestampMillis::now().map_err(storage)?.get(),
                ],
            )
            .map_err(storage)?;
    }
    copy_messages(transaction, conversation_id, fork, fork_point, chain)
}

/// What a copy shows: the original's rendered parts as one revision whose id
/// derives from the content, so devices that copied the same content agree.
fn flattened_revision(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    original: MessageId,
    copy_id: MessageId,
) -> Result<(BackupMessage, MessageRevision), ConversationRepositoryError> {
    let source = crate::backup::backup_adapter::read_conversation_message(
        transaction,
        conversation_id,
        original,
    )
    .map_err(storage)?
    .ok_or(ConversationRepositoryError::NotFound)?;
    let parts = match source.message.active_render_source {
        MessageRenderSource::Revision(id) => source
            .revisions
            .iter()
            .find(|revision| revision.id == id)
            .map(|revision| revision.parts.clone()),
        MessageRenderSource::Candidate(id) => source
            .candidates
            .iter()
            .find(|candidate| candidate.id == id)
            .map(|candidate| candidate.parts.clone()),
    }
    .ok_or_else(|| ConversationRepositoryError::Storage {
        reason: "flattened revision: a required value is missing".to_owned(),
    })?;
    let revision = MessageRevision {
        id: lettuce_types::MessageRevisionId::from_uuid(uuid::Uuid::new_v5(
            &copy_id.as_uuid(),
            &slice::encode(&parts)?.into_bytes(),
        )),
        message_id: copy_id,
        sequence: Revision::INITIAL,
        parts,
        authored_at: source.message.created_at,
        source_turn_id: None,
        provider_replay: None,
        supersedes_candidate_id: None,
    };
    Ok((source, revision))
}

fn settle_copy_media(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    copy_id: MessageId,
) -> Result<(), ConversationRepositoryError> {
    transaction
        .execute(
            "UPDATE revision_media_refs SET state = CASE WHEN EXISTS(SELECT 1 FROM conversation_messages message WHERE message.conversation_id = ?1 AND message.id = ?2 AND message.visibility <> 'tombstoned' AND message.active_revision_id = revision_media_refs.message_revision_id) THEN 'active' ELSE 'historical' END WHERE conversation_id = ?1 AND message_revision_id IN (SELECT id FROM conversation_message_revisions WHERE conversation_id = ?1 AND message_id = ?2)",
            params![conversation_id.to_string(), copy_id.to_string()],
        )
        .map_err(storage)?;
    Ok(())
}

fn copy_messages(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    fork: ConversationBranchId,
    parent: MessageId,
    chain: &[MessageId],
) -> Result<(), ConversationRepositoryError> {
    copy_messages_into(
        transaction,
        conversation_id,
        conversation_id,
        fork,
        Some(parent),
        chain,
    )
}

/// Copies originals of `conversation_id` into branch `fork` of `target`, the
/// first after `parent` (at the start of the branch when `None`).
fn copy_messages_into(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    target: ConversationId,
    fork: ConversationBranchId,
    mut parent: Option<MessageId>,
    chain: &[MessageId],
) -> Result<(), ConversationRepositoryError> {
    for original in chain {
        let copy_id = fork_copy_id(fork, *original);
        if !exists(
            transaction,
            "SELECT EXISTS(SELECT 1 FROM conversation_messages WHERE conversation_id = ?1 AND id = ?2)",
            params![target.to_string(), copy_id.to_string()],
        )? {
            let (source, revision) =
                flattened_revision(transaction, conversation_id, *original, copy_id)?;
            let next: i64 = transaction
                .query_row(
                    "SELECT next_timeline_ordinal FROM conversations WHERE id = ?1",
                    [target.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage)?;
            let backup = BackupMessage {
                message: Message {
                    id: copy_id,
                    conversation_id: target,
                    branch_id: fork,
                    parent_message_id: parent,
                    active_render_source: MessageRenderSource::Revision(revision.id),
                    revision: Revision::INITIAL,
                    updated_at: source.message.created_at,
                    ..source.message.clone()
                },
                timeline_ordinal: u64::try_from(next).map_err(storage)?,
                initial_origin: None,
                copied_scene_source: None,
                revisions: vec![revision],
                candidates: Vec::new(),
                historical_media_revision_ids: Vec::new(),
                historical_media_candidate_ids: Vec::new(),
            };
            history::insert_message_with_turns(
                transaction,
                &backup,
                &[],
                &history::Evidence::usage_only(&[]),
            )?;
            settle_copy_media(transaction, target, copy_id)?;
            transaction
                .execute(
                    "UPDATE conversations SET next_timeline_ordinal = ?1 WHERE id = ?2",
                    params![next + 1, target.to_string()],
                )
                .map_err(storage)?;
        }
        transaction
            .execute(
                "UPDATE conversation_branches SET head_message_id = ?1 WHERE conversation_id = ?2 AND id = ?3 AND (head_message_id IS NULL OR head_message_id = ?4)",
                params![
                    copy_id.to_string(),
                    target.to_string(),
                    fork.to_string(),
                    parent.map(|id| id.to_string()),
                ],
            )
            .map_err(storage)?;
        parent = Some(copy_id);
    }
    Ok(())
}

/// Brings every fork copy of a merged original (in a fork branch or a root
/// fork conversation) to what the original now shows, with its flags; a
/// copy's tombstone is never lifted.
fn refresh_copies(
    transaction: &Transaction<'_>,
    conversation_id: ConversationId,
    original: MessageId,
) -> Result<(), ConversationRepositoryError> {
    let branches = transaction
        .prepare("SELECT id FROM conversation_branches WHERE conversation_id = ?1 AND parent_branch_id IS NOT NULL")
        .and_then(|mut statement| {
            statement
                .query_map([conversation_id.to_string()], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(storage)?;
    let mut targets = branches
        .iter()
        .map(|branch| Ok((conversation_id, branch.parse().map_err(storage)?)))
        .collect::<Result<Vec<(ConversationId, ConversationBranchId)>, ConversationRepositoryError>>()?;
    let mut root = original;
    while let (Some(parent), _, _) = message_link(transaction, conversation_id, root)? {
        root = parent;
    }
    targets.push(root_fork_ids(conversation_id, root));
    for (target, branch) in targets {
        let copy_id = fork_copy_id(branch, original);
        let Some(copy) =
            crate::backup::backup_adapter::read_conversation_message(transaction, target, copy_id)
                .map_err(storage)?
        else {
            continue;
        };
        let (source, revision) =
            flattened_revision(transaction, conversation_id, original, copy_id)?;
        if !copy.revisions.iter().any(|known| known.id == revision.id) {
            let last: i64 = transaction
                .query_row(
                    "SELECT COALESCE(max(sequence), 0) FROM conversation_message_revisions WHERE conversation_id = ?1 AND message_id = ?2",
                    params![target.to_string(), copy_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage)?;
            history::insert_revision(
                transaction,
                &copy,
                &MessageRevision {
                    sequence: Revision::new(u64::try_from(last).map_err(storage)? + 1),
                    ..revision.clone()
                },
            )?;
        }
        let visibility = if copy.message.visibility == MessageVisibility::Tombstoned {
            MessageVisibility::Tombstoned
        } else {
            source.message.visibility
        };
        transaction
            .execute(
                "UPDATE conversation_messages SET active_revision_id = ?3, active_candidate_id = NULL, visibility = ?4, pinned = ?5, author_participant_id = ?6, revision = revision + 1 WHERE conversation_id = ?1 AND id = ?2",
                params![
                    target.to_string(),
                    copy_id.to_string(),
                    revision.id.to_string(),
                    crate::conversation::conversation_mutation_kernel::message_visibility_name(visibility),
                    i64::from(source.message.pinned),
                    source.message.author_participant_id.map(|id| id.to_string()),
                ],
            )
            .map_err(crate::conversation::conversation_mutation_kernel::map_constraint)?;
        settle_copy_media(transaction, target, copy_id)?;
    }
    Ok(())
}

/// Marks conversations whose messages were all journaled by this scan; those
/// with a message it had to skip (deferred or mid-generation) stay pending.
pub(crate) fn mark_messages_scanned(
    transaction: &Transaction<'_>,
    scanned: &[String],
    skipped: &[String],
) -> rusqlite::Result<()> {
    let pending = skipped
        .iter()
        .filter_map(|id| id.split_once(':').map(|(conversation, _)| conversation))
        .collect::<std::collections::HashSet<_>>();
    let mut done = scanned
        .iter()
        .filter_map(|id| id.split_once(':').map(|(conversation, _)| conversation))
        .filter(|conversation| !pending.contains(conversation))
        .collect::<Vec<_>>();
    done.dedup();
    for conversation in done {
        transaction.execute(
            "INSERT INTO sync_conversation_marks (conversation_id, changed, scanned) VALUES (?1, 0, 0)
             ON CONFLICT(conversation_id) DO UPDATE SET scanned = changed",
            [conversation],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lettuce_conversations::{BranchStatus, ConversationBranch};
    use lettuce_types::{ConversationBranchId, Revision, TimestampMillis};
    use rusqlite::TransactionBehavior;

    #[test]
    fn a_peer_only_speaker_keeps_an_author_without_changing_the_launch_cast() {
        use crate::backup::restore_writer::tests::launch_group;
        use lettuce_conversations::ConversationKind;
        use lettuce_types::CharacterId;
        let database = crate::Database::open_in_memory().expect("database");
        let first = CharacterId::new();
        let second = CharacterId::new();
        let local = launch_group(&database, &[first]);
        let peer = launch_group(&database, &[first, second]);
        let mut connection = database.connection().expect("connection");
        let tx = connection.transaction().expect("transaction");
        let mut incoming = slice::hydrate_conversation(&tx, peer.conversation_id, || {})
            .expect("peer")
            .conversation;
        incoming.id = local.conversation_id;
        incoming.participants[0].id = local.user;
        incoming.participants[1].id = local.cast[&first];
        let ConversationKind::Group(details) = &mut incoming.kind else {
            panic!("group")
        };
        details.initial_participant_policy.members[0].participant_id = local.cast[&first];
        for incoming_wins in [false, true] {
            assert!(sync_group_participants(&tx, &incoming, incoming_wins).expect("merge"));
            let saved = slice::hydrate_conversation(&tx, local.conversation_id, || {})
                .expect("local")
                .conversation;
            let ConversationKind::Group(group) = saved.kind else {
                panic!("group")
            };
            assert_eq!(group.group.members.len(), 1);
            assert_eq!(saved.participants.len(), 3);
            let added = &saved.participants[2];
            assert_eq!(added.id, peer.cast[&second]);
            assert!(added.enabled);
            assert!(!added.muted);
            assert!(added.snapshot_references().into_iter().all(|reference| {
                exists(
                    &tx,
                    "SELECT EXISTS(SELECT 1 FROM conversation_snapshot_refs WHERE conversation_id = ?1 AND artifact_id = ?2)",
                    params![
                        local.conversation_id.to_string(),
                        reference.artifact_id.to_string()
                    ],
                )
                .expect("reference")
            }));
            assert_eq!(
                added
                    .member_snapshot
                    .as_ref()
                    .expect("member")
                    .character
                    .source_id,
                second
            );
        }
        incoming.participants[1].id = peer.cast[&second];
        incoming.participants[2].id = local.cast[&first];
        assert!(!sync_group_participants(&tx, &incoming, true).expect("conflict"));
        let saved =
            slice::hydrate_conversation(&tx, local.conversation_id, || {}).expect("unchanged");
        assert_eq!(saved.conversation.participants[1].id, local.cast[&first]);
    }

    #[test]
    fn sync_insert_branch_updates_unlabeled_branch_without_null_updated_at() {
        let shared = crate::backup::restore_writer::tests::shared_group_state();
        let conversation_id = shared.conversation_id;
        let fork_message_id = shared.message_id;
        let fork_branch_id = ConversationBranchId::new();
        let mut connection = shared.database.connection().expect("connection");
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("tx");
        let root_branch_id: ConversationBranchId = tx
            .query_row(
                "SELECT active_branch_id FROM conversations WHERE id = ?1",
                [conversation_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .expect("active branch")
            .parse()
            .expect("branch id");

        let mut branch = ConversationBranch {
            id: fork_branch_id,
            conversation_id,
            parent_branch_id: Some(root_branch_id),
            fork_message_id: Some(fork_message_id),
            head_message_id: None,
            label: None,
            label_updated_at: None,
            status: BranchStatus::Active,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(20),
            updated_at: TimestampMillis::new(20),
        };
        sync_insert_branch(&tx, &branch).expect("insert unlabeled branch");

        branch.status = BranchStatus::Tombstoned;
        branch.updated_at = TimestampMillis::new(50);
        sync_insert_branch(&tx, &branch)
            .expect("tombstone unlabeled branch without NULL updated_at");

        let (status, updated_at): (String, i64) = tx
            .query_row(
                "SELECT status, updated_at FROM conversation_branches WHERE conversation_id = ?1 AND id = ?2",
                params![conversation_id.to_string(), fork_branch_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("updated branch");
        assert_eq!(status, "tombstoned");
        assert_eq!(updated_at, 50);
    }
}
