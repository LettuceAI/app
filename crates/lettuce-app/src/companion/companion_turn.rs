use lettuce_characters::{CharacterRepository, RepositoryError as CharacterRepositoryError};
use lettuce_companions::{
    CompanionContinueRepositoryError, CompanionConversationContinuer, CompanionConversationSender,
    CompanionEditRepositoryError, CompanionFinalizeRepositoryError, CompanionSendRepositoryError,
    CompanionSignalBundle, CompanionStateReplacement, CompanionStateRepository,
    CompanionStateRepositoryError, CompanionTurnEffectRepository,
    CompanionTurnEffectRepositoryError, CompanionTurnEffectSeed,
    CompanionTurnInput, EffectActor, GroupCompanionRepository, GroupCompanionTurnWriter,
    PreparedCompanionContinue, PreparedCompanionEdit, PreparedCompanionReply, PreparedCompanionSend,
    apply_turn, signals_from_classification, unavailable_signal_bundle,
};
use lettuce_conversations::{
    ContinueConversation, ContinueConversationResult, ConversationOverviewReader,
    ConversationReader, ConversationRepository, ConversationRepositoryError, MessagePart,
    MessageRole, OperationKind, SendConversation, SendConversationResult,
};
use lettuce_types::MessageId;
use lettuce_jobs::handle::CancellationToken;
use lettuce_types::{ConversationId, TimestampMillis};

use super::group_companion_turn::prepare_group_companion_turn;

use crate::{CompanionEmotionEngine, CompanionEmotionGenerationError};

/// Whether the chat's live memory mode is dynamic (`live_sources::live_memory`).
fn live_dynamic_memory<S>(
    sources: &S,
    conversation: &lettuce_conversations::Conversation,
) -> Result<bool, CompanionTurnError>
where
    S: CharacterRepository
        + lettuce_characters::GroupRepository
        + lettuce_settings::GlobalSettingsStore
        + ?Sized,
{
    let settings = lettuce_settings::GlobalSettingsStore::load(sources)
        .map_err(|error| ConversationRepositoryError::Storage {
            reason: error.to_string(),
        })?
        .settings;
    crate::generation::live_sources::live_memory_is_dynamic(sources, conversation, &settings)
        .map_err(|error| {
            ConversationRepositoryError::Storage {
                reason: error.to_string(),
            }
            .into()
        })
}

#[derive(Debug)]
pub struct CompanionTurnCoordinator<'a, S, E: ?Sized> {
    sources: &'a S,
    emotion: Option<&'a E>,
}

impl<S, E> CompanionTurnCoordinator<'_, S, E>
where
    S: ConversationRepository
        + ConversationOverviewReader
        + CharacterRepository
        + lettuce_characters::GroupRepository
        + lettuce_settings::GlobalSettingsStore
        + CompanionStateRepository
        + CompanionConversationContinuer
        + GroupCompanionRepository
        + GroupCompanionTurnWriter,
    E: CompanionEmotionEngine + ?Sized,
{
    pub fn begin_continue(
        &self,
        command: &ContinueConversation,
        now: TimestampMillis,
        cancellation: &CancellationToken,
    ) -> Result<ContinueConversationResult, CompanionTurnError> {
        lettuce_conversations::ConversationMutation::Continue(command.clone())
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        if self
            .sources
            .operation_record(
                command.conversation_id,
                OperationKind::Continue,
                &command.operation,
            )?
            .is_some()
        {
            return self
                .sources
                .begin_continue(command, now)
                .map_err(Into::into);
        }
        let aggregate = ConversationReader::get(self.sources, command.conversation_id)?;
        if aggregate.conversation.revision != command.expected_revision {
            return Err(ConversationRepositoryError::StaleRevision {
                expected: command.expected_revision,
                actual: aggregate.conversation.revision,
            }
            .into());
        }
        let Some(owner) =
            crate::companion::companion_clock::companion_state_owner(&aggregate.conversation)
        else {
            let prepared = prepare_group_companion_turn(
                self.sources,
                self.emotion,
                &aggregate,
                None,
                now,
                cancellation,
            )?;
            return match prepared {
                Some(prepared) => self
                    .sources
                    .begin_group_companion_continue(command, prepared, now)
                    .map_err(Into::into),
                None => self
                    .sources
                    .begin_continue(command, now)
                    .map_err(Into::into),
            };
        };
        let companion =
            companion_state(self.sources, &aggregate.conversation, owner, now)?.is_some();
        let dynamic = live_dynamic_memory(self.sources, &aggregate.conversation)?;
        if !companion || !dynamic {
            return self
                .sources
                .begin_continue(command, now)
                .map_err(Into::into);
        }
        let prepared = PreparedCompanionContinue::new(command.clone())?;
        CompanionConversationContinuer::begin_companion_continue(self.sources, prepared, now)
            .map_err(Into::into)
    }
}

