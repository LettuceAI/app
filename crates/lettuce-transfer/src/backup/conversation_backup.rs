use std::collections::{BTreeMap, BTreeSet};

use lettuce_conversations::{
    ConversationAggregate, ConversationKind, InitialMessageOrigin, Message, MessageCandidate,
    MessagePart, MessageRenderSource, MessageRevision, MessageRole, SnapshotSelection,
    SnapshotSource, TrustedArtifactDescriptor, conversation_settings_snapshot_references,
    conversation_snapshot_references,
};
use lettuce_types::{MessageId, ReplayArtifactId, SnapshotArtifactId};
use serde::{Deserialize, Serialize};

pub const CONVERSATION_HISTORY_BACKUP_VERSION: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConversationHistoryBackup {
    pub version: u32,
    pub conversations: Vec<BackupConversation>,
    #[serde(default)]
    pub scene_follow_ups: Vec<lettuce_conversations::SceneFollowUp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupConversation {
    pub aggregate: ConversationAggregate,
    pub messages: Vec<BackupMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupMessage {
    pub message: Message,
    pub timeline_ordinal: u64,
    pub initial_origin: Option<InitialMessageOrigin>,
    pub copied_scene_source: Option<lettuce_conversations::ProtectedSnapshotRef>,
    pub revisions: Vec<MessageRevision>,
    pub candidates: Vec<MessageCandidate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub historical_media_revision_ids: Vec<lettuce_types::MessageRevisionId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub historical_media_candidate_ids: Vec<lettuce_types::MessageCandidateId>,
}

impl ConversationHistoryBackup {
    pub fn canonicalize_and_validate(
        &mut self,
        media_asset_ids: &BTreeSet<lettuce_types::AssetId>,
    ) -> Result<(), ConversationHistoryBackupError> {
        if self.version != CONVERSATION_HISTORY_BACKUP_VERSION {
            return Err(ConversationHistoryBackupError::InvalidData {
                reason: "backup version is not the supported version",
            });
        }
        self.conversations
            .sort_by_key(|value| value.aggregate.conversation.id);
        let mut conversation_ids = BTreeSet::new();
        let mut message_ids = BTreeSet::new();
        let mut revision_ids = BTreeSet::new();
        let mut candidate_ids = BTreeSet::new();
        for conversation in &mut self.conversations {
            let conversation_id = conversation.aggregate.conversation.id;
            if !conversation_ids.insert(conversation_id)
                || conversation.aggregate.validate().is_err()
            {
                return Err(ConversationHistoryBackupError::InvalidData {
                    reason: "conversation is duplicated or its aggregate is invalid",
                });
            }
            conversation
                .messages
                .sort_by_key(|value| (value.timeline_ordinal, value.message.id));
            validate_conversation(
                conversation,
                media_asset_ids,
                &mut message_ids,
                &mut revision_ids,
                &mut candidate_ids,
            )?;
        }
        self.scene_follow_ups.sort_by_key(|follow_up| {
            (
                follow_up.conversation_id,
                follow_up.target.kind(),
                follow_up.target.id(),
            )
        });
        let mut targets = BTreeSet::new();
        for follow_up in &self.scene_follow_ups {
            let message = self
                .conversations
                .iter()
                .find(|conversation| {
                    conversation.aggregate.conversation.id == follow_up.conversation_id
                })
                .and_then(|conversation| {
                    conversation
                        .messages
                        .iter()
                        .find(|message| message.message.id == follow_up.message_id)
                })
                .ok_or(ConversationHistoryBackupError::InvalidData {
                    reason: "follow-up references an unknown message",
                })?;
            let valid = match follow_up.target {
                lettuce_conversations::SceneFollowUpTarget::Candidate(id) => message
                    .candidates
                    .iter()
                    .any(|candidate| candidate.id == id),
                lettuce_conversations::SceneFollowUpTarget::StarterRevision(id) => {
                    message.initial_origin.as_ref().is_some_and(|origin| {
                        matches!(origin, InitialMessageOrigin::StarterMessage { .. })
                    }) && message.revisions.iter().any(|revision| revision.id == id)
                }
            };
            if !valid
                || follow_up.prompt.trim().is_empty()
                || follow_up.created_at > follow_up.updated_at
                || !targets.insert((
                    follow_up.conversation_id,
                    follow_up.target.kind(),
                    follow_up.target.id(),
                ))
            {
                return Err(ConversationHistoryBackupError::InvalidData {
                    reason: "follow-up target does not match its message",
                });
            }
        }
        Ok(())
    }

    pub(crate) fn artifact_descriptors(
        &self,
    ) -> Result<Vec<TrustedArtifactDescriptor>, ConversationHistoryBackupError> {
        let mut snapshots = BTreeMap::<SnapshotArtifactId, _>::new();
        let mut replays = BTreeMap::<ReplayArtifactId, _>::new();
        for backup in &self.conversations {
            let conversation = &backup.aggregate.conversation;
            for reference in conversation_snapshot_references(&conversation.kind) {
                insert_snapshot(&mut snapshots, reference)?;
            }
            for participant in &conversation.participants {
                for reference in participant.snapshot_references() {
                    insert_snapshot(&mut snapshots, reference)?;
                }
            }
            if let ConversationKind::Group(details) = &conversation.kind {
                for policy in &details.initial_participant_policy.members {
                    if let SnapshotSelection::Inherited(model)
                    | SnapshotSelection::Explicit(model) = &policy.model_override
                    {
                        insert_snapshot(&mut snapshots, &model.snapshot_ref)?;
                    }
                }
            }
            if let Some(settings) = &conversation.current_settings {
                for reference in conversation_settings_snapshot_references(settings) {
                    insert_snapshot(&mut snapshots, reference)?;
                }
            }
            for message in &backup.messages {
                if let Some(origin) = &message.initial_origin {
                    let reference = match origin {
                        InitialMessageOrigin::SelectedScene { snapshot_ref }
                        | InitialMessageOrigin::StarterMessage { snapshot_ref, .. } => snapshot_ref,
                    };
                    insert_snapshot(&mut snapshots, reference)?;
                }
                if let Some(reference) = &message.copied_scene_source {
                    insert_snapshot(&mut snapshots, reference)?;
                }
                for revision in &message.revisions {
                    if let Some(reference) = &revision.provider_replay {
                        insert_replay(&mut replays, reference)?;
                    }
                }
                for candidate in &message.candidates {
                    if let Some(model) = &candidate.model {
                        insert_snapshot(&mut snapshots, &model.snapshot_ref)?;
                    }
                    if let Some(reference) = &candidate.provider_replay {
                        insert_replay(&mut replays, reference)?;
                    }
                }
            }
        }
        Ok(snapshots
            .into_values()
            .map(TrustedArtifactDescriptor::Snapshot)
            .chain(replays.into_values().map(TrustedArtifactDescriptor::Replay))
            .collect())
    }
}

pub(crate) fn insert_snapshot(
    values: &mut BTreeMap<SnapshotArtifactId, lettuce_conversations::ProtectedSnapshotRef>,
    reference: &lettuce_conversations::ProtectedSnapshotRef,
) -> Result<(), ConversationHistoryBackupError> {
    if reference.validate().is_err()
        || values
            .insert(reference.artifact_id, reference.clone())
            .is_some_and(|existing| existing != *reference)
    {
        return Err(ConversationHistoryBackupError::InvalidData {
            reason: "snapshot artifact id maps to two different references",
        });
    }
    Ok(())
}

pub(crate) fn insert_replay(
    values: &mut BTreeMap<ReplayArtifactId, lettuce_conversations::ReplayArtifactRef>,
    reference: &lettuce_conversations::ReplayArtifactRef,
) -> Result<(), ConversationHistoryBackupError> {
    if reference.validate().is_err()
        || values
            .insert(reference.artifact_id, reference.clone())
            .is_some_and(|existing| existing != *reference)
    {
        return Err(ConversationHistoryBackupError::InvalidData {
            reason: "replay artifact id maps to two different references",
        });
    }
    Ok(())
}

fn validate_conversation(
    backup: &mut BackupConversation,
    media_asset_ids: &BTreeSet<lettuce_types::AssetId>,
    all_message_ids: &mut BTreeSet<MessageId>,
    all_revision_ids: &mut BTreeSet<lettuce_types::MessageRevisionId>,
    all_candidate_ids: &mut BTreeSet<lettuce_types::MessageCandidateId>,
) -> Result<(), ConversationHistoryBackupError> {
    let conversation_id = backup.aggregate.conversation.id;
    if let Some(lettuce_conversations::ConversationBackground::Image { asset_id }) = backup
        .aggregate
        .conversation
        .current_settings
        .as_ref()
        .and_then(|settings| settings.background)
        && !media_asset_ids.contains(&asset_id)
    {
        return Err(ConversationHistoryBackupError::InvalidData {
            reason: "conversation background references an unknown media asset",
        });
    }
    let branch_ids = backup
        .aggregate
        .branches
        .iter()
        .map(|branch| branch.id)
        .collect::<BTreeSet<_>>();
    let branches = backup
        .aggregate
        .branches
        .iter()
        .map(|branch| (branch.id, branch))
        .collect::<BTreeMap<_, _>>();
    let participant_ids = backup
        .aggregate
        .conversation
        .participants
        .iter()
        .map(|participant| participant.id)
        .collect::<BTreeSet<_>>();
    let local_messages = backup
        .messages
        .iter()
        .map(|entry| {
            (
                entry.message.id,
                (entry.message.branch_id, entry.timeline_ordinal),
            )
        })
        .collect::<BTreeMap<_, _>>();
    if local_messages.len() != backup.messages.len() {
        return Err(ConversationHistoryBackupError::InvalidData {
            reason: "message count does not match the stored messages",
        });
    }
    for branch in &backup.aggregate.branches {
        if branch.fork_message_id.is_some_and(|id| {
            local_messages
                .get(&id)
                .is_none_or(|(message_branch_id, _)| {
                    Some(*message_branch_id) != branch.parent_branch_id
                })
        }) || branch.head_message_id.is_some_and(|id| {
            local_messages
                .get(&id)
                .is_none_or(|(message_branch_id, _)| *message_branch_id != branch.id)
        }) {
            return Err(ConversationHistoryBackupError::InvalidData {
                reason: "branch references messages that belong to another branch",
            });
        }
    }
    let mut starter_ids = BTreeSet::new();
    let mut scene_origins = 0_usize;
    for (index, entry) in backup.messages.iter_mut().enumerate() {
        let expected_ordinal = u64::try_from(index + 1).map_err(|_| {
            ConversationHistoryBackupError::LimitExceeded {
                reason: "message ordinal exceeds the u64 range",
            }
        })?;
        if entry.timeline_ordinal != expected_ordinal
            || entry.message.conversation_id != conversation_id
            || !branch_ids.contains(&entry.message.branch_id)
            || !all_message_ids.insert(entry.message.id)
            || entry.message.validate().is_err()
            || entry
                .message
                .author_participant_id
                .is_some_and(|id| !participant_ids.contains(&id))
        {
            return Err(ConversationHistoryBackupError::InvalidData {
                reason: "message author is not a conversation participant",
            });
        }
        validate_parent_link(entry, &local_messages, &branches)?;
        validate_initial_origin(entry, &mut starter_ids, &mut scene_origins)?;
        entry.revisions.sort_by_key(|revision| revision.sequence);
        entry.candidates.sort_by_key(|candidate| candidate.ordinal);
        let mut revision_sequences = BTreeSet::new();
        for revision in &entry.revisions {
            if revision.message_id != entry.message.id
                || revision.validate().is_err()
                || !all_revision_ids.insert(revision.id)
                || !revision_sequences.insert(revision.sequence)
                || has_unknown_media(&revision.parts, media_asset_ids)
            {
                return Err(ConversationHistoryBackupError::InvalidData {
                    reason: "message revision is invalid, duplicated or references unknown media",
                });
            }
        }
        let mut candidate_ordinals = BTreeSet::new();
        for candidate in &entry.candidates {
            if candidate.message_id != entry.message.id
                || candidate.validate().is_err()
                || !participant_ids.contains(&candidate.author_participant_id)
                || !all_candidate_ids.insert(candidate.id)
                || !candidate_ordinals.insert(candidate.ordinal)
                || has_unknown_media(&candidate.parts, media_asset_ids)
            {
                return Err(ConversationHistoryBackupError::InvalidData {
                    reason: "message candidate is invalid, duplicated or references unknown media",
                });
            }
        }
        entry.historical_media_revision_ids.sort();
        entry.historical_media_candidate_ids.sort();
        if entry
            .historical_media_revision_ids
            .windows(2)
            .any(|pair| pair[0] == pair[1])
            || entry
                .historical_media_candidate_ids
                .windows(2)
                .any(|pair| pair[0] == pair[1])
            || entry.historical_media_revision_ids.iter().any(|id| {
                entry
                    .revisions
                    .iter()
                    .all(|revision| revision.id != *id || !has_media(&revision.parts))
            })
            || entry.historical_media_candidate_ids.iter().any(|id| {
                entry
                    .candidates
                    .iter()
                    .all(|candidate| candidate.id != *id || !has_media(&candidate.parts))
            })
        {
            return Err(ConversationHistoryBackupError::InvalidData {
                reason: "active selection references media candidates",
            });
        }
        let active_present = match entry.message.active_render_source {
            MessageRenderSource::Revision(id) => {
                entry.revisions.iter().any(|revision| revision.id == id)
            }
            MessageRenderSource::Candidate(id) => {
                entry.candidates.iter().any(|candidate| candidate.id == id)
            }
        };
        if !active_present {
            return Err(ConversationHistoryBackupError::InvalidData {
                reason: "message has no active revision or candidate",
            });
        }
    }
    Ok(())
}

/// Two devices that each started the same empty chat leave it with two first
/// messages once they sync.
fn validate_parent_link(
    entry: &BackupMessage,
    messages: &BTreeMap<MessageId, (lettuce_types::ConversationBranchId, u64)>,
    branches: &BTreeMap<
        lettuce_types::ConversationBranchId,
        &lettuce_conversations::ConversationBranch,
    >,
) -> Result<(), ConversationHistoryBackupError> {
    let branch = branches.get(&entry.message.branch_id).ok_or(
        ConversationHistoryBackupError::InvalidData {
            reason: "message branch is unknown",
        },
    )?;
    let Some(parent_id) = entry.message.parent_message_id else {
        return if branch.parent_branch_id.is_none() {
            Ok(())
        } else {
            Err(ConversationHistoryBackupError::InvalidData {
                reason: "message without a parent is not on a root branch",
            })
        };
    };
    let (parent_branch_id, parent_ordinal) =
        messages
            .get(&parent_id)
            .ok_or(ConversationHistoryBackupError::InvalidData {
                reason: "parent message is unknown",
            })?;
    if *parent_ordinal >= entry.timeline_ordinal {
        return Err(ConversationHistoryBackupError::InvalidData {
            reason: "parent message is not before its child",
        });
    }
    if *parent_branch_id != entry.message.branch_id
        && (branch.parent_branch_id != Some(*parent_branch_id)
            || branch.fork_message_id != Some(parent_id))
    {
        return Err(ConversationHistoryBackupError::InvalidData {
            reason: "branch fork does not match the parent message",
        });
    }
    Ok(())
}

fn validate_initial_origin(
    entry: &BackupMessage,
    starter_ids: &mut BTreeSet<lettuce_types::StarterMessageId>,
    scene_origins: &mut usize,
) -> Result<(), ConversationHistoryBackupError> {
    if let Some(reference) = &entry.copied_scene_source
        && (entry.initial_origin.is_some()
            || entry.message.role != MessageRole::Scene
            || entry.message.author_participant_id.is_some()
            || !matches!(reference.source, SnapshotSource::Scene(_))
            || reference.validate().is_err()
            || !entry.revisions.iter().any(|revision| {
                revision.parts.iter().any(
                    |part| matches!(part, MessagePart::Text { text } if !text.trim().is_empty()),
                )
            }))
    {
        return Err(ConversationHistoryBackupError::InvalidData {
            reason: "initial origin does not match the conversation scene or starter",
        });
    }
    let Some(origin) = &entry.initial_origin else {
        return Ok(());
    };
    match origin {
        InitialMessageOrigin::SelectedScene { snapshot_ref } => {
            *scene_origins += 1;
            if *scene_origins > 1
                || entry.timeline_ordinal != 1
                || entry.message.role != MessageRole::Scene
                || entry.message.author_participant_id.is_some()
                || !matches!(snapshot_ref.source, SnapshotSource::Scene(_))
                || snapshot_ref.validate().is_err()
            {
                return Err(ConversationHistoryBackupError::InvalidData {
                    reason: "scene origin snapshot is not a valid scene snapshot",
                });
            }
        }
        InitialMessageOrigin::StarterMessage {
            snapshot_ref,
            starter_message_id,
        } => {
            if !starter_ids.insert(*starter_message_id)
                || !matches!(
                    entry.message.role,
                    MessageRole::User | MessageRole::Assistant
                )
                || entry.message.author_participant_id.is_none()
                || !matches!(snapshot_ref.source, SnapshotSource::Starter(_))
                || snapshot_ref.validate().is_err()
            {
                return Err(ConversationHistoryBackupError::InvalidData {
                    reason: "starter origin snapshot is not a valid starter snapshot",
                });
            }
        }
    }
    Ok(())
}

fn has_media(parts: &[MessagePart]) -> bool {
    parts
        .iter()
        .any(|part| matches!(part, MessagePart::MediaAsset { .. }))
}

fn has_unknown_media(
    parts: &[MessagePart],
    media_asset_ids: &BTreeSet<lettuce_types::AssetId>,
) -> bool {
    parts.iter().any(|part| match part {
        MessagePart::MediaAsset { asset_id, .. } => !media_asset_ids.contains(asset_id),
        _ => false,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ConversationHistoryBackupError {
    #[error("conversation history backup exceeds its limit: {reason}")]
    LimitExceeded { reason: &'static str },
    #[error("conversation history backup is invalid: {reason}")]
    InvalidData { reason: &'static str },
}
