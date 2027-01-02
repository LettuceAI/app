//! Domain values to contract DTOs.

use std::collections::HashMap;

use lettuce_characters::{Character, CharacterMediaSlot, CharacterRepository};
use lettuce_contracts as dto;
use lettuce_conversations::{
    ConversationKind, ConversationKindTag, ConversationParticipant, ConversationReader,
    MediaAssetRole, MessagePart, MessageRenderSource, MessageRole, ParticipantRole,
    ParticipantSource, TimelineItem,
};
use lettuce_types::{AssetId, CharacterId, MessageId, PageLimit};

use super::ApiContext;

/// A requested page size; any value is accepted and clamped to the
/// repository's range.
pub(crate) fn page_limit(limit: Option<u32>) -> PageLimit {
    PageLimit::new(u16::try_from(limit.unwrap_or_default()).unwrap_or(u16::MAX))
}

pub(crate) fn character_avatar(character: &Character) -> Option<AssetId> {
    character_media(character, CharacterMediaSlot::AvatarOriginal)
}

fn character_media(character: &Character, slot: CharacterMediaSlot) -> Option<AssetId> {
    character
        .media
        .links
        .iter()
        .find(|link| link.slot == slot)
        .map(|link| link.asset_id)
}

const CHARACTER_DESCRIPTION_CHARS: usize = 400;

/// The card a character list shows for `character`.
pub(crate) fn character_summary(
    context: &ApiContext,
    character: &Character,
) -> dto::CharacterSummary {
    let profile = &character.profile;
    let presentation = &character.presentation;
    let description = [
        profile.description.as_deref(),
        profile.definition.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|text| !text.is_empty())
    .map(|text| text.chars().take(CHARACTER_DESCRIPTION_CHARS).collect());
    let gradient = if presentation.custom_gradient_enabled
        && !presentation.custom_gradient_colors.is_empty()
    {
        dto::CharacterCardGradient::Custom {
            colors: presentation.custom_gradient_colors.clone(),
            text_color: presentation.primary_text_color.clone(),
            text_secondary: presentation.secondary_text_color.clone(),
        }
    } else if presentation.disable_gradient {
        dto::CharacterCardGradient::None
    } else {
        dto::CharacterCardGradient::Avatar
    };
    dto::CharacterSummary {
        id: character.id.to_string(),
        name: profile.name.clone(),
        avatar: character_avatar(character).map(|asset_id| context.image_asset_ref(asset_id)),
        banner: character_media(character, CharacterMediaSlot::Banner)
            .map(|asset_id| context.asset_ref(asset_id)),
        description,
        card_style: match presentation.card_style {
            lettuce_characters::CardStyle::Circle => dto::LibraryCardStyle::Circle,
            lettuce_characters::CardStyle::Banner => dto::LibraryCardStyle::Banner,
        },
        gradient,
        revision: character.revision.get(),
        created_at: character.created_at.get(),
        updated_at: character.updated_at.get(),
    }
}

/// Character avatars read once per request.
#[derive(Debug, Default)]
pub(crate) struct AvatarLookup {
    avatars: HashMap<CharacterId, Option<AssetId>>,
}

impl AvatarLookup {
    pub(crate) fn avatar<R: CharacterRepository + ?Sized>(
        &mut self,
        repository: &R,
        character_id: CharacterId,
    ) -> Result<Option<AssetId>, lettuce_characters::RepositoryError> {
        if let Some(avatar) = self.avatars.get(&character_id) {
            return Ok(*avatar);
        }
        let avatar = CharacterRepository::get(repository, character_id)?
            .and_then(|details| character_avatar(&details.character));
        self.avatars.insert(character_id, avatar);
        Ok(avatar)
    }

    pub(crate) fn participant(
        &mut self,
        context: &ApiContext,
        participant: &ConversationParticipant,
    ) -> Result<dto::ParticipantView, lettuce_characters::RepositoryError> {
        let character_id = match participant.source {
            ParticipantSource::Character(id) => Some(id),
            ParticipantSource::User | ParticipantSource::System => None,
        };
        let avatar = match character_id {
            Some(id) => self.avatar(context.backend().database(), id)?,
            None => None,
        };
        Ok(dto::ParticipantView {
            id: participant.id.to_string(),
            role: participant_role(participant.role),
            name: participant.display_name.clone(),
            character_id: character_id.map(|id| id.to_string()),
            avatar: avatar.map(|asset_id| context.asset_ref(asset_id)),
        })
    }
}