impl<'a, S, E: ?Sized> CompanionTurnCoordinator<'a, S, E> {
    #[must_use]
    pub const fn new(sources: &'a S, emotion: Option<&'a E>) -> Self {
        Self { sources, emotion }
    }
}

impl<S, E> CompanionTurnCoordinator<'_, S, E>
where
    S: ConversationRepository
        + ConversationOverviewReader
        + CharacterRepository
        + lettuce_characters::GroupRepository
        + lettuce_settings::GlobalSettingsStore
        + CompanionStateRepository
        + CompanionConversationSender
        + GroupCompanionRepository
        + GroupCompanionTurnWriter,
    E: CompanionEmotionEngine + ?Sized,
{
    pub fn begin_send(
        &self,
        command: &SendConversation,
        now: TimestampMillis,
        cancellation: &CancellationToken,
    ) -> Result<SendConversationResult, CompanionTurnError> {
        command
            .validate()
            .map_err(ConversationRepositoryError::Invalid)?;
        if self
            .sources
            .operation_record(
                command.conversation_id,
                OperationKind::Send,
                &command.operation,
            )?
            .is_some()
        {
            return self.sources.begin_send(command, now).map_err(Into::into);
        }

        let aggregate = ConversationReader::get(self.sources, command.conversation_id)?;
        if aggregate.conversation.revision != command.expected_revision {
            return Err(ConversationRepositoryError::StaleRevision {
                expected: command.expected_revision,
                actual: aggregate.conversation.revision,
            }
            .into());
        }
        let text = classification_text(&command.message.parts);
        let Some(owner) =
            crate::companion::companion_clock::companion_state_owner(&aggregate.conversation)
        else {
            let prepared = prepare_group_companion_turn(
                self.sources,
                self.emotion,
                &aggregate,
                Some(&text),
                now,
                cancellation,
            )?;
            return match prepared {
                Some(prepared) => self
                    .sources
                    .begin_group_companion_send(command, prepared, now)
                    .map_err(Into::into),
                None => self.sources.begin_send(command, now).map_err(Into::into),
            };
        };
        let clock = crate::companion::companion_clock::conversation_clock_context(
            self.sources,
            &aggregate.conversation,
        )
        .map_err(|_| CompanionTurnError::CharacterMissing)?;
        let Some(snapshot) = companion_state(self.sources, &aggregate.conversation, owner, now)?
        else {
            return self.sources.begin_send(command, now).map_err(Into::into);
        };
        let config = CharacterRepository::get(self.sources, owner.character_id)?
            .ok_or(CompanionTurnError::CharacterMissing)?
            .character
            .defaults
            .companion_soul
            .unwrap_or_default();
        let effective_now = clock.effective_now(now);
        let transition = companion_turn_transition(
            self.emotion,
            &text,
            cancellation,
            command.conversation_id,
            &snapshot.state,
            &config,
            effective_now,
        )?;
        let effect_seed = live_dynamic_memory(self.sources, &aggregate.conversation)?
            .then(|| CompanionTurnEffectSeed::from_transition(&transition));
        let prepared = PreparedCompanionSend::new(
            command.clone(),
            owner,
            CompanionStateReplacement {
                expected_session_revision: snapshot.session_revision,
                expected_relationship_revision: snapshot.relationship_revision,
                state: transition.current,
                applied_at: now,
            },
            effect_seed,
        )?;
        CompanionConversationSender::begin_companion_send(self.sources, prepared, now)
            .map_err(Into::into)
    }
}

/// The conversation's companion state, created from the character's companion
/// settings when a companion chat has none yet; `None` when the chat is not a
/// companion chat.
fn companion_state<S>(
    sources: &S,
    conversation: &lettuce_conversations::Conversation,
    owner: lettuce_companions::CompanionStateOwner,
    now: TimestampMillis,
) -> Result<Option<lettuce_companions::CompanionStateSnapshot>, CompanionTurnError>
where
    S: CharacterRepository + CompanionStateRepository + ?Sized,
{
    if let Some(snapshot) = CompanionStateRepository::get(sources, owner)? {
        return Ok(Some(snapshot));
    }
    if !crate::companion::companion_clock::conversation_clock_context(sources, conversation)
        .map_err(|_| CompanionTurnError::CharacterMissing)?
        .companion
    {
        return Ok(None);
    }
    let config = CharacterRepository::get(sources, owner.character_id)?
        .ok_or(CompanionTurnError::CharacterMissing)?
        .character
        .defaults
        .companion_soul
        .unwrap_or_default();
    CompanionStateRepository::create(
        sources,
        owner,
        lettuce_companions::initial_runtime_state(
            &config.soul.baseline_affect,
            &config.soul.regulation_style,
            &config.relationship_defaults,
        ),
        now,
    )
    .map(Some)
    .map_err(Into::into)
}

