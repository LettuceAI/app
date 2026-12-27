use lettuce_types::{
    AssetId, CharacterId, CreationProposalId, CreationTurnId, CreationWorkflowId, LorebookEntryId,
    LorebookId, PersonaId, Revision, SceneId, TimestampMillis,
};
use serde::{Deserialize, Serialize};

pub const MAX_CREATION_TEXT_BYTES: usize = lettuce_types::limits::MAX_TEXT_BYTES;
pub const MAX_CREATION_USER_MESSAGE_BYTES: usize = lettuce_types::limits::MAX_TEXT_BYTES;
pub const MAX_CREATION_DRAFT_BYTES: usize = lettuce_types::limits::MAX_DOCUMENT_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreationTargetKind {
    Character,
    Persona,
    Lorebook,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CreationTarget {
    NewCharacter,
    ExistingCharacter { id: CharacterId, revision: Revision },
    NewPersona,
    ExistingPersona { id: PersonaId, revision: Revision },
    NewLorebook,
    ExistingLorebook { id: LorebookId, revision: Revision },
}

impl CreationTarget {
    #[must_use]
    pub const fn kind(&self) -> CreationTargetKind {
        match self {
            Self::NewCharacter | Self::ExistingCharacter { .. } => CreationTargetKind::Character,
            Self::NewPersona | Self::ExistingPersona { .. } => CreationTargetKind::Persona,
            Self::NewLorebook | Self::ExistingLorebook { .. } => CreationTargetKind::Lorebook,
        }
    }

    pub fn validate(&self) -> Result<(), super::CreationProposalError> {
        let revision = match self {
            Self::ExistingCharacter { revision, .. }
            | Self::ExistingPersona { revision, .. }
            | Self::ExistingLorebook { revision, .. } => Some(*revision),
            Self::NewCharacter | Self::NewPersona | Self::NewLorebook => None,
        };
        if revision.is_some_and(|revision| revision.get() == 0) {
            return Err(super::CreationProposalError::InvalidTarget {
                reason: "existing target has a revision of zero",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreationStage {
    Drafting,
    AwaitingReview,
    AwaitingConfirmation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreationScene {
    pub id: SceneId,
    pub content: String,
    pub direction: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreationLorebookEntry {
    pub id: LorebookEntryId,
    pub title: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CreationDraft {
    Character {
        name: Option<String>,
        definition: Option<String>,
        scenes: Vec<CreationScene>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        avatar: Option<AssetId>,
    },
    Persona {
        name: Option<String>,
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        avatar: Option<AssetId>,
    },
    Lorebook {
        name: Option<String>,
        description: Option<String>,
        entries: Vec<CreationLorebookEntry>,
    },
}

impl CreationDraft {
    #[must_use]
    pub const fn kind(&self) -> CreationTargetKind {
        match self {
            Self::Character { .. } => CreationTargetKind::Character,
            Self::Persona { .. } => CreationTargetKind::Persona,
            Self::Lorebook { .. } => CreationTargetKind::Lorebook,
        }
    }

    #[must_use]
    pub const fn avatar(&self) -> Option<AssetId> {
        match self {
            Self::Character { avatar, .. } | Self::Persona { avatar, .. } => *avatar,
            Self::Lorebook { .. } => None,
        }
    }

    pub(crate) fn validate(&self) -> Result<(), super::CreationProposalError> {
        match self {
            Self::Character {
                name,
                definition,
                scenes,
                ..
            } => {
                validate_optional(name)?;
                validate_optional(definition)?;
                for scene in scenes {
                    validate_required(&scene.content)?;
                    validate_optional(&scene.direction)?;
                }
                ensure_unique(scenes.iter().map(|scene| scene.id))?;
            }
            Self::Persona {
                name, description, ..
            } => {
                validate_optional(name)?;
                validate_optional(description)?;
            }
            Self::Lorebook {
                name,
                description,
                entries,
            } => {
                validate_optional(name)?;
                validate_optional(description)?;
                for entry in entries {
                    validate_required(&entry.title)?;
                    validate_required(&entry.content)?;
                }
                ensure_unique(entries.iter().map(|entry| entry.id))?;
            }
        }
        if serde_json::to_vec(self)
            .map_err(|_| super::CreationProposalError::DraftTooLarge {
                reason: "draft could not be serialized to measure its size",
            })?
            .len()
            > MAX_CREATION_DRAFT_BYTES
        {
            return Err(super::CreationProposalError::DraftTooLarge {
                reason: "draft exceeds the byte limit",
            });
        }
        Ok(())
    }
}

fn ensure_unique<T: Ord>(
    values: impl Iterator<Item = T>,
) -> Result<(), super::CreationProposalError> {
    let mut seen = std::collections::BTreeSet::new();
    if values.into_iter().all(|value| seen.insert(value)) {
        Ok(())
    } else {
        Err(super::CreationProposalError::DuplicateDraftIdentity)
    }
}

pub(crate) fn validate_required(value: &str) -> Result<(), super::CreationProposalError> {
    if value.trim().is_empty() {
        return Err(super::CreationProposalError::BlankText {
            reason: "required text is blank",
        });
    }
    if value.len() > MAX_CREATION_TEXT_BYTES {
        return Err(super::CreationProposalError::DraftTooLarge {
            reason: "text exceeds the byte limit",
        });
    }
    Ok(())
}

pub(crate) fn validate_optional(
    value: &Option<String>,
) -> Result<(), super::CreationProposalError> {
    if let Some(value) = value {
        validate_required(value)?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCreationWorkflow {
    pub id: CreationWorkflowId,
    pub initial_proposal_id: CreationProposalId,
    pub target: CreationTarget,
    pub initial_draft: CreationDraft,
    pub now: TimestampMillis,
}

impl NewCreationWorkflow {
    pub fn validate(&self) -> Result<(), super::CreationProposalError> {
        self.target.validate()?;
        self.initial_draft.validate()?;
        if self.target.kind() != self.initial_draft.kind() {
            return Err(super::CreationProposalError::InvalidTarget {
                reason: "target kind does not match the initial draft kind",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreationWorkflow {
    pub id: CreationWorkflowId,
    pub target: CreationTarget,
    pub stage: CreationStage,
    pub current_proposal_id: CreationProposalId,
    pub revision: Revision,
    pub created_at: TimestampMillis,
    pub updated_at: TimestampMillis,
}

/// An image a creator tool call asked for, as backups carry it. Until `asset_id` is set or `failed` is true, `job_id`
/// was still making it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreationGeneratedImage {
    pub call_ordinal: u16,
    pub job_id: Option<lettuce_types::JobId>,
    pub asset_id: Option<AssetId>,
    pub failed: bool,
    pub prompt: String,
    pub source_asset_id: Option<AssetId>,
    pub created_at: TimestampMillis,
}

/// A character or persona the user attached to a message so the creator reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CreationReference {
    Character { id: CharacterId },
    Persona { id: PersonaId },
}

/// Attachments and session metadata carried by a creation turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreationTurnInputs {
    /// This manual edit snapshots the linked library item when resuming a saved session.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resumed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<CreationReference>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<AssetId>,
}

impl CreationTurnInputs {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.resumed && self.references.is_empty() && self.images.is_empty()
    }

    pub fn validate(&self) -> Result<(), super::CreationProposalError> {
        ensure_unique(self.references.iter().map(|reference| match reference {
            CreationReference::Character { id } => (0, id.to_string()),
            CreationReference::Persona { id } => (1, id.to_string()),
        }))?;
        ensure_unique(self.images.iter().copied())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCreationTurn {
    pub id: CreationTurnId,
    pub workflow_id: CreationWorkflowId,
    pub base_proposal_id: CreationProposalId,
    pub user_message: String,
    pub now: TimestampMillis,
}

impl NewCreationTurn {
    pub fn validate(&self) -> Result<(), super::CreationProposalError> {
        if self.user_message.trim().is_empty() {
            return Err(super::CreationProposalError::BlankText {
                reason: "user message is blank",
            });
        }
        if self.user_message.len() > MAX_CREATION_USER_MESSAGE_BYTES {
            return Err(super::CreationProposalError::DraftTooLarge {
                reason: "user message exceeds the byte limit",
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreationTurn {
    pub id: CreationTurnId,
    pub workflow_id: CreationWorkflowId,
    pub ordinal: u32,
    pub base_proposal_id: CreationProposalId,
    pub user_message: String,
    /// The earlier turn this turn regenerates: that turn's reply and draft
    /// changes are discarded and this turn resends its message from the
    /// draft it started from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regenerated_turn_id: Option<CreationTurnId>,
    #[serde(default, skip_serializing_if = "CreationTurnInputs::is_empty")]
    pub inputs: CreationTurnInputs,
    pub created_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedPersonaApply {
    pub workflow_id: CreationWorkflowId,
    pub expected_workflow_revision: Revision,
    pub proposal_id: CreationProposalId,
    pub destination_persona_id: PersonaId,
    pub now: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedPersonaRevisionApply {
    pub workflow_id: CreationWorkflowId,
    pub expected_workflow_revision: Revision,
    pub proposal_id: CreationProposalId,
    pub persona_id: PersonaId,
    pub expected_persona_revision: Revision,
    pub now: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedCharacterApply {
    pub workflow_id: CreationWorkflowId,
    pub expected_workflow_revision: Revision,
    pub proposal_id: CreationProposalId,
    pub destination_character_id: CharacterId,
    pub now: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedCharacterRevisionApply {
    pub workflow_id: CreationWorkflowId,
    pub expected_workflow_revision: Revision,
    pub proposal_id: CreationProposalId,
    pub character_id: CharacterId,
    pub expected_character_revision: Revision,
    pub now: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedLorebookApply {
    pub workflow_id: CreationWorkflowId,
    pub expected_workflow_revision: Revision,
    pub proposal_id: CreationProposalId,
    pub destination_lorebook_id: LorebookId,
    pub now: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedLorebookRevisionApply {
    pub workflow_id: CreationWorkflowId,
    pub expected_workflow_revision: Revision,
    pub proposal_id: CreationProposalId,
    pub lorebook_id: LorebookId,
    pub expected_lorebook_revision: Revision,
    pub now: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreationApplyReceipt {
    pub workflow_id: CreationWorkflowId,
    pub workflow_revision: Revision,
    pub proposal_id: CreationProposalId,
    pub persona_id: PersonaId,
    pub persona_revision: Revision,
    pub applied_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreationCharacterApplyReceipt {
    pub workflow_id: CreationWorkflowId,
    pub workflow_revision: Revision,
    pub proposal_id: CreationProposalId,
    pub character_id: CharacterId,
    pub character_revision: Revision,
    pub applied_at: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreationLorebookApplyReceipt {
    pub workflow_id: CreationWorkflowId,
    pub workflow_revision: Revision,
    pub proposal_id: CreationProposalId,
    pub lorebook_id: LorebookId,
    pub lorebook_name: String,
    pub lorebook_revision: Revision,
    pub applied_at: TimestampMillis,
}
