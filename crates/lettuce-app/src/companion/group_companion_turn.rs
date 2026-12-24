use lettuce_characters::{CharacterRepository, GroupRepository, PersonaRepository};
use lettuce_companions::{CompanionStateRepository, PreparedGroupMessage};
use lettuce_conversations::{Conversation, ConversationKind, ParticipantSource};
use lettuce_jobs::handle::CancellationToken;
use lettuce_types::TimestampMillis;

use super::companion_turn::{CompanionTurnError, classification_fired, companion_paused};
use crate::CompanionEmotionEngine;
use crate::generation::live_sources;

/// Classifies a message of a companion group chat; `None` for any other chat. The log rows follow in the transaction that writes the message.
pub(crate) fn prepare_group_message<S, E>(
    sources: &S,
    emotion: Option<&E>,
    conversation: &Conversation,
    text: &str,
    now: TimestampMillis,
    cancellation: &CancellationToken,
) -> Result<Option<PreparedGroupMessage>, CompanionTurnError>
where
    S: CharacterRepository
        + GroupRepository
        + PersonaRepository
        + CompanionStateRepository
        + ?Sized,
    E: CompanionEmotionEngine + ?Sized,
{
    let ConversationKind::Group(details) = &conversation.kind else {
        return Ok(None);
    };
    if !live_sources::live_companion_mode(sources, conversation)? {
        return Ok(None);
    }
    if cancellation.is_cancelled() {
        return Err(CompanionTurnError::Cancelled);
    }
    let group = GroupRepository::get(sources, details.group.source_id)?;
    let mut participants = live_sources::effective_participants(
        conversation,
        group.as_ref().map(|group| &group.group),
    );
    participants.sort_by_key(|participant| participant.ordinal);
    let mut members = Vec::new();
    let mut named = Vec::new();
    for participant in participants
        .iter()
        .filter(|participant| participant.enabled)
    {
        let ParticipantSource::Character(character_id) = participant.source else {
            continue;
        };
        members.push(character_id);
        if mentions_name(text, &participant.display_name) {
            named.push(character_id);
        }
    }
    let names_persona = live_sources::live_persona(
        sources,
        conversation,
        group.as_ref().map(|group| &group.group),
    )?
    .is_some_and(|persona| {
        mentions_name(text, &persona.title)
            || persona
                .nickname
                .is_some_and(|nickname| mentions_name(text, &nickname))
    });
    let at = crate::companion::companion_clock::conversation_clock_context(sources, conversation)
        .map_err(|_| CompanionTurnError::CharacterMissing)?
        .effective_now(now);
    let paused = companion_paused(conversation);
    Ok(Some(PreparedGroupMessage {
        conversation_id: conversation.id,
        persona_id: lettuce_conversations::effective_persona(conversation)
            .map(|persona| persona.source_id),
        members,
        named,
        names_persona,
        fired: if paused {
            Vec::new()
        } else {
            classification_fired(emotion, text, cancellation, conversation.id)?
        },
        paused,
        at,
    }))
}

fn mentions_name(text: &str, name: &str) -> bool {
    let text = text.to_lowercase();
    let name = name.trim().to_lowercase();
    if name.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(offset) = text[start..].find(&name) {
        let begin = start + offset;
        let end = begin + name.len();
        let before = begin == 0
            || text[..begin]
                .chars()
                .next_back()
                .is_none_or(|value| !is_word_character(value));
        let after = end == text.len()
            || text[end..]
                .chars()
                .next()
                .is_none_or(|value| !is_word_character(value));
        if before && after {
            return true;
        }
        start = end;
    }
    false
}

fn is_word_character(value: char) -> bool {
    value.is_alphanumeric() || value == '_'
}