pub(crate) fn classification_text(parts: &[MessagePart]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            MessagePart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn classification_signals<E>(
    emotion: Option<&E>,
    text: &str,
    cancellation: &CancellationToken,
    conversation_id: ConversationId,
) -> Result<CompanionSignalBundle, CompanionTurnError>
where
    E: CompanionEmotionEngine + ?Sized,
{
    let Some(engine) = emotion else {
        return Err(CompanionTurnError::EmotionRequired);
    };
    match engine.classify_emotion(text, cancellation) {
        Ok(Some(classification)) => Ok(signals_from_classification(&classification)),
        Ok(None) => Ok(unavailable_signal_bundle()),
        Err(CompanionEmotionGenerationError::Unavailable) if engine.requires_model() => {
            Err(CompanionTurnError::EmotionUnavailable)
        }
        Err(CompanionEmotionGenerationError::Unavailable) => {
            tracing::warn!(
                conversation_id = %conversation_id,
                "companion emotion classifier unavailable; using neutral update"
            );
            Ok(unavailable_signal_bundle())
        }
        Err(CompanionEmotionGenerationError::Cancelled) => Err(CompanionTurnError::Cancelled),
    }
}

/// Classifies one participant's message and applies it to the companion state,
/// returning the resulting transition. Shared by the user turn (at send) and the
/// companion's own reply (at finalize) so both go through the exact same
/// classifier, signal mapping and `apply_turn` maths.
pub(crate) fn companion_turn_transition<E>(
    emotion: Option<&E>,
    text: &str,
    cancellation: &CancellationToken,
    conversation_id: ConversationId,
    state: &lettuce_companions::CompanionRuntimeState,
    config: &lettuce_companions::CompanionSoulConfig,
    effective_now: TimestampMillis,
) -> Result<lettuce_companions::CompanionTurnTransition, CompanionTurnError>
where
    E: CompanionEmotionEngine + ?Sized,
{
    let bundle = classification_signals(emotion, text, cancellation, conversation_id)?;
    Ok(apply_turn(
        state,
        &config.soul.baseline_affect,
        &config.soul.regulation_style,
        &config.relationship_defaults,
        &CompanionTurnInput {
            signals: bundle.signals,
            emotion_delta: bundle.emotion_delta,
            relationship_delta: bundle.relationship_delta,
            confidence: bundle.confidence,
            now: effective_now,
        },
    ))
}

/// Builds the companion's own effect from a finished reply, mirroring the user
/// side of `begin_send`: classify the reply through the same engine, apply it to
/// the post-user state and seed an `actor = Companion` effect whose `pre_state`
/// is that post-user checkpoint. `None` when the chat is not a direct companion
/// chat (group chats are a separate subsystem) or not on dynamic memory — the
/// same gates the user side uses.
/// `existing_message_id` is `Some` when the reply regenerates an existing
/// message (a swipe): the recompute then starts from that exchange's fixed
/// companion pre-state (so swipes never stack on the prior reply), not the live
/// state. For a first reply (`None`) the live state is the post-user checkpoint.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_companion_reply<S, E>(
    sources: &S,
    emotion: Option<&E>,
    conversation: &lettuce_conversations::Conversation,
    conversation_id: ConversationId,
    existing_message_id: Option<MessageId>,
    reply_text: &str,
    cancellation: &CancellationToken,
    now: TimestampMillis,
) -> Result<Option<PreparedCompanionReply>, CompanionTurnError>
where
    S: CharacterRepository
        + lettuce_characters::GroupRepository
        + lettuce_settings::GlobalSettingsStore
        + CompanionStateRepository
        + CompanionTurnEffectRepository
        + ?Sized,
    E: CompanionEmotionEngine + ?Sized,
{
    let Some(owner) = crate::companion::companion_clock::companion_state_owner(conversation) else {
        return Ok(None);
    };
    if !live_dynamic_memory(sources, conversation)? {
        return Ok(None);
    }
    let clock = crate::companion::companion_clock::conversation_clock_context(sources, conversation)
        .map_err(|_| CompanionTurnError::CharacterMissing)?;
    // Read, never create: the send already initialised the state. If it is gone
    // (reset between send and this reply), skip the companion effect rather than
    // resurrect initial state as a side effect outside the finalize transaction.
    let Some(snapshot) = CompanionStateRepository::get(sources, owner)? else {
        return Ok(None);
    };
    // A swipe (reply to an existing message) starts from the exchange's fixed
    // pre-state so it replaces the prior reply's effect instead of stacking; a
    // first reply starts from the live post-user state. If a second conversation
    // of the same character has advanced the shared relationship since this reply
    // (its checkpoint's applied revision no longer matches the live one), basing
    // on the stale checkpoint would write that stale shared value forward and
    // clobber the other conversation's progress — so fall back to the live state
    // and accumulate forward instead (non-destructive, at the cost of not
    // replacing the prior reply's effect this once).
    let base_state = match existing_message_id {
        Some(message_id) => match CompanionTurnEffectRepository::companion_pre_state_for_message(
            sources,
            conversation_id,
            message_id,
        )? {
            Some(checkpoint) => {
                let shared_moved = checkpoint
                    .applied_relationship_revision
                    .is_some_and(|revision| revision != snapshot.relationship_revision);
                match checkpoint.pre_state {
                    Some(pre_state) if !shared_moved => pre_state,
                    _ => snapshot.state.clone(),
                }
            }
            None => snapshot.state.clone(),
        },
        None => snapshot.state.clone(),
    };
    let config = CharacterRepository::get(sources, owner.character_id)?
        .ok_or(CompanionTurnError::CharacterMissing)?
        .character
        .defaults
        .companion_soul
        .unwrap_or_default();
    let effective_now = clock.effective_now(now);
    let transition = companion_turn_transition(
        emotion,
        reply_text,
        cancellation,
        conversation_id,
        &base_state,
        &config,
        effective_now,
    )?;
    let mut effect_seed = CompanionTurnEffectSeed::from_transition(&transition);
    effect_seed.actor = EffectActor::Companion;
    let replacement = CompanionStateReplacement {
        expected_session_revision: snapshot.session_revision,
        expected_relationship_revision: snapshot.relationship_revision,
        state: transition.current,
        applied_at: now,
    };
    Ok(Some(PreparedCompanionReply::new(
        owner,
        replacement,
        effect_seed,
    )?))
}

