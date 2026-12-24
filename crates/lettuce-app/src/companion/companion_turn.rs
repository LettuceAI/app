use lettuce_characters::{CharacterRepository, RepositoryError as CharacterRepositoryError};
use lettuce_companions::{
    CompanionContinueRepositoryError, CompanionConversationContinuer, CompanionConversationSender,
    CompanionEditRepositoryError, CompanionFinalizeRepositoryError, CompanionSendRepositoryError,
    CompanionStateReplacement, CompanionStateRepository, CompanionStateRepositoryError,
    CompanionTurnEffectRepository, CompanionTurnEffectRepositoryError, CompanionTurnEffectSeed,
    CompanionTurnInput, EffectActor, GroupCompanionTurnWriter, MessageAuthor,
    PreparedCompanionContinue, PreparedCompanionEdit, PreparedCompanionReply,
    PreparedCompanionSend, PreparedGroupMessage, apply_turn,
};
use lettuce_conversations::{
    ContinueConversation, ContinueConversationResult, ConversationReader, ConversationRepository,
    ConversationRepositoryError, MessagePart, MessageRole, OperationKind, SendConversation,
    SendConversationResult,
};
use lettuce_jobs::handle::CancellationToken;
use lettuce_types::MessageId;
use lettuce_types::{ConversationId, TimestampMillis};

