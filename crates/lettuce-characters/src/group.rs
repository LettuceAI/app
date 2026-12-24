use lettuce_types::{
    AssetId, CharacterId, GroupId, ModelProfileId, PromptDocumentId, Revision, SceneId,
    TimestampMillis,
};
use serde::{Deserialize, Serialize};

use crate::constants::{
    validate_contiguous, validate_name, validate_revision_timestamps, validate_unique,
};
use crate::presentation::ChatAppearanceV1;
use crate::{LifecycleStatus, MemoryPolicy, Selection, SpeakerSelection, ValidationError};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupMember {
    pub character_id: CharacterId,
    pub ordinal: u32,
    pub muted: bool,
    pub model_profile_override: Option<ModelProfileId>,
}

impl GroupMember {
    pub fn validate(&self) -> Result<(), ValidationError> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "GroupProfileRecord")]
pub struct GroupProfile {
    pub id: GroupId,
    pub status: LifecycleStatus,
    pub name: String,
    pub persona: Selection<lettuce_types::PersonaId>,
    pub speaker_selection: SpeakerSelection,
    pub memory_policy: MemoryPolicy,
    pub disable_character_lorebooks: bool,
    /// New chats of the group start with the chat clock on.
    pub time_awareness: bool,
    /// A group turn leaves out the speaker's own scheduled notes; the
    /// group's notes still apply.
    pub disable_character_notes: bool,
    /// Members of the group's chats act as companions.
    pub companion_mode: bool,
    pub group_roleplay_prompt_id: Option<PromptDocumentId>,
    pub presentation: ChatAppearanceV1,
    pub presentation_overrides: Option<std::collections::BTreeSet<String>>,
    pub members: Vec<GroupMember>,
    pub starting_scene_id: Option<SceneId>,
    pub background_asset_id: Option<AssetId>,
    pub revision: Revision,
    pub created_at: TimestampMillis,
    pub updated_at: TimestampMillis,
}

/// The stored shape of [`GroupProfile`]: older documents still carry the two companion memory switches, which are read and dropped.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupProfileRecord {
    id: GroupId,
    status: LifecycleStatus,
    name: String,
    persona: Selection<lettuce_types::PersonaId>,
    speaker_selection: SpeakerSelection,
    memory_policy: MemoryPolicy,
    disable_character_lorebooks: bool,
    #[serde(default)]
    time_awareness: bool,
    #[serde(default)]
    disable_character_notes: bool,
    #[serde(default)]
    companion_mode: bool,
    #[serde(default, rename = "companion_personal_memories")]
    _companion_personal_memories: bool,
    #[serde(default, rename = "companion_memory_write_back")]
    _companion_memory_write_back: bool,
    group_roleplay_prompt_id: Option<PromptDocumentId>,
    presentation: ChatAppearanceV1,
    #[serde(default)]
    presentation_overrides: Option<std::collections::BTreeSet<String>>,
    members: Vec<GroupMember>,
    starting_scene_id: Option<SceneId>,
    background_asset_id: Option<AssetId>,
    revision: Revision,
    created_at: TimestampMillis,
    updated_at: TimestampMillis,
}

