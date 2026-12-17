use std::collections::{BTreeMap, BTreeSet};

use lettuce_companions::{
    EmotionalState, GroupCompanionCheckpoint, GroupCompanionEffect, GroupCompanionMessageSource,
    GroupMemberRelationship, GroupPersonaRelationship,
};
use lettuce_types::{CharacterId, ConversationId, MessageId, PersonaId, TimestampMillis};
use serde::{Deserialize, Serialize};

/// From version 3 on the state of group chats travels as log rows in `CompanionEffectBackup`; this part stays empty.
pub const GROUP_COMPANION_BACKUP_VERSION: u32 = 3;

pub const GROUP_COMPANION_BACKUP_MIN_VERSION: u32 = 1;

/// The first version whose group chats own the members' relationship to the user, their Souls and memories.
pub const GROUP_COMPANION_BACKUP_CHAT_OWNED_VERSION: u32 = 2;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupCompanionBackup {
    pub version: u32,
    pub checkpoints: Vec<BackupGroupCompanionCheckpoint>,
    /// Only older backups carry these; the app no longer records them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub persona_applications: Vec<BackupGroupCompanionPersonaApplication>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupGroupCompanionCheckpoint {
    pub conversation_id: ConversationId,
    pub message_id: MessageId,
    pub character_id: CharacterId,
    pub source: GroupCompanionMessageSource,
    pub emotional_state: EmotionalState,
    pub member_relationships: Vec<GroupMemberRelationship>,
    #[serde(default)]
    pub persona_relationships: Vec<GroupPersonaRelationship>,
    pub effects: Vec<GroupCompanionEffect>,
    pub created_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupGroupCompanionPersonaApplication {
    pub conversation_id: ConversationId,
    pub message_id: MessageId,
    pub character_id: CharacterId,
    pub persona_key: String,
    pub applied_at: TimestampMillis,
}

impl BackupGroupCompanionCheckpoint {
    #[must_use]
    pub fn to_checkpoint(&self) -> GroupCompanionCheckpoint {
        GroupCompanionCheckpoint {
            message_id: self.message_id,
            character_id: self.character_id,
            source: self.source.clone(),
            emotional_state: self.emotional_state.clone(),
            member_relationships: self.member_relationships.clone(),
            persona_relationships: self.persona_relationships.clone(),
            effects: self.effects.clone(),
            created_at: self.created_at,
        }
    }
}

impl GroupCompanionBackup {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            version: GROUP_COMPANION_BACKUP_VERSION,
            checkpoints: Vec::new(),
            persona_applications: Vec::new(),
        }
    }

    /// Orders the parts of an older backup. A checkpoint that cannot be used is dropped alone; the rest of its chat stays.
    pub fn canonicalize_and_validate(
        &mut self,
        authored: &crate::AuthoredProfileBackup,
        history: &crate::ConversationHistoryBackup,
    ) -> Result<(), GroupCompanionBackupError> {
        if !(GROUP_COMPANION_BACKUP_MIN_VERSION..=GROUP_COMPANION_BACKUP_VERSION)
            .contains(&self.version)
        {
            return Err(GroupCompanionBackupError::InvalidData {
                reason: "backup version is not the supported version",
            });
        }
        if self.version == GROUP_COMPANION_BACKUP_VERSION
            && !(self.checkpoints.is_empty() && self.persona_applications.is_empty())
        {
            return Err(GroupCompanionBackupError::InvalidData {
                reason: "checkpoints are not part of this backup version",
            });
        }
        self.checkpoints
            .sort_by_key(|checkpoint| (checkpoint.message_id, checkpoint.character_id));
        self.persona_applications.sort_by_key(|application| {
            (
                application.conversation_id,
                application.message_id,
                application.character_id,
            )
        });
        let messages = history
            .conversations
            .iter()
            .flat_map(|conversation| {
                conversation
                    .messages
                    .iter()
                    .map(|message| (message.message.id, conversation.aggregate.conversation.id))
            })
            .collect::<BTreeMap<_, _>>();
        let character_ids = authored
            .characters
            .iter()
            .map(|value| value.character.id)
            .collect::<BTreeSet<_>>();
        let mut checkpoint_keys = BTreeSet::new();
        self.checkpoints.retain(|checkpoint| {
            let usable = messages.get(&checkpoint.message_id) == Some(&checkpoint.conversation_id)
                && character_ids.contains(&checkpoint.character_id)
                && checkpoint.to_checkpoint().validate().is_ok()
                && checkpoint_keys.insert((checkpoint.message_id, checkpoint.character_id));
            if !usable {
                tracing::warn!(
                    conversation = %checkpoint.conversation_id,
                    message = %checkpoint.message_id,
                    character = %checkpoint.character_id,
                    "a group checkpoint of a backup cannot be used and is left out"
                );
            }
            usable
        });
        let mut application_keys = BTreeSet::new();
        for application in &self.persona_applications {
            if messages.get(&application.message_id) != Some(&application.conversation_id)
                || !character_ids.contains(&application.character_id)
                || (application.persona_key != "__default__"
                    && application.persona_key.parse::<PersonaId>().is_err())
                || !application_keys.insert((
                    application.message_id,
                    application.character_id,
                    application.persona_key.clone(),
                ))
            {
                return Err(GroupCompanionBackupError::InvalidData {
                    reason: "persona application references an unknown message or character, is duplicated or is invalid",
                });
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GroupCompanionBackupError {
    #[error("group companion backup is invalid: {reason}")]
    InvalidData { reason: &'static str },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_one_backups_without_persona_relationships_still_decode() {
        let conversation_id = ConversationId::new();
        let message_id = MessageId::new();
        let character_id = CharacterId::new();
        let backup: GroupCompanionBackup = serde_json::from_value(serde_json::json!({
            "version": 1,
            "checkpoints": [{
                "conversation_id": conversation_id,
                "message_id": message_id,
                "character_id": character_id,
                "source": { "revision_id": null, "candidate_id": null },
                "emotional_state": {
                    "felt": {}, "expressed": {}, "blocked": {}, "momentum": {},
                    "active_drivers": [], "confidence": 0.5, "updated_at": 1
                },
                "member_relationships": [],
                "effects": [],
                "created_at": 1
            }],
            "persona_applications": [{
                "conversation_id": conversation_id,
                "message_id": message_id,
                "character_id": character_id,
                "persona_key": "__default__",
                "applied_at": 2
            }]
        }))
        .expect("version one backup");

        assert!(backup.checkpoints[0].persona_relationships.is_empty());
        assert_eq!(backup.persona_applications.len(), 1);
        assert!(
            backup.checkpoints[0]
                .to_checkpoint()
                .persona_relationships
                .is_empty()
        );
    }

    #[test]
    fn current_backups_omit_persona_applications() {
        let backup = GroupCompanionBackup::empty();
        let value = serde_json::to_value(&backup).expect("backup");
        assert_eq!(value["version"], 3);
        assert!(value.get("persona_applications").is_none());
        assert_eq!(
            serde_json::from_value::<GroupCompanionBackup>(value).expect("round trip"),
            backup
        );
    }
}