pub(crate) const fn participant_role(role: ParticipantRole) -> dto::ParticipantRole {
    match role {
        ParticipantRole::User => dto::ParticipantRole::User,
        ParticipantRole::Character => dto::ParticipantRole::Character,
        ParticipantRole::System => dto::ParticipantRole::System,
    }
}

pub(crate) const fn conversation_kind_tag(kind: ConversationKindTag) -> dto::ConversationKind {
    match kind {
        ConversationKindTag::Direct => dto::ConversationKind::Direct,
        ConversationKindTag::Group => dto::ConversationKind::Group,
    }
}

pub(crate) const fn conversation_kind(kind: &ConversationKind) -> dto::ConversationKind {
    match kind {
        ConversationKind::Direct(_) => dto::ConversationKind::Direct,
        ConversationKind::Group(_) => dto::ConversationKind::Group,
    }
}

pub(crate) const fn message_role(role: MessageRole) -> dto::MessageRole {
    match role {
        MessageRole::User => dto::MessageRole::User,
        MessageRole::Assistant => dto::MessageRole::Assistant,
        MessageRole::System => dto::MessageRole::System,
        MessageRole::Scene => dto::MessageRole::Scene,
    }
}

pub(crate) const fn media_role(role: MediaAssetRole) -> dto::MediaRole {
    match role {
        MediaAssetRole::Inline => dto::MediaRole::Inline,
        MediaAssetRole::Attachment => dto::MediaRole::Attachment,
        MediaAssetRole::Avatar => dto::MediaRole::Avatar,
        MediaAssetRole::Scene => dto::MediaRole::Scene,
        MediaAssetRole::Reference => dto::MediaRole::Reference,
    }
}

/// The parts the message currently shows: its active revision or its
/// selected candidate.
pub(crate) fn shown_parts(item: &TimelineItem) -> &[MessagePart] {
    let parts = match item.message.active_render_source {
        MessageRenderSource::Revision(_) => item.active_revision.as_ref().map(|value| &value.parts),
        MessageRenderSource::Candidate(_) => {
            item.active_candidate.as_ref().map(|value| &value.parts)
        }
    };
    parts.map_or(&[], Vec::as_slice)
}