impl From<GroupProfileRecord> for GroupProfile {
    fn from(record: GroupProfileRecord) -> Self {
        Self {
            id: record.id,
            status: record.status,
            name: record.name,
            persona: record.persona,
            speaker_selection: record.speaker_selection,
            memory_policy: record.memory_policy,
            disable_character_lorebooks: record.disable_character_lorebooks,
            time_awareness: record.time_awareness,
            disable_character_notes: record.disable_character_notes,
            companion_mode: record.companion_mode,
            group_roleplay_prompt_id: record.group_roleplay_prompt_id,
            presentation: record.presentation,
            presentation_overrides: record.presentation_overrides,
            members: record.members,
            starting_scene_id: record.starting_scene_id,
            background_asset_id: record.background_asset_id,
            revision: record.revision,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

impl GroupProfile {
    pub fn new(
        id: GroupId,
        name: String,
        members: Vec<GroupMember>,
        created_at: TimestampMillis,
    ) -> Result<Self, ValidationError> {
        let group = Self {
            id,
            status: LifecycleStatus::Active,
            name,
            persona: Selection::Inherit,
            speaker_selection: SpeakerSelection::Llm,
            memory_policy: MemoryPolicy::Manual,
            disable_character_lorebooks: false,
            time_awareness: false,
            disable_character_notes: false,
            companion_mode: false,
            group_roleplay_prompt_id: None,
            presentation: ChatAppearanceV1::default(),
            presentation_overrides: Some(std::collections::BTreeSet::new()),
            members,
            starting_scene_id: None,
            background_asset_id: None,
            revision: Revision::INITIAL,
            created_at,
            updated_at: created_at,
        };
        group.validate_membership()?;
        Ok(group)
    }

    /// The rules every stored group keeps. A group whose members were
    /// deleted keeps its settings with fewer than two members, or with only
    /// muted ones, until the user adds members again.
    pub fn validate(&self) -> Result<(), ValidationError> {
        validate_revision_timestamps(
            "group.timestamps",
            self.revision,
            self.created_at,
            self.updated_at,
        )?;
        validate_name("group.name", &self.name)?;
        validate_unique(
            "group.member_character_ids",
            self.members.iter().map(|member| member.character_id),
        )?;
        validate_contiguous(
            "group.member_order",
            self.members.iter().map(|member| member.ordinal),
        )?;
        for member in &self.members {
            member.validate()?;
        }
        self.presentation.validate()?;
        if let Some(fields) = &self.presentation_overrides {
            let value = serde_json::to_value(&self.presentation).map_err(|_| {
                ValidationError::InvalidValue {
                    field: "group.presentation_overrides",
                }
            })?;
            if fields
                .iter()
                .any(|key| key == "format_version" || value.get(key).is_none())
            {
                return Err(ValidationError::InvalidValue {
                    field: "group.presentation_overrides",
                });
            }
        }
        Ok(())
    }

    /// The stored rules plus the membership a group needs when it is created
    /// or its members are edited: at least two members, one of them active.
    pub fn validate_membership(&self) -> Result<(), ValidationError> {
        self.validate()?;
        if self.members.len() < 2 {
            return Err(ValidationError::Invariant {
                field: "group.minimum_members",
            });
        }
        if self.members.iter().all(|member| member.muted) {
            return Err(ValidationError::Invariant {
                field: "group.active_member",
            });
        }
        Ok(())
    }

    pub fn bump_revision(&mut self, now: TimestampMillis) -> Result<(), ValidationError> {
        self.revision = self.revision.next()?;
        self.updated_at = now;
        Ok(())
    }

    #[must_use]
    pub fn active_member_count(&self) -> usize {
        self.members.iter().filter(|member| !member.muted).count()
    }
}

#[cfg(test)]
mod tests {
    use super::{GroupMember, GroupProfile};
    use crate::{
        ChatAppearanceV1, LifecycleStatus, MemoryPolicy, Selection, SpeakerSelection,
        ValidationError,
    };
    use lettuce_types::{CharacterId, GroupId, Revision, TimestampMillis};

    fn member(ordinal: u32, muted: bool) -> GroupMember {
        GroupMember {
            character_id: CharacterId::new(),
            ordinal,
            muted,
            model_profile_override: None,
        }
    }

    fn group(members: Vec<GroupMember>) -> GroupProfile {
        GroupProfile {
            id: GroupId::new(),
            status: LifecycleStatus::Active,
            name: "Cast".into(),
            persona: Selection::Inherit,
            speaker_selection: SpeakerSelection::RoundRobin,
            memory_policy: MemoryPolicy::Manual,
            disable_character_lorebooks: false,
            time_awareness: false,
            disable_character_notes: false,
            companion_mode: false,
            group_roleplay_prompt_id: None,
            presentation: ChatAppearanceV1::default(),
            presentation_overrides: None,
            members,
            starting_scene_id: None,
            background_asset_id: None,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(0),
            updated_at: TimestampMillis::new(0),
        }
    }

    #[test]
    fn stored_companion_memory_switches_are_read_and_dropped() {
        let value = group(vec![member(0, false), member(1, false)]);
        let mut stored = serde_json::to_value(&value).expect("serialize");
        assert!(stored.get("companion_personal_memories").is_none());
        assert!(stored.get("companion_memory_write_back").is_none());
        stored["companion_personal_memories"] = false.into();
        stored["companion_memory_write_back"] = true.into();
        assert_eq!(
            serde_json::from_value::<GroupProfile>(stored.clone()).expect("old group"),
            value
        );
        stored["companion_shared_everything"] = true.into();
        assert!(serde_json::from_value::<GroupProfile>(stored).is_err());
    }

    #[test]
    fn groups_require_two_members_and_one_active_member() {
        assert!(group(vec![member(0, false)]).validate_membership().is_err());
        assert!(
            group(vec![member(0, true), member(1, true)])
                .validate_membership()
                .is_err()
        );
        assert!(
            group(vec![member(0, false), member(1, true)])
                .validate_membership()
                .is_ok()
        );
    }

    #[test]
    fn a_stored_group_whose_members_were_deleted_stays_valid() {
        assert!(group(Vec::new()).validate().is_ok());
        assert!(group(vec![member(0, true)]).validate().is_ok());
        assert!(group(vec![member(1, false)]).validate().is_err());
    }

    #[test]
    fn new_groups_use_legacy_conversation_and_llm_defaults() {
        let first = CharacterId::new();
        let second = CharacterId::new();
        let group = GroupProfile::new(
            GroupId::new(),
            "Cast".into(),
            vec![
                GroupMember {
                    character_id: first,
                    ordinal: 0,
                    muted: false,
                    model_profile_override: None,
                },
                GroupMember {
                    character_id: second,
                    ordinal: 1,
                    muted: false,
                    model_profile_override: None,
                },
            ],
            TimestampMillis::new(1),
        )
        .expect("group");
        assert_eq!(group.speaker_selection, SpeakerSelection::Llm);
    }

    #[test]
    fn group_appearance_mask_is_optional_and_rejects_unknown_fields() {
        let mut value = group(vec![member(0, false), member(1, true)]);
        let mut historical = serde_json::to_value(&value).expect("serialize");
        historical
            .as_object_mut()
            .expect("object")
            .remove("presentation_overrides");
        assert_eq!(
            serde_json::from_value::<GroupProfile>(historical)
                .expect("old group")
                .presentation_overrides,
            None
        );
        value.presentation_overrides = Some(["font_size".to_owned()].into());
        assert!(value.validate().is_ok());
        for field in ["format_version", "composer_font_size", "bogus"] {
            value.presentation_overrides = Some([field.to_owned()].into());
            assert_eq!(
                value.validate(),
                Err(ValidationError::InvalidValue {
                    field: "group.presentation_overrides"
                })
            );
        }
    }

    #[test]
    fn group_rejects_zero_revision_and_reversed_timestamps() {
        let mut value = group(vec![member(0, false), member(1, true)]);
        value.created_at = TimestampMillis::new(5);
        value.updated_at = TimestampMillis::new(4);
        assert!(matches!(
            value.validate(),
            Err(ValidationError::InvalidTimestampOrder {
                field: "group.timestamps"
            })
        ));
        value.updated_at = TimestampMillis::new(5);
        value.revision = Revision::new(0);
        assert_eq!(value.validate(), Err(ValidationError::ZeroRevision));
    }
}