/// Recomputes the companion effect when its reply changes (edit, and later swipe
/// and candidate switch). Only when the message is the branch tail, an assistant
/// (companion) message, in a direct companion + dynamic-memory chat — otherwise
/// `None` and the plain path runs unchanged. The effect is recomputed from the
/// message's fixed companion `pre_state` (the post-user checkpoint), so repeated
/// changes never stack: each starts from the same base.
#[allow(clippy::too_many_arguments)]
pub(crate) fn recompute_companion_tail<S, E>(
    sources: &S,
    emotion: Option<&E>,
    conversation_id: ConversationId,
    message_id: MessageId,
    message_role: MessageRole,
    new_text: &str,
    cancellation: &CancellationToken,
    now: TimestampMillis,
) -> Result<Option<PreparedCompanionEdit>, CompanionTurnError>
where
    S: ConversationReader
        + CharacterRepository
        + lettuce_characters::GroupRepository
        + lettuce_settings::GlobalSettingsStore
        + CompanionStateRepository
        + CompanionTurnEffectRepository,
    E: CompanionEmotionEngine + ?Sized,
{
    if message_role != MessageRole::Assistant {
        return Ok(None);
    }
    let aggregate = ConversationReader::get(sources, conversation_id)?;
    let conversation = &aggregate.conversation;
    let is_tail = aggregate
        .branches
        .iter()
        .find(|branch| branch.id == conversation.active_branch_id)
        .and_then(|branch| branch.head_message_id)
        == Some(message_id);
    if !is_tail {
        return Ok(None);
    }
    let Some(owner) = crate::companion::companion_clock::companion_state_owner(conversation) else {
        return Ok(None);
    };
    if !live_dynamic_memory(sources, conversation)? {
        return Ok(None);
    }
    let Some(checkpoint) = CompanionTurnEffectRepository::companion_pre_state_for_message(
        sources,
        conversation_id,
        message_id,
    )?
    else {
        return Ok(None);
    };
    let Some(snapshot) = CompanionStateRepository::get(sources, owner)? else {
        return Ok(None);
    };
    // If a second conversation of the same character has advanced the shared
    // relationship since this reply (its checkpoint's applied revision no longer
    // matches the live one), recomputing from the stale checkpoint would write
    // that stale shared value and clobber the other conversation's progress. Fall
    // back to the plain edit (no companion recompute) rather than do that — the
    // message text still changes, the companion effect just is not recomputed.
    if checkpoint
        .applied_relationship_revision
        .is_some_and(|revision| revision != snapshot.relationship_revision)
    {
        return Ok(None);
    }
    let turn_id = checkpoint.turn_id;
    let clock = crate::companion::companion_clock::conversation_clock_context(sources, conversation)
        .map_err(|_| CompanionTurnError::CharacterMissing)?;
    let config = CharacterRepository::get(sources, owner.character_id)?
        .ok_or(CompanionTurnError::CharacterMissing)?
        .character
        .defaults
        .companion_soul
        .unwrap_or_default();
    // With a stored checkpoint, recompute from it (replace the prior effect). An
    // older/just-opened chat has none yet: base on the current state and write a
    // first checkpoint, so the message starts tracking and later edits do not stack.
    let base_state = checkpoint.pre_state.unwrap_or_else(|| snapshot.state.clone());
    let effective_now = clock.effective_now(now);
    let transition = companion_turn_transition(
        emotion,
        new_text,
        cancellation,
        conversation_id,
        &base_state,
        &config,
        effective_now,
    )?;
    let mut effect_seed = CompanionTurnEffectSeed::from_transition(&transition);
    effect_seed.actor = EffectActor::Companion;
    let replacement = CompanionStateReplacement {
        expected_session_revision: snapshot.session_revision,
        expected_relationship_revision: snapshot.relationship_revision,
        state: transition.current,
        applied_at: now,
    };
    Ok(Some(PreparedCompanionEdit::new(
        owner,
        replacement,
        effect_seed,
        turn_id,
    )?))
}