pub(crate) fn shown_text(item: &TimelineItem) -> Option<String> {
    let text = shown_parts(item)
        .iter()
        .filter_map(|part| match part {
            MessagePart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    (!text.trim().is_empty()).then_some(text)
}

/// Characters a list preview keeps of a message's text.
const PREVIEW_CHARACTERS: usize = 400;

/// A message's shown text as a list preview, cut to 400 characters.
pub(crate) fn preview_text(item: &TimelineItem) -> Option<String> {
    shown_text(item).map(|text| text.chars().take(PREVIEW_CHARACTERS).collect())
}

pub(crate) fn conversation_source(kind: &ConversationKind) -> dto::ConversationSource {
    match kind {
        ConversationKind::Direct(details) => dto::ConversationSource::Direct {
            character_id: details.character.source_id.to_string(),
        },
        ConversationKind::Group(details) => dto::ConversationSource::Group {
            group_id: details.group.source_id.to_string(),
        },
    }
}

fn media_part_kind(
    context: &ApiContext,
    asset_id: lettuce_types::AssetId,
) -> Option<dto::MediaPartKind> {
    let asset = lettuce_media::MediaAssetRepository::get(context.backend().database(), asset_id)
        .inspect_err(|error| tracing::warn!(%error, %asset_id, "media asset kind unreadable"))
        .ok()
        .flatten()?;
    Some(match asset.kind.blob_kind() {
        lettuce_media::MediaKind::Image => dto::MediaPartKind::Image,
        lettuce_media::MediaKind::Audio => dto::MediaPartKind::Audio,
        lettuce_media::MediaKind::Video => dto::MediaPartKind::Video,
        lettuce_media::MediaKind::Document => dto::MediaPartKind::Document,
    })
}

/// The text and media parts a message shows, and its reasoning.
pub(crate) fn part_views(
    context: &ApiContext,
    avatars: &mut AvatarLookup,
    source: &[MessagePart],
) -> (Vec<dto::MessagePartView>, Option<String>) {
    let mut parts = Vec::new();
    let mut reasoning = Vec::new();
    for part in source {
        match part {
            MessagePart::Text { text } => {
                parts.push(dto::MessagePartView::Text { text: text.clone() })
            }
            MessagePart::MediaAsset { asset_id, role } => parts.push(dto::MessagePartView::Media {
                asset: context.asset_ref(*asset_id),
                role: media_role(*role),
                kind: media_part_kind(context, *asset_id),
            }),
            MessagePart::ReasoningSummary { text } => reasoning.push(text.as_str()),
            MessagePart::Annotation { annotation }
                if matches!(
                    annotation.payload,
                    lettuce_conversations::AnnotationPayload::HistoricalSpeaker { .. }
                ) =>
            {
                if let lettuce_conversations::AnnotationPayload::HistoricalSpeaker {
                    character_id,
                    name,
                } = &annotation.payload
                {
                    parts.push(dto::MessagePartView::HistoricalSpeaker {
                        character_id: character_id.to_string(),
                        name: name.clone(),
                        avatar: avatars
                            .avatar(context.backend().database(), *character_id)
                            .inspect_err(
                                |error| tracing::warn!(%error, "a copied message's avatar could not be read"),
                            )
                            .ok()
                            .flatten()
                            .map(|asset_id| context.asset_ref(asset_id)),
                    });
                }
            }
            MessagePart::ToolCall { .. }
            | MessagePart::ToolResult { .. }
            | MessagePart::Annotation { .. } => {}
        }
    }
    (parts, (!reasoning.is_empty()).then(|| reasoning.join("\n")))
}

pub(crate) fn timeline_message(
    context: &ApiContext,
    avatars: &mut AvatarLookup,
    item: &TimelineItem,
    candidate_counts: &HashMap<MessageId, u32>,
    scene_images: &HashMap<MessageId, dto::SceneImageView>,
) -> dto::TimelineMessage {
    let (parts, reasoning) = part_views(context, avatars, shown_parts(item));
    let candidate_count = candidate_counts
        .get(&item.message.id)
        .copied()
        .unwrap_or_default();
    let candidate_index = item
        .active_candidate
        .as_ref()
        .map(|candidate| candidate.ordinal)
        .or_else(|| {
            let id = item.active_revision.as_ref()?.supersedes_candidate_id?;
            if candidate_count < 2 {
                return None;
            }
            ConversationReader::get_candidate(context.backend().database(), id)
                .inspect_err(
                    |error| tracing::warn!(%error, "the edited reply's variant could not be read"),
                )
                .ok()
                .filter(|candidate| candidate.message_id == item.message.id)
                .map(|candidate| candidate.ordinal)
        });
    dto::TimelineMessage {
        id: item.message.id.to_string(),
        role: message_role(item.message.role),
        author_participant_id: item.message.author_participant_id.map(|id| id.to_string()),
        parts,
        reasoning,
        created_at: item.message.created_at.get(),
        effective_time: item.message.effective_time.get(),
        candidate_index,
        candidate_count,
        pinned: item.message.pinned,
        scene_image: scene_images.get(&item.message.id).cloned(),
    }
}

pub(super) fn library_sort(
    sort: Option<lettuce_contracts::LibrarySort>,
) -> lettuce_characters::LibrarySort {
    match sort.unwrap_or(lettuce_contracts::LibrarySort::CreatedAsc) {
        lettuce_contracts::LibrarySort::CreatedAsc => lettuce_characters::LibrarySort::CreatedAsc,
        lettuce_contracts::LibrarySort::UpdatedDesc => lettuce_characters::LibrarySort::UpdatedDesc,
        lettuce_contracts::LibrarySort::Name => lettuce_characters::LibrarySort::Name,
    }
}
