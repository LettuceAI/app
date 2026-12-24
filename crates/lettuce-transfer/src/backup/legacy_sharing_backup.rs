use std::collections::BTreeMap;

use lettuce_types::{CharacterId, ConversationId, GroupId};
use serde::Deserialize;

/// The sharing switches an older backup still states; the restore reads them from the raw documents because the domain types dropped them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyCompanionSharing {
    /// Characters whose config stated a sharing switch.
    pub characters: BTreeMap<CharacterId, LegacyCharacterSharing>,
    /// Groups that stated their companion memory switches.
    pub groups: BTreeMap<GroupId, LegacyGroupMemorySwitches>,
    /// Group chats that stated their own override of the group's switches.
    pub conversations: BTreeMap<ConversationId, LegacyGroupMemorySwitches>,
}

/// A character's `shareMemoryAcrossChats` and `shareSoulGrowthAcrossChats`; `None` was not stated and meant shared.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LegacyCharacterSharing {
    pub memory: Option<bool>,
    pub soul_growth: Option<bool>,
}

/// `companion_personal_memories` and `companion_memory_write_back` of a group or of a chat's override; `None` was not stated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub struct LegacyGroupMemorySwitches {
    #[serde(default, rename = "companion_personal_memories")]
    pub personal_memories: Option<bool>,
    #[serde(default, rename = "companion_memory_write_back")]
    pub memory_write_back: Option<bool>,
}

impl LegacyGroupMemorySwitches {
    const fn is_empty(self) -> bool {
        self.personal_memories.is_none() && self.memory_write_back.is_none()
    }
}

impl LegacyCompanionSharing {
    /// Reads the switches of characters and groups from a `data/provider-graph.json` document.
    pub fn read_authored(&mut self, provider_graph: &[u8]) -> Result<(), serde_json::Error> {
        let document: AuthoredDocument = serde_json::from_slice(provider_graph)?;
        for details in document.authored.characters {
            let Some(soul) = details.character.defaults.companion_soul else {
                continue;
            };
            let sharing = LegacyCharacterSharing {
                memory: soul.share_memory_across_chats,
                soul_growth: soul.share_soul_growth_across_chats,
            };
            if sharing != LegacyCharacterSharing::default() {
                self.characters.insert(details.character.id, sharing);
            }
        }
        for details in document.authored.groups {
            if !details.group.switches.is_empty() {
                self.groups.insert(details.group.id, details.group.switches);
            }
        }
        Ok(())
    }

    /// Reads the chats' own overrides from a `data/conversation-history.json` document.
    pub fn read_history(&mut self, conversation_history: &[u8]) -> Result<(), serde_json::Error> {
        let document: HistoryDocument = serde_json::from_slice(conversation_history)?;
        for entry in document.conversations {
            let conversation = entry.aggregate.conversation;
            if let Some(switches) = conversation
                .current_settings
                .filter(|value| !value.is_empty())
            {
                self.conversations.insert(conversation.id, switches);
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct AuthoredDocument {
    authored: AuthoredSection,
}

#[derive(Deserialize)]
struct AuthoredSection {
    characters: Vec<CharacterEntry>,
    groups: Vec<GroupEntry>,
}

#[derive(Deserialize)]
struct CharacterEntry {
    character: CharacterDocument,
}

#[derive(Deserialize)]
struct CharacterDocument {
    id: CharacterId,
    defaults: CharacterDefaultsDocument,
}

#[derive(Deserialize)]
struct CharacterDefaultsDocument {
    #[serde(default)]
    companion_soul: Option<SoulDocument>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SoulDocument {
    #[serde(default)]
    share_memory_across_chats: Option<bool>,
    #[serde(default)]
    share_soul_growth_across_chats: Option<bool>,
}

#[derive(Deserialize)]
struct GroupEntry {
    group: GroupDocument,
}

#[derive(Deserialize)]
struct GroupDocument {
    id: GroupId,
    #[serde(flatten)]
    switches: LegacyGroupMemorySwitches,
}

#[derive(Deserialize)]
struct HistoryDocument {
    conversations: Vec<HistoryEntry>,
}

#[derive(Deserialize)]
struct HistoryEntry {
    aggregate: AggregateDocument,
}

#[derive(Deserialize)]
struct AggregateDocument {
    conversation: ConversationDocument,
}

#[derive(Deserialize)]
struct ConversationDocument {
    id: ConversationId,
    #[serde(default)]
    current_settings: Option<LegacyGroupMemorySwitches>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stated_switches_are_read_and_unstated_ones_left_out() {
        let (ada, bea, cas) = (CharacterId::new(), CharacterId::new(), CharacterId::new());
        let (cast, crew) = (GroupId::new(), GroupId::new());
        let authored = serde_json::json!({
            "version": 10,
            "authored": {
                "characters": [
                    {"character": {"id": ada, "defaults": {"companion_soul": {"shareMemoryAcrossChats": false, "soul": {}}}}, "scenes": []},
                    {"character": {"id": bea, "defaults": {"companion_soul": {"soul": {}}}}},
                    {"character": {"id": cas, "defaults": {"companion_soul": null}}}
                ],
                "groups": [
                    {"group": {"id": cast, "name": "Cast", "companion_personal_memories": false, "companion_memory_write_back": true}},
                    {"group": {"id": crew, "name": "Crew"}}
                ]
            }
        });
        let (own, follows, unset) = (
            ConversationId::new(),
            ConversationId::new(),
            ConversationId::new(),
        );
        let history = serde_json::json!({
            "version": 3,
            "conversations": [
                {"aggregate": {"conversation": {"id": own, "current_settings": {"revision": 1, "companion_personal_memories": true, "companion_memory_write_back": null}}}, "messages": []},
                {"aggregate": {"conversation": {"id": follows, "current_settings": {"revision": 1, "companion_personal_memories": null}}}},
                {"aggregate": {"conversation": {"id": unset, "current_settings": null}}}
            ]
        });
        let mut sharing = LegacyCompanionSharing::default();
        sharing
            .read_authored(&serde_json::to_vec(&authored).expect("authored"))
            .expect("read authored");
        sharing
            .read_history(&serde_json::to_vec(&history).expect("history"))
            .expect("read history");
        assert_eq!(
            sharing.characters,
            BTreeMap::from([(
                ada,
                LegacyCharacterSharing {
                    memory: Some(false),
                    soul_growth: None
                }
            )])
        );
        assert_eq!(
            sharing.groups,
            BTreeMap::from([(
                cast,
                LegacyGroupMemorySwitches {
                    personal_memories: Some(false),
                    memory_write_back: Some(true)
                }
            )])
        );
        assert_eq!(
            sharing.conversations,
            BTreeMap::from([(
                own,
                LegacyGroupMemorySwitches {
                    personal_memories: Some(true),
                    memory_write_back: None
                }
            )])
        );
    }
}