#[derive(Debug, thiserror::Error)]
pub enum CompanionTurnError {
    #[error("conversation operation failed: {0}")]
    Conversation(#[from] ConversationRepositoryError),
    #[error("character repository failed: {0}")]
    Character(#[from] CharacterRepositoryError),
    #[error("companion state repository failed: {0:?}")]
    State(CompanionStateRepositoryError),
    #[error("companion send repository failed: {0:?}")]
    Send(CompanionSendRepositoryError),
    #[error("companion continue repository failed: {0:?}")]
    Continue(CompanionContinueRepositoryError),
    #[error("companion character is missing")]
    CharacterMissing,
    #[error("companion emotion classification was cancelled")]
    Cancelled,
    #[error("the emotion model companion chats need is unavailable")]
    EmotionUnavailable,
    #[error("a companion send needs an emotion engine")]
    EmotionRequired,
    #[error("companion finalize repository failed: {0:?}")]
    Finalize(CompanionFinalizeRepositoryError),
    #[error("companion edit repository failed: {0:?}")]
    Edit(CompanionEditRepositoryError),
    #[error("companion effect repository failed: {0:?}")]
    Effect(CompanionTurnEffectRepositoryError),
}

impl From<CompanionTurnEffectRepositoryError> for CompanionTurnError {
    fn from(error: CompanionTurnEffectRepositoryError) -> Self {
        Self::Effect(error)
    }
}

impl From<CompanionFinalizeRepositoryError> for CompanionTurnError {
    fn from(error: CompanionFinalizeRepositoryError) -> Self {
        Self::Finalize(error)
    }
}

impl From<CompanionEditRepositoryError> for CompanionTurnError {
    fn from(error: CompanionEditRepositoryError) -> Self {
        Self::Edit(error)
    }
}

impl From<CompanionStateRepositoryError> for CompanionTurnError {
    fn from(error: CompanionStateRepositoryError) -> Self {
        Self::State(error)
    }
}

impl From<CompanionSendRepositoryError> for CompanionTurnError {
    fn from(error: CompanionSendRepositoryError) -> Self {
        Self::Send(error)
    }
}

impl From<CompanionContinueRepositoryError> for CompanionTurnError {
    fn from(error: CompanionContinueRepositoryError) -> Self {
        Self::Continue(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_text_preserves_part_order_and_ignores_non_text_parts() {
        let parts = vec![
            MessagePart::Text { text: "one".into() },
            MessagePart::MediaAsset {
                asset_id: lettuce_types::AssetId::new(),
                role: lettuce_conversations::MediaAssetRole::Attachment,
            },
            MessagePart::Text { text: "two".into() },
        ];
        assert_eq!(classification_text(&parts), "one\ntwo");
    }
}