use super::group_companion_turn::prepare_group_message;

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
        + CharacterRepository
        + lettuce_characters::GroupRepository
        + lettuce_settings::GlobalSettingsStore
        + CompanionStateRepository
        + CompanionConversationContinuer,
    E: CompanionEmotionEngine + ?Sized,
{
    pub fn begin_continue(
        &self,
        command: &ContinueConversation,
        now: TimestampMillis,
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
            return self
                .sources
                .begin_continue(command, now)
                .map_err(Into::into);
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
        + CharacterRepository
        + lettuce_characters::GroupRepository
        + lettuce_characters::PersonaRepository
        + lettuce_settings::GlobalSettingsStore
        + CompanionStateRepository
        + CompanionConversationSender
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
            let prepared = prepare_group_message(
                self.sources,
                self.emotion,
                &aggregate.conversation,
                &text,
                now,
                cancellation,
            )?;
            return match prepared {
                Some(prepared) => self
                    .sources
                    .begin_group_companion_send(command, &prepared, now)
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
            companion_paused(&aggregate.conversation),
            &text,
            MessageAuthor::User,
            cancellation,
            command.conversation_id,
            &snapshot.state,
            &config,
            effective_now,
        )?;
        let effect_seed = CompanionTurnEffectSeed::from_transition(&transition);
        let prepared = PreparedCompanionSend::new(
            command.clone(),
            owner,
            CompanionStateReplacement {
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
        lettuce_companions::initial_runtime_state(&config.relationship_defaults),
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

/// The labels a message fires; none when the classifier is off or may be missing.
pub(crate) fn classification_fired<E>(
    emotion: Option<&E>,
    text: &str,
    cancellation: &CancellationToken,
    conversation_id: ConversationId,
) -> Result<Vec<String>, CompanionTurnError>
where
    E: CompanionEmotionEngine + ?Sized,
{
    let Some(engine) = emotion else {
        return Err(CompanionTurnError::EmotionRequired);
    };
    match engine.classify_emotion(text, cancellation) {
        Ok(Some(classification)) => Ok(classification.fired()),
        Ok(None) => Ok(Vec::new()),
        Err(CompanionEmotionGenerationError::Unavailable) if engine.requires_model() => {
            Err(CompanionTurnError::EmotionUnavailable)
        }
        Err(CompanionEmotionGenerationError::Unavailable) => {
            tracing::warn!(
                conversation_id = %conversation_id,
                "companion emotion classifier unavailable; using neutral update"
            );
            Ok(Vec::new())
        }
        Err(CompanionEmotionGenerationError::Cancelled) => Err(CompanionTurnError::Cancelled),
    }
}

/// Whether the chat's "pause relationship and emotions" switch is on.
pub(crate) fn companion_paused(conversation: &lettuce_conversations::Conversation) -> bool {
    conversation
        .current_settings
        .as_ref()
        .is_some_and(|settings| settings.companion_pause)
}

/// Classifies one message and applies it to the companion state: the user's at send, the companion's own at finalize. A paused chat keeps its state and is not classified.
#[allow(clippy::too_many_arguments)]
pub(crate) fn companion_turn_transition<E>(
    emotion: Option<&E>,
    paused: bool,
    text: &str,
    author: MessageAuthor,
    cancellation: &CancellationToken,
    conversation_id: ConversationId,
    state: &lettuce_companions::CompanionRuntimeState,
    config: &lettuce_companions::CompanionSoulConfig,
    effective_now: TimestampMillis,
) -> Result<lettuce_companions::CompanionTurnTransition, CompanionTurnError>
where
    E: CompanionEmotionEngine + ?Sized,
{
    if paused {
        return Ok(lettuce_companions::CompanionTurnTransition {
            previous: state.clone(),
            effect_baseline: state.clone(),
            current: state.clone(),
        });
    }
    let fired = classification_fired(emotion, text, cancellation, conversation_id)?;
    Ok(apply_turn(
        state,
        &config.soul.regulation_style,
        &config.relationship_defaults,
        &CompanionTurnInput {
            fired,
            author,
            now: effective_now,
        },
    ))
}

/// Classifies a finished reply and prepares its log row; a swipe (`existing_message_id`) restarts from that message's stored pre-state. `None` outside direct companion chats.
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
    let clock =
        crate::companion::companion_clock::conversation_clock_context(sources, conversation)
            .map_err(|_| CompanionTurnError::CharacterMissing)?;
    // Read, never create: the send already initialised the state. If it is gone
    // (reset between send and this reply), skip the companion effect rather than
    // resurrect initial state as a side effect outside the finalize transaction.
    let Some(snapshot) = CompanionStateRepository::get(sources, owner)? else {
        return Ok(None);
    };
    // A swipe starts from the message's stored pre-state so it never stacks.
    let base_state = match existing_message_id {
        Some(message_id) => match CompanionTurnEffectRepository::companion_pre_state_for_message(
            sources, owner, message_id,
        )? {
            Some(pre_state) => pre_state,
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
        companion_paused(conversation),
        reply_text,
        MessageAuthor::Companion,
        cancellation,
        conversation_id,
        &base_state,
        &config,
        effective_now,
    )?;
    let mut effect_seed = CompanionTurnEffectSeed::from_transition(&transition);
    effect_seed.actor = EffectActor::Companion;
    let replacement = CompanionStateReplacement {
        state: transition.current,
        applied_at: now,
    };
    Ok(Some(PreparedCompanionReply::new(
        owner,
        replacement,
        effect_seed,
    )?))
}

/// Recomputes the log row of the branch's last message (user or companion) from its
/// fixed `pre_state` when its text changes, so repeated changes never stack.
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
    let actor = match message_role {
        MessageRole::Assistant => EffectActor::Companion,
        MessageRole::User => EffectActor::User,
        _ => return Ok(None),
    };
    let aggregate = ConversationReader::get(sources, conversation_id)?;
    let conversation = &aggregate.conversation;
    let is_tail = aggregate
        .branches
        .iter()
        .find(|branch| branch.id == conversation.active_branch_id)
        .and_then(|branch| branch.head_message_id.or(branch.fork_message_id))
        == Some(message_id);
    if !is_tail {
        return Ok(None);
    }
    let Some(owner) = crate::companion::companion_clock::companion_state_owner(conversation) else {
        return Ok(None);
    };
    let Some(snapshot) = CompanionStateRepository::get(sources, owner)? else {
        return Ok(None);
    };
    let clock =
        crate::companion::companion_clock::conversation_clock_context(sources, conversation)
            .map_err(|_| CompanionTurnError::CharacterMissing)?;
    let config = CharacterRepository::get(sources, owner.character_id)?
        .ok_or(CompanionTurnError::CharacterMissing)?
        .character
        .defaults
        .companion_soul
        .unwrap_or_default();
    // A logged message is recomputed from its stored pre-state; one without a row starts from the current state.
    let base_state =
        CompanionTurnEffectRepository::companion_pre_state_for_message(sources, owner, message_id)?
            .unwrap_or_else(|| snapshot.state.clone());
    let effective_now = clock.effective_now(now);
    let transition = companion_turn_transition(
        emotion,
        companion_paused(conversation),
        new_text,
        match actor {
            EffectActor::Companion => MessageAuthor::Companion,
            _ => MessageAuthor::User,
        },
        cancellation,
        conversation_id,
        &base_state,
        &config,
        effective_now,
    )?;
    let mut effect_seed = CompanionTurnEffectSeed::from_transition(&transition);
    effect_seed.actor = actor;
    let replacement = CompanionStateReplacement {
        state: transition.current,
        applied_at: now,
    };
    Ok(Some(PreparedCompanionEdit::new(
        owner,
        replacement,
        effect_seed,
    )?))
}

/// What a finished reply or a changed last message writes to the companion log besides itself.
#[derive(Debug)]
pub(crate) enum CompanionLogWrite<D> {
    Direct(D),
    Group(PreparedGroupMessage),
    /// The effect of the new text is unknown: the one of the old text must not stand for it.
    Forget,
}

/// [`prepare_companion_reply`] for every chat kind. A group finds the state before the reply when it writes it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_reply_log<S, E>(
    sources: &S,
    emotion: Option<&E>,
    conversation: &lettuce_conversations::Conversation,
    existing_message_id: Option<MessageId>,
    reply_text: &str,
    cancellation: &CancellationToken,
    now: TimestampMillis,
) -> Result<Option<CompanionLogWrite<PreparedCompanionReply>>, CompanionTurnError>
where
    S: CharacterRepository
        + lettuce_characters::GroupRepository
        + lettuce_characters::PersonaRepository
        + lettuce_settings::GlobalSettingsStore
        + CompanionStateRepository
        + CompanionTurnEffectRepository
        + ?Sized,
    E: CompanionEmotionEngine + ?Sized,
{
    if conversation.kind.is_group() {
        return Ok(prepare_group_message(
            sources,
            emotion,
            conversation,
            reply_text,
            now,
            cancellation,
        )?
        .map(CompanionLogWrite::Group));
    }
    Ok(prepare_companion_reply(
        sources,
        emotion,
        conversation,
        conversation.id,
        existing_message_id,
        reply_text,
        cancellation,
        now,
    )?
    .map(CompanionLogWrite::Direct))
}

/// [`recompute_companion_tail`] for every chat kind.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_tail_log<S, E>(
    sources: &S,
    emotion: Option<&E>,
    conversation_id: ConversationId,
    message_id: MessageId,
    message_role: MessageRole,
    new_text: &str,
    cancellation: &CancellationToken,
    now: TimestampMillis,
) -> Result<Option<CompanionLogWrite<PreparedCompanionEdit>>, CompanionTurnError>
where
    S: ConversationReader
        + CharacterRepository
        + lettuce_characters::GroupRepository
        + lettuce_characters::PersonaRepository
        + lettuce_settings::GlobalSettingsStore
        + CompanionStateRepository
        + CompanionTurnEffectRepository,
    E: CompanionEmotionEngine + ?Sized,
{
    let aggregate = ConversationReader::get(sources, conversation_id)?;
    let conversation = &aggregate.conversation;
    if conversation.kind.is_group() {
        let is_tail = aggregate
            .branches
            .iter()
            .find(|branch| branch.id == conversation.active_branch_id)
            .and_then(|branch| branch.head_message_id.or(branch.fork_message_id))
            == Some(message_id);
        if !is_tail || !matches!(message_role, MessageRole::User | MessageRole::Assistant) {
            return Ok(None);
        }
        return Ok(prepare_group_message(
            sources,
            emotion,
            conversation,
            new_text,
            now,
            cancellation,
        )?
        .map(CompanionLogWrite::Group));
    }
    Ok(recompute_companion_tail(
        sources,
        emotion,
        conversation_id,
        message_id,
        message_role,
        new_text,
        cancellation,
        now,
    )?
    .map(CompanionLogWrite::Direct))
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
