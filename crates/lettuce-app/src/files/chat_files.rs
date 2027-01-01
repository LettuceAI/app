use lettuce_conversations::{ConversationKind, ParticipantRole};
use lettuce_transfer::{
    ChatImportRepositoryError, ChatJsonlError, ChatJsonlRole, LegacyIdScope,
    LegacyImportRepositoryError,
};
use lettuce_types::{CharacterId, ConversationId, TimestampMillis};
use uuid::Uuid;

use crate::legacy::legacy_direct_conversation_import::{
    ImportContext, LegacyConversationSource, SessionSettingsSource, TimelineMessage, TimelineSpeed,
    TimelineVariant, conversation_record, legacy_user, persona_selection, selected_model,
    session_settings,
};
use crate::{
    ConversationLaunchPlanner, DIRECT_LAUNCH_REQUEST_FORMAT_V1, DirectConversationLaunchRequest,
    DirectLaunchSources, LaunchSelection,
};

#[derive(Debug, thiserror::Error)]
pub enum ChatFileError {
    #[error(transparent)]
    Format(#[from] ChatJsonlError),
    #[error("TARGET_CHARACTER_REQUIRED")]
    TargetCharacterRequired,
    #[error(transparent)]
    Launch(#[from] crate::ConversationLaunchError),
    #[error("the chat could not be converted: {0}")]
    Convert(#[from] LegacyImportRepositoryError),
    #[error("chat import storage failed: {0}")]
    Repository(#[from] ChatImportRepositoryError),
    #[error("Session not found")]
    NotFound,
    #[error("UNRESOLVED_PARTICIPANTS:{0}")]
    UnresolvedParticipants(String),
    #[error("GROUP_CHAT_IMPORT_REQUIRES_CHARACTER_MAPPING")]
    GroupNeedsCharacters,
}

/// SillyTavern JSONL transcripts read into conversations.
#[derive(Debug)]
pub struct ChatFileCoordinator<'a, S: ?Sized> {
    sources: &'a S,
}

impl<'a, S: ?Sized> ChatFileCoordinator<'a, S> {
    #[must_use]
    pub const fn new(sources: &'a S) -> Self {
        Self { sources }
    }
}

/// The transcript's title, falling back past a blank header name, cut to the
/// longest title a conversation takes.
fn chat_title(chat: &lettuce_transfer::ChatJsonl, file_stem: Option<&str>) -> String {
    const MAX_TITLE_BYTES: usize = lettuce_types::limits::MAX_LABEL_BYTES;
    let mut title = [
        chat.metadata
            .as_ref()
            .and_then(|metadata| metadata.get("character_name"))
            .and_then(serde_json::Value::as_str),
        file_stem,
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|title| !title.is_empty())
    .unwrap_or("Imported Chat")
    .to_owned();
    if title.len() > MAX_TITLE_BYTES {
        let mut end = MAX_TITLE_BYTES;
        while !title.is_char_boundary(end) {
            end -= 1;
        }
        title.truncate(end);
    }
    title
}

struct ImportedLine {
    source_id: String,
    role: &'static str,
    content: String,
    created_at: i64,
    variants: Vec<(String, String)>,
    selected: Option<String>,
}

#[derive(Debug)]
pub struct PreparedChatFile {
    pub group: Option<lettuce_characters::CreateGroupPlan>,
    pub record: lettuce_transfer::LegacyConversationRecord,
    pub companion: Option<(
        lettuce_companions::CompanionStateOwner,
        lettuce_companions::CompanionRuntimeState,
    )>,
}

impl<S> ChatFileCoordinator<'_, S>
where
    S: DirectLaunchSources,
{
    pub fn prepare_direct(
        &self,
        chat: lettuce_transfer::ChatJsonl,
        file_stem: Option<&str>,
        character_id: Option<CharacterId>,
        now: TimestampMillis,
    ) -> Result<PreparedChatFile, ChatFileError> {
        let character_id = character_id.ok_or(ChatFileError::TargetCharacterRequired)?;
        let source_id = Uuid::new_v4().to_string();
        let scope = LegacyIdScope::new();
        let context = ImportContext::fresh(scope);
        let lines = imported_lines(&chat);
        let request = DirectConversationLaunchRequest {
            format_version: DIRECT_LAUNCH_REQUEST_FORMAT_V1,
            title: chat_title(&chat, file_stem),
            user: legacy_user(),
            character_id,
            scene: LaunchSelection::Disabled,
            starter: LaunchSelection::Disabled,
            persona: persona_selection(false, None, &context)?,
            operation_key: lettuce_conversations::IdempotencyKey::new(format!(
                "chat-import.{}",
                scope.source("conversation", &source_id)
            ))
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?,
        };
        let (prepared, launch_companion, time_awareness) =
            ConversationLaunchPlanner::new(self.sources).prepare_direct_parts(&request)?;
        let (plan, mut snapshots) = prepared.into_parts();
        let conversation_id = ConversationId::from_uuid(scope.source("conversation", &source_id));
        let character = plan
            .participants
            .iter()
            .find(|participant| participant.role == ParticipantRole::Character)
            .map(|participant| participant.id)
            .ok_or(LegacyImportRepositoryError::InvalidInput)?;
        let ConversationKind::Direct(details) = &plan.kind else {
            return Err(LegacyImportRepositoryError::InvalidInput.into());
        };
        let model_settings = lettuce_models::ModelSettingsLayer::default();
        let (settings, settings_snapshots) = session_settings(
            self.sources,
            &source_id,
            &context,
            SessionSettingsSource {
                author_note: chat.author_note(),
                prompt_source_id: None,
                prompt_purposes: &[
                    lettuce_context::PromptPurpose::DirectChat,
                    lettuce_context::PromptPurpose::CompanionChat,
                ],
                prompt_snapshot_purpose: lettuce_conversations::PromptPurposeSnapshot::Direct,
                lorebook_source_ids: None,
                speaker_selection: None,
                memory: None,
                persona_disabled: false,
                disable_character_lorebooks: None,
                participant_overrides: lettuce_conversations::ParticipantOverrides::default(),
                model_settings: &model_settings,
                background: None,
                companion_clock: time_awareness.then(|| {
                    lettuce_conversations::ConversationClockSettings {
                        time_awareness_enabled: true,
                        ..Default::default()
                    }
                }),
            },
        )?;
        snapshots.extend(settings_snapshots);
        let record = conversation_record(
            self.sources,
            LegacyConversationSource {
                source_id: &source_id,
                origin: None,
                title: plan.title.clone(),
                kind: plan.kind.clone(),
                participants: plan.participants.clone(),
                initial_timeline: &plan.initial_timeline.entries,
                snapshots,
                model: selected_model(&details.model),
                archived: false,
                created_at: now.get(),
                updated_at: now.get(),
                messages: lines
                    .iter()
                    .map(|line| TimelineMessage {
                        source_id: &line.source_id,
                        role: line.role,
                        content: &line.content,
                        created_at: line.created_at,
                        effective_at: None,
                        visible_in_chat: true,
                        pinned: false,
                        scene_edited: false,
                        author: (line.role == "assistant").then_some(character),
                        model_source_id: None,
                        selected_variant_source_id: line.selected.as_deref(),
                        reasoning: None,
                        attachments_json: "[]",
                        usage: (None, None, None),
                        speed: TimelineSpeed::default(),
                        variants: line
                            .variants
                            .iter()
                            .map(|(id, content)| TimelineVariant {
                                source_id: Some(id),
                                content,
                                created_at: line.created_at,
                                model_source_id: None,
                                prompt_tokens: None,
                                completion_tokens: None,
                                total_tokens: None,
                                reasoning: None,
                                attachments_json: None,
                                author: Some(character),
                                speed: TimelineSpeed::default(),
                            })
                            .collect(),
                    })
                    .collect(),
                memory: None,
                memory_texts: None,
                memory_summary: None,
                memory_summary_token_count: 0,
                memory_tool_events: None,
                settings,
            },
            &context,
        )?;
        let companion = launch_companion.map(|(owner, initial, _)| {
            (
                lettuce_companions::CompanionStateOwner {
                    conversation_id,
                    ..owner
                },
                initial,
            )
        });
        Ok(PreparedChatFile {
            group: None,
            record,
            companion,
        })
    }
}

impl<S> ChatFileCoordinator<'_, S>
where
    S: crate::GroupLaunchSources,
{
    pub fn prepare_group(
        &self,
        chat: lettuce_transfer::ChatJsonl,
        participants: &std::collections::BTreeMap<String, CharacterId>,
        now: TimestampMillis,
    ) -> Result<PreparedChatFile, ChatFileError> {
        use lettuce_characters::{CharacterRepository, GroupMember, GroupProfile};
        let mut unresolved = Vec::new();
        let mut speakers = std::collections::BTreeMap::new();
        for speaker in chat.speakers() {
            let character = match participants.get(&speaker).copied() {
                Some(id) => CharacterRepository::get(self.sources, id)
                    .map_err(|error| {
                        tracing::warn!(%error, "character lookup for the chat import failed");
                        ChatFileError::Repository(ChatImportRepositoryError::Storage {
                            reason: "character lookup for the chat import failed",
                        })
                    })?
                    .filter(|details| {
                        details.character.status == lettuce_characters::LifecycleStatus::Active
                    })
                    .map(|details| details.character.id),
                None => None,
            };
            match character {
                Some(id) => {
                    speakers.insert(speaker, id);
                }
                None => unresolved.push(speaker),
            }
        }
        if !unresolved.is_empty() {
            return Err(ChatFileError::UnresolvedParticipants(unresolved.join(", ")));
        }
        let mut members = Vec::new();
        for id in speakers.values() {
            if !members.contains(id) {
                members.push(*id);
            }
        }
        match members.as_slice() {
            [] => return Err(ChatFileError::GroupNeedsCharacters),
            [only] => return self.prepare_direct(chat, None, Some(*only), now),
            _ => {}
        }
        let title = group_chat_title(&chat)
            .unwrap_or("Imported Group Chat")
            .to_owned();
        let group = lettuce_characters::CreateGroupPlan {
            group: GroupProfile::new(
                lettuce_types::GroupId::new(),
                title.clone(),
                members
                    .iter()
                    .enumerate()
                    .map(|(ordinal, character_id)| GroupMember {
                        character_id: *character_id,
                        ordinal: u32::try_from(ordinal).unwrap_or(u32::MAX),
                        muted: false,
                        model_profile_override: None,
                    })
                    .collect(),
                now,
            )
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?,
            starting_scene: None,
        };
        let record = self.group_record(
            &chat,
            &speakers,
            title,
            group.group.id,
            Some(lettuce_characters::GroupDetails {
                group: group.group.clone(),
                starting_scene: None,
            }),
            now,
        )?;
        Ok(PreparedChatFile {
            group: Some(group),
            record,
            companion: None,
        })
    }

    /// A transcript as a chat of the stored group `group_id`, launched the
    /// way a new chat of that group is. Every assistant speaker must map in
    /// `speakers` to one of the group's members.
    pub fn prepare_existing_group(
        &self,
        chat: lettuce_transfer::ChatJsonl,
        speakers: &std::collections::BTreeMap<String, CharacterId>,
        group_id: lettuce_types::GroupId,
        now: TimestampMillis,
    ) -> Result<PreparedChatFile, ChatFileError> {
        let unmapped = chat
            .speakers()
            .into_iter()
            .filter(|speaker| !speakers.contains_key(speaker))
            .collect::<Vec<_>>();
        if !unmapped.is_empty() {
            return Err(ChatFileError::UnresolvedParticipants(unmapped.join(", ")));
        }
        let title = group_chat_title(&chat).unwrap_or_default().to_owned();
        let record = self.group_record(&chat, speakers, title, group_id, None, now)?;
        Ok(PreparedChatFile {
            group: None,
            record,
            companion: None,
        })
    }

    /// Plans a chat of `group_id` (the stored group, or `provided` when the
    /// group is created with it) and records the transcript in it, each
    /// assistant line authored by the member its speaker maps to.
    fn group_record(
        &self,
        chat: &lettuce_transfer::ChatJsonl,
        speakers: &std::collections::BTreeMap<String, CharacterId>,
        title: String,
        group_id: lettuce_types::GroupId,
        provided: Option<lettuce_characters::GroupDetails>,
        now: TimestampMillis,
    ) -> Result<lettuce_transfer::LegacyConversationRecord, ChatFileError> {
        let source_id = Uuid::new_v4().to_string();
        let scope = LegacyIdScope::new();
        let context = ImportContext::fresh(scope);
        let request = crate::GroupConversationLaunchRequest {
            format_version: crate::GROUP_LAUNCH_REQUEST_FORMAT_V1,
            title,
            user: legacy_user(),
            group_id,
            persona: persona_selection(false, None, &context)?,
            operation_key: lettuce_conversations::IdempotencyKey::new(format!(
                "chat-import.{}",
                scope.source("conversation", &source_id)
            ))
            .map_err(|_| LegacyImportRepositoryError::InvalidInput)?,
        };
        let planner = ConversationLaunchPlanner::new(self.sources);
        let prepared = match provided {
            Some(group) => planner.prepare_new_group(&request, group, now)?,
            None => planner.prepare_group(&request, now)?,
        };
        let (plan, mut snapshots) = prepared.into_parts();
        let authors = plan
            .participants
            .iter()
            .filter_map(|participant| match participant.source {
                lettuce_conversations::ParticipantSource::Character(id) => {
                    Some((id, participant.id))
                }
                _ => None,
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        let outside = speakers
            .iter()
            .filter(|(_, character)| !authors.contains_key(*character))
            .map(|(speaker, _)| speaker.as_str())
            .collect::<Vec<_>>();
        if !outside.is_empty() {
            return Err(ChatFileError::UnresolvedParticipants(outside.join(", ")));
        }
        let ConversationKind::Group(details) = &plan.kind else {
            return Err(LegacyImportRepositoryError::InvalidInput.into());
        };
        let (settings, settings_snapshots) = session_settings(
            self.sources,
            &source_id,
            &context,
            SessionSettingsSource {
                author_note: chat.author_note(),
                prompt_source_id: None,
                prompt_purposes: &[lettuce_context::PromptPurpose::GroupChatRoleplay],
                prompt_snapshot_purpose:
                    lettuce_conversations::PromptPurposeSnapshot::GroupRoleplay,
                lorebook_source_ids: None,
                speaker_selection: None,
                memory: None,
                persona_disabled: false,
                disable_character_lorebooks: None,
                participant_overrides: lettuce_conversations::ParticipantOverrides::default(),
                model_settings: &lettuce_models::ModelSettingsLayer::default(),
                background: None,
                companion_clock: None,
            },
        )?;
        snapshots.extend(settings_snapshots);
        let model = selected_model(&details.group.model).or_else(|| {
            details
                .group
                .members
                .iter()
                .find_map(|member| selected_model(&member.model_override))
        });
        let lines = imported_lines(chat);
        let author = |message: &lettuce_transfer::ChatJsonlMessage| {
            (message.role == ChatJsonlRole::Assistant)
                .then_some(message.name.as_ref())
                .flatten()
                .and_then(|name| speakers.get(name))
                .and_then(|character| authors.get(character))
                .copied()
        };
        let speaking = chat
            .messages
            .iter()
            .filter(|message| message.content.is_some())
            .map(author)
            .collect::<Vec<_>>();
        let record = conversation_record(
            self.sources,
            LegacyConversationSource {
                source_id: &source_id,
                origin: None,
                title: plan.title.clone(),
                kind: plan.kind.clone(),
                participants: plan.participants.clone(),
                initial_timeline: &plan.initial_timeline.entries,
                snapshots,
                model,
                archived: false,
                created_at: now.get(),
                updated_at: now.get(),
                messages: lines
                    .iter()
                    .zip(&speaking)
                    .map(|(line, author)| TimelineMessage {
                        source_id: &line.source_id,
                        role: line.role,
                        content: &line.content,
                        created_at: line.created_at,
                        effective_at: None,
                        visible_in_chat: true,
                        pinned: false,
                        scene_edited: false,
                        author: *author,
                        model_source_id: None,
                        selected_variant_source_id: line.selected.as_deref(),
                        reasoning: None,
                        attachments_json: "[]",
                        usage: (None, None, None),
                        speed: TimelineSpeed::default(),
                        variants: line
                            .variants
                            .iter()
                            .map(|(id, content)| TimelineVariant {
                                source_id: Some(id),
                                content,
                                created_at: line.created_at,
                                model_source_id: None,
                                prompt_tokens: None,
                                completion_tokens: None,
                                total_tokens: None,
                                reasoning: None,
                                attachments_json: Some("[]"),
                                author: *author,
                                speed: TimelineSpeed::default(),
                            })
                            .collect(),
                    })
                    .collect(),
                memory: None,
                memory_texts: None,
                memory_summary: None,
                memory_summary_token_count: 0,
                memory_tool_events: None,
                settings,
            },
            &context,
        )?;
        Ok(record)
    }
}

/// The transcript header's non-blank `character_name`.
fn group_chat_title(chat: &lettuce_transfer::ChatJsonl) -> Option<&str> {
    chat.metadata
        .as_ref()
        .and_then(|metadata| metadata.get("character_name"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())
}

fn imported_lines(chat: &lettuce_transfer::ChatJsonl) -> Vec<ImportedLine> {
    chat.messages
        .iter()
        .filter_map(|message| {
            let content = message.content.clone()?;
            let mut variants = message
                .swipes
                .iter()
                .map(|swipe| (Uuid::new_v4().to_string(), swipe.clone()))
                .collect::<Vec<_>>();
            let selected = if variants.is_empty() {
                None
            } else {
                let index = message
                    .swipe_id
                    .filter(|index| *index < variants.len())
                    .or_else(|| variants.iter().position(|(_, text)| *text == content))
                    .unwrap_or_else(|| {
                        variants.push((Uuid::new_v4().to_string(), content.clone()));
                        variants.len() - 1
                    });
                Some(variants[index].0.clone())
            };
            Some(ImportedLine {
                source_id: Uuid::new_v4().to_string(),
                role: match message.role {
                    ChatJsonlRole::User => "user",
                    ChatJsonlRole::Assistant => "assistant",
                    ChatJsonlRole::System => "system",
                },
                content,
                created_at: message.created_at,
                variants,
                selected,
            })
        })
        .collect()
}

/// A transcript ready to save: its file name and JSONL text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportedChatFile {
    pub filename: String,
    pub content: String,
}

impl<S> ChatFileCoordinator<'_, S>
where
    S: lettuce_conversations::ConversationReader
        + lettuce_characters::CharacterRepository
        + lettuce_characters::PersonaRepository
        + lettuce_characters::GroupRepository
        + ?Sized,
{
    /// The chat's active branch as a SillyTavern JSONL transcript: the
    /// shown content of each message, other candidates as swipes, speakers by
    /// their current names.
    pub fn export(
        &self,
        conversation_id: ConversationId,
        now: TimestampMillis,
    ) -> Result<ExportedChatFile, ChatFileError> {
        use lettuce_conversations::{
            ConversationReader, MessagePart, MessageRenderSource, MessageRole, ParticipantSource,
        };
        let conversation = ConversationReader::get(self.sources, conversation_id)
            .map_err(|_| ChatFileError::NotFound)?
            .conversation;
        let mut items = Vec::new();
        let mut request = lettuce_types::PageRequest {
            cursor: None,
            limit: lettuce_types::PageLimit::new(200),
        };
        loop {
            let page = ConversationReader::timeline_page(
                self.sources,
                conversation_id,
                conversation.active_branch_id,
                &request,
            )
            .map_err(|_| ChatFileError::NotFound)?;
            items.extend(page.items);
            match page.next_cursor {
                Some(cursor) => request.cursor = Some(cursor),
                None => break,
            }
        }
        items.reverse();
        items.retain(|item| {
            item.message.visibility != lettuce_conversations::MessageVisibility::Tombstoned
        });
        let text = |parts: &[MessagePart]| {
            parts
                .iter()
                .filter_map(|part| match part {
                    MessagePart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>()
        };
        let character_name = |id: CharacterId, fallback: &str| {
            lettuce_characters::CharacterRepository::get(self.sources, id)
                .ok()
                .flatten()
                .map_or_else(
                    || fallback.to_owned(),
                    |details| details.character.profile.name,
                )
        };
        let names = conversation
            .participants
            .iter()
            .map(|participant| {
                let name = match participant.source {
                    ParticipantSource::Character(id) => {
                        character_name(id, &participant.display_name)
                    }
                    _ => participant.display_name.clone(),
                };
                (participant.id, name)
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        let (group, character) = match &conversation.kind {
            ConversationKind::Direct(details) => (
                false,
                character_name(details.character.source_id, &details.character.name),
            ),
            ConversationKind::Group(_) => (true, conversation.title.clone()),
        };
        let live_group = crate::generation::live_sources::live_group(self.sources, &conversation)
            .map_err(|_| ChatImportRepositoryError::Storage {
            reason: "group lookup failed",
        })?;
        let user_name = crate::generation::live_sources::live_persona(
            self.sources,
            &conversation,
            live_group.as_ref().and_then(|group| group.profile.as_ref()),
        )
        .map_err(|_| ChatImportRepositoryError::Storage {
            reason: "persona lookup failed",
        })?
        .map_or_else(|| "User".to_owned(), |persona| persona.title);
        let mut lines = Vec::with_capacity(items.len());
        for item in &items {
            let message = &item.message;
            let shown = match (&message.active_render_source, &item.active_candidate) {
                (MessageRenderSource::Candidate(_), Some(candidate)) => text(&candidate.parts),
                _ => item
                    .active_revision
                    .as_ref()
                    .map(|revision| text(&revision.parts))
                    .unwrap_or_default(),
            };
            let candidates = if message.role == MessageRole::Assistant {
                let mut candidates = Vec::new();
                let mut request = lettuce_types::PageRequest {
                    cursor: None,
                    limit: lettuce_types::PageLimit::new(200),
                };
                loop {
                    let page =
                        ConversationReader::page_candidates(self.sources, message.id, &request)
                            .map_err(|_| ChatFileError::NotFound)?;
                    candidates.extend(page.items);
                    match page.next_cursor {
                        Some(cursor) => request.cursor = Some(cursor),
                        None => break,
                    }
                }
                if candidates.len() > 1 {
                    let mut parts = candidates
                        .iter_mut()
                        .map(|candidate| (candidate.id, &mut candidate.parts))
                        .collect::<std::collections::BTreeMap<_, _>>();
                    request.cursor = None;
                    loop {
                        let page = ConversationReader::page_message_revisions(
                            self.sources,
                            message.id,
                            &request,
                        )
                        .map_err(|_| ChatFileError::NotFound)?;
                        for revision in page.items {
                            if let Some(id) = revision.supersedes_candidate_id
                                && let Some(target) = parts.get_mut(&id)
                            {
                                **target = revision.parts;
                            }
                        }
                        match page.next_cursor {
                            Some(cursor) => request.cursor = Some(cursor),
                            None => break,
                        }
                    }
                }
                candidates.sort_by_key(|candidate| candidate.ordinal);
                candidates
            } else {
                Vec::new()
            };
            let selected = item
                .active_candidate
                .as_ref()
                .map(|candidate| candidate.id)
                .or_else(|| item.active_revision.as_ref()?.supersedes_candidate_id)
                .map(|id| id.to_string());
            let (content, swipes) = if candidates.len() < 2 {
                (shown, None)
            } else if group
                && matches!(
                    message.active_render_source,
                    MessageRenderSource::Candidate(_)
                )
            {
                lettuce_transfer::group_chat_content(
                    shown,
                    candidates
                        .iter()
                        .map(|candidate| (candidate.id.to_string(), text(&candidate.parts)))
                        .collect(),
                    selected.as_deref(),
                )
            } else {
                let swipes = lettuce_transfer::direct_chat_swipes(
                    &shown,
                    &candidates
                        .iter()
                        .map(|candidate| (Some(candidate.id.to_string()), text(&candidate.parts)))
                        .collect::<Vec<_>>(),
                    selected.as_deref(),
                );
                (shown, swipes)
            };
            let (name, is_user, is_system) = match message.role {
                MessageRole::User => (user_name.clone(), true, false),
                MessageRole::System => ("System".to_owned(), false, true),
                _ if group => (
                    message
                        .author_participant_id
                        .and_then(|id| names.get(&id).cloned())
                        .unwrap_or_else(|| "Character".to_owned()),
                    false,
                    false,
                ),
                _ => (character.clone(), false, false),
            };
            let source_parts = match &message.active_render_source {
                MessageRenderSource::Candidate(_) => item
                    .active_candidate
                    .as_ref()
                    .map(|candidate| candidate.parts.as_slice()),
                MessageRenderSource::Revision(_) => item
                    .active_revision
                    .as_ref()
                    .map(|revision| revision.parts.as_slice()),
            };
            let name = source_parts
                .and_then(|parts| {
                    parts.iter().find_map(|part| match part {
                        MessagePart::Annotation { annotation } => match &annotation.payload {
                            lettuce_conversations::AnnotationPayload::HistoricalSpeaker {
                                name,
                                ..
                            } => Some(name.clone()),
                            _ => None,
                        },
                        _ => None,
                    })
                })
                .unwrap_or(name);
            lines.push(lettuce_transfer::ChatJsonlLine {
                name,
                is_user,
                is_system,
                created_at: message.effective_time.get(),
                content,
                swipes,
            });
        }
        let header = lettuce_transfer::ChatJsonlHeader {
            user_name,
            character_name: character,
            created_at: items
                .first()
                .map_or(now.get(), |item| item.message.effective_time.get()),
            group,
            author_note: conversation
                .current_settings
                .as_ref()
                .and_then(|settings| settings.author_note.clone()),
        };
        Ok(ExportedChatFile {
            filename: lettuce_transfer::chat_jsonl_filename(&conversation.title, group, now.get()),
            content: lettuce_transfer::export_chat_jsonl(&header, &lines),
        })
    }
}

#[cfg(test)]
mod tests {
    use lettuce_characters::{
        Character, CharacterDefaults, CharacterMedia, CharacterPresentationV1, CharacterProfile,
        CharacterProvenance, CharacterRepository, CreateCharacterPlan,
    };
    use lettuce_conversations::{ConversationReader, MessageRole};

    use super::*;

    fn character(backend: &crate::AppBackend, companion: bool) -> CharacterId {
        named(backend, "Ada", companion)
    }

    fn named(backend: &crate::AppBackend, name: &str, companion: bool) -> CharacterId {
        named_database(backend.database(), name, companion)
    }

    fn named_database(
        database: &lettuce_database::Database,
        name: &str,
        companion: bool,
    ) -> CharacterId {
        let id = CharacterId::new();
        let mut defaults = CharacterDefaults::default();
        if companion {
            defaults.interaction_mode = lettuce_characters::InteractionMode::Companion;
            defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
        }
        let character = Character::new(
            id,
            CharacterProfile {
                name: name.into(),
                nickname: None,
                description: Some("Keeper".into()),
                definition: None,
                design_description: None,
                scenario: None,
            },
            CharacterProvenance::default(),
            defaults,
            CharacterPresentationV1::default(),
            None,
            CharacterMedia::default(),
            TimestampMillis::new(1),
        )
        .expect("character");
        CharacterRepository::create(
            database,
            CreateCharacterPlan {
                character,
                scenes: Vec::new(),
                variants: Vec::new(),
                starters: Vec::new(),
            },
        )
        .expect("create character");
        id
    }

    fn apply(
        database: &lettuce_database::Database,
        prepared: Result<PreparedChatFile, ChatFileError>,
        now: TimestampMillis,
    ) -> Result<ConversationId, ChatFileError> {
        let prepared = prepared?;
        let id = prepared.record.history.aggregate.conversation.id;
        let key = id.to_string();
        database
            .commit_api_operation::<(), lettuce_database::ApiOperationError>(
                "import_chat_apply",
                &key,
                &key,
                now,
                |scope| {
                    scope
                        .import_chat(prepared.group, prepared.record, prepared.companion, now)
                        .map_err(|_| lettuce_database::ApiOperationError::Storage {
                            reason: "simulated failure",
                        })
                },
            )
            .map_err(|_| ChatImportRepositoryError::Storage {
                reason: "simulated failure",
            })?;
        Ok(id)
    }

    #[test]
    fn transcript_uses_the_persona_the_chat_now_follows() {
        use lettuce_characters::PersonaRepository;

        let now = TimestampMillis::new(100);
        let backend = crate::AppBackend::open_in_memory(now).expect("backend");
        let database = backend.database();
        let model = crate::launch::tests::seed_model(
            database,
            lettuce_models::ProviderProtocol::Anthropic,
            "anthropic",
        );
        crate::launch::tests::set_application_default_model(database, model);
        let files = backend.chat_files();
        let chat = lettuce_transfer::parse_chat_jsonl(r#"{"is_user":true,"mes":"Hi"}"#, 50)
            .expect("parse");
        let id = apply(
            database,
            files.prepare_direct(chat, None, Some(character(&backend, false)), now),
            now,
        )
        .expect("import");
        let persona = crate::launch::tests::seed_persona(database, "Mara");
        let revision = PersonaRepository::get_default_snapshot(database)
            .expect("default")
            .state
            .revision;
        PersonaRepository::set_default(database, persona, revision, now).expect("set default");
        let file = files.export(id, now).expect("export");
        let parsed = lettuce_transfer::parse_chat_jsonl(&file.content, 0).expect("parse");
        assert_eq!(parsed.metadata.expect("header")["user_name"], "Mara");
        assert_eq!(parsed.messages[0].name.as_deref(), Some("Mara"));
    }

    #[test]
    fn transcript_exports_each_swipe_as_it_appears_after_editing() {
        use lettuce_conversations::{
            ChooseCandidate, ConversationRepository, EditMessage, MessageEditDraft, MessagePart,
            MessageVisibility,
        };
        let now = TimestampMillis::new(100);
        let backend = crate::AppBackend::open_in_memory(now).expect("backend");
        let database = backend.database();
        let model = crate::launch::tests::seed_model(
            database,
            lettuce_models::ProviderProtocol::Anthropic,
            "anthropic",
        );
        crate::launch::tests::set_application_default_model(database, model);
        let raw = [
            r#"{"is_user":true,"mes":"Hi"}"#,
            r#"{"mes":"Second","swipes":["First","Second"],"swipe_id":1}"#,
        ]
        .join("\n");
        let files = backend.chat_files();
        let prepared = files
            .prepare_direct(
                lettuce_transfer::parse_chat_jsonl(&raw, 50).expect("parse"),
                None,
                Some(character(&backend, false)),
                now,
            )
            .expect("prepare");
        let reply = &prepared.record.history.messages[1];
        let message_id = reply.message.id;
        let candidate_id = reply.candidates[0].id;
        let conversation_id = apply(database, Ok(prepared), now).expect("import");
        let revision = || {
            ConversationReader::get(database, conversation_id)
                .expect("conversation")
                .conversation
                .revision
        };
        let operation = |key: &str| {
            crate::conversation::edit_operation(key.into(), &[key.as_bytes()]).expect("operation")
        };
        let edit = |text: &str| {
            database
                .edit_message(
                    &EditMessage {
                        conversation_id,
                        message_id,
                        expected_revision: revision(),
                        operation: operation(text),
                        draft: MessageEditDraft {
                            parts: vec![MessagePart::Text { text: text.into() }],
                            visibility: MessageVisibility::Visible,
                            pinned: false,
                            scene_edited: false,
                        },
                    },
                    now,
                )
                .expect("edit");
        };
        edit("Revised");
        edit("Final");
        database
            .choose_candidate(
                &ChooseCandidate {
                    conversation_id,
                    message_id,
                    candidate_id,
                    expected_revision: revision(),
                    operation: operation("choose"),
                },
                now,
            )
            .expect("select first");
        edit("Updated");
        let file = files.export(conversation_id, now).expect("export");
        let chat = lettuce_transfer::parse_chat_jsonl(&file.content, 0).expect("parse");
        assert_eq!(chat.messages[1].content.as_deref(), Some("Updated"));
        assert_eq!(chat.messages[1].swipes, ["Updated", "Final"]);
        assert_eq!(chat.messages[1].swipe_id, Some(0));
    }

    #[test]
    fn transcript_keeps_shown_text_when_swipe_selection_is_missing_or_invalid() {
        let raw = [
            r#"{"name":"Ada","mes":"Second","swipes":["First","Second"]}"#,
            r#"{"name":"Ada","mes":"Edited","swipes":["Before"],"swipe_id":4}"#,
        ]
        .join("\n");
        let chat = lettuce_transfer::parse_chat_jsonl(&raw, 40).expect("parse");
        let lines = imported_lines(&chat);
        for line in &lines {
            let selected = line
                .variants
                .iter()
                .find(|(id, _)| Some(id) == line.selected.as_ref());
            assert_eq!(selected.map(|(_, text)| text), Some(&line.content));
        }
        assert_eq!(lines[0].variants.len(), 2);
        assert_eq!(lines[1].variants[0].1, "Before");
    }

    #[test]
    fn unnamed_group_speaker_can_be_mapped_to_a_character() {
        let backend = crate::AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let model = crate::launch::tests::seed_model(
            backend.database(),
            lettuce_models::ProviderProtocol::Anthropic,
            "anthropic",
        );
        crate::launch::tests::set_application_default_model(backend.database(), model);
        let raw = [
            r#"{"name":"Ada","mes":"Hi"}"#,
            r#"{"name":"Ben","mes":"Hey"}"#,
            r#"{"mes":"Hello both"}"#,
        ]
        .join("\n");
        let chat = lettuce_transfer::parse_chat_jsonl(&raw, 40).expect("parse");
        let map = std::collections::BTreeMap::from([
            ("Ada".to_owned(), character(&backend, false)),
            ("Ben".to_owned(), named(&backend, "Ben", false)),
            ("Character".to_owned(), named(&backend, "Sam", false)),
        ]);
        assert!(chat.speakers().contains("Character"));
        let files = backend.chat_files();
        let now = TimestampMillis::new(50);
        let id = apply(
            backend.database(),
            files.prepare_group(chat, &map, now),
            now,
        )
        .expect("import group");
        let exported = files.export(id, now).expect("export");
        let parsed = lettuce_transfer::parse_chat_jsonl(&exported.content, 0).expect("parse");
        assert_eq!(parsed.messages[2].name.as_deref(), Some("Sam"));
    }

    #[test]
    fn a_transcript_becomes_a_chat_with_the_chosen_character() {
        let backend = crate::AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let model = crate::launch::tests::seed_model(
            backend.database(),
            lettuce_models::ProviderProtocol::Anthropic,
            "openai",
        );
        crate::launch::tests::set_application_default_model(backend.database(), model);
        let character_id = character(&backend, false);
        let blank = r#"{"user_name":"You","character_name":"  ","chat_metadata":{}}"#.to_owned()
            + "\n"
            + r#"{"name":"You","is_user":true,"mes":"Hi"}"#;
        let untitled = apply(
            backend.database(),
            backend.chat_files().prepare_direct(
                lettuce_transfer::parse_chat_jsonl(&blank, 40).expect("parse transcript"),
                Some("night"),
                Some(character_id),
                TimestampMillis::new(40),
            ),
            TimestampMillis::new(40),
        )
        .expect("blank header");
        assert_eq!(
            ConversationReader::get(backend.database(), untitled)
                .expect("untitled")
                .conversation
                .title,
            "night"
        );
        let raw = [
            r#"{"user_name":"You","character_name":"Harbour night","create_date":"2026-01-02T03:04:05.000Z","chat_metadata":{}}"#,
            r#"{"name":"You","is_user":true,"is_system":false,"send_date":"2026-01-02T03:04:05.000Z","mes":"Hello"}"#,
            r#"{"name":"Ada","is_user":false,"is_system":false,"send_date":"2026-01-02T03:04:06.000Z","mes":"Second","swipes":["First","Second"],"swipe_id":1}"#,
            r#"{"name":"Ada","is_user":false,"is_system":false,"send_date":"2026-01-02T03:04:07.000Z","mes":"   "}"#,
        ]
        .join("\n");
        let files = backend.chat_files();
        assert!(matches!(
            apply(
                backend.database(),
                files.prepare_direct(
                    lettuce_transfer::parse_chat_jsonl(&raw, 50).expect("parse transcript"),
                    None,
                    None,
                    TimestampMillis::new(50)
                ),
                TimestampMillis::new(50)
            ),
            Err(ChatFileError::TargetCharacterRequired)
        ));
        let conversation_id = apply(
            backend.database(),
            files.prepare_direct(
                lettuce_transfer::parse_chat_jsonl(&raw, 50).expect("parse transcript"),
                Some("file"),
                Some(character_id),
                TimestampMillis::new(50),
            ),
            TimestampMillis::new(50),
        )
        .expect("import");
        let stored = ConversationReader::get(backend.database(), conversation_id)
            .expect("conversation")
            .conversation;
        assert_eq!(stored.title, "Harbour night");
        let timeline = ConversationReader::timeline_page(
            backend.database(),
            conversation_id,
            stored.active_branch_id,
            &lettuce_types::PageRequest {
                cursor: None,
                limit: lettuce_types::PageLimit::new(50),
            },
        )
        .expect("timeline");
        let roles = timeline
            .items
            .iter()
            .map(|item| item.message.role)
            .collect::<Vec<_>>();
        assert_eq!(roles, vec![MessageRole::Assistant, MessageRole::User]);
        let exported = files
            .export(conversation_id, TimestampMillis::new(70))
            .expect("export");
        assert_eq!(
            exported.filename,
            "chat_harbour_night_19700101_000000.jsonl"
        );
        let parsed = lettuce_transfer::parse_chat_jsonl(&exported.content, 0).expect("parse");
        assert_eq!(
            parsed
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("character_name"))
                .and_then(serde_json::Value::as_str),
            Some("Ada")
        );
        assert_eq!(parsed.author_note(), None);
        assert_eq!(parsed.messages.len(), 2);
        assert_eq!(parsed.messages[0].content.as_deref(), Some("Hello"));
        assert_eq!(parsed.messages[1].content.as_deref(), Some("Second"));
        assert_eq!(parsed.messages[1].swipes, vec!["First", "Second"]);
        assert_eq!(parsed.messages[1].swipe_id, Some(1));
        assert_eq!(parsed.messages[1].created_at, 1_767_323_046_000);
        let noted = raw.replace(
            r#""chat_metadata":{}"#,
            r#""chat_metadata":{"note_prompt":"Keep \"replies\"\nshort"}"#,
        );
        let noted = apply(
            backend.database(),
            files.prepare_direct(
                lettuce_transfer::parse_chat_jsonl(&noted, 60).expect("parse transcript"),
                Some("file"),
                Some(character_id),
                TimestampMillis::new(60),
            ),
            TimestampMillis::new(60),
        )
        .expect("import with a note");
        let exported = files
            .export(noted, TimestampMillis::new(80))
            .expect("export with a note");
        assert_eq!(
            lettuce_transfer::parse_chat_jsonl(&exported.content, 0)
                .expect("parse")
                .author_note(),
            Some("Keep \"replies\"\nshort")
        );
    }

    #[test]
    fn each_companion_transcript_starts_the_next_episode() {
        let backend = crate::AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let character_id = character(&backend, true);
        let raw = r#"{"name":"You","is_user":true,"mes":"Hello"}"#;
        let files = backend.chat_files();
        let first = apply(
            backend.database(),
            files.prepare_direct(
                lettuce_transfer::parse_chat_jsonl(raw, 50).expect("parse transcript"),
                None,
                Some(character_id),
                TimestampMillis::new(50),
            ),
            TimestampMillis::new(50),
        )
        .expect("first");
        let second = apply(
            backend.database(),
            files.prepare_direct(
                lettuce_transfer::parse_chat_jsonl(raw, 60).expect("parse transcript"),
                None,
                Some(character_id),
                TimestampMillis::new(60),
            ),
            TimestampMillis::new(60),
        )
        .expect("second");
        let episodes = [first, second].map(|conversation_id| {
            lettuce_companions::CompanionStateRepository::get_continuity_episode(
                backend.database(),
                conversation_id,
            )
            .expect("episode")
            .map(|episode| (episode.episode_index, episode.previous_conversation_id))
        });
        assert_eq!(episodes, [Some((1, None)), Some((2, Some(first)))]);
    }

    /// A chat file imported for a companion with memory on gets its own space and nothing shared with the companion's other chats.
    #[test]
    fn companion_transcripts_get_their_own_memory_and_no_pool() {
        let root =
            std::env::temp_dir().join(format!("chat-import-{}", lettuce_types::OperationId::new()));
        std::fs::create_dir_all(&root).expect("fixture root");
        let path = root.join("app.sqlite3");
        let backend = crate::AppBackend::open(&path, TimestampMillis::new(1)).expect("backend");
        let character_id = character(&backend, true);
        let raw = r#"{"name":"You","is_user":true,"mes":"Hello"}"#;
        for at in [50, 60] {
            let now = TimestampMillis::new(at);
            let prepared = backend.chat_files().prepare_direct(
                lettuce_transfer::parse_chat_jsonl(raw, at).expect("parse transcript"),
                None,
                Some(character_id),
                now,
            );
            apply(backend.database(), prepared, now).expect("import");
        }
        let connection = rusqlite::Connection::open(&path).expect("raw database");
        let count =
            |sql: &str| -> i64 { connection.query_row(sql, [], |row| row.get(0)).expect(sql) };
        assert_eq!(count("SELECT count(*) FROM conversation_memory_spaces"), 2);
        assert_eq!(
            count(
                "SELECT count(DISTINCT space_id) FROM conversation_memory_spaces WHERE pooled = 0"
            ),
            2
        );
        assert_eq!(count("SELECT count(*) FROM memory_spaces"), 2);
        assert_eq!(
            count("SELECT count(*) FROM sqlite_master WHERE name LIKE '%companion_memory_pools%'"),
            0
        );
        assert_eq!(
            count("SELECT count(*) FROM companion_soul_states WHERE scope = ''"),
            0
        );
        drop(connection);
        drop(backend);
        std::fs::remove_dir_all(root).expect("remove fixture root");
    }

    #[test]
    fn a_group_import_that_cannot_prepare_leaves_no_empty_group() {
        use lettuce_characters::{GroupRepository, GroupSearch, LibrarySort};
        let database = lettuce_database::Database::open_in_memory().expect("database");
        let ada = named_database(&database, "Ada", false);
        let ben = named_database(&database, "Ben", false);
        let raw = [
            r#"{"user_name":"You","character_name":"Crew","chat_metadata":{"group":true}}"#,
            r#"{"name":"Ada","is_user":false,"mes":"Hi"}"#,
            r#"{"name":"Ben","is_user":false,"mes":"Hey"}"#,
        ]
        .join("\n");
        let speakers = std::collections::BTreeMap::from([("Ada".into(), ada), ("Ben".into(), ben)]);
        assert!(
            apply(
                &database,
                ChatFileCoordinator::new(&database).prepare_group(
                    lettuce_transfer::parse_chat_jsonl(&raw, 50).expect("parse transcript"),
                    &speakers,
                    TimestampMillis::new(50)
                ),
                TimestampMillis::new(50)
            )
            .is_err()
        );
        let groups = GroupRepository::search(
            &database,
            GroupSearch {
                text: String::new(),
                include_archived: true,
                sort: LibrarySort::Name,
            },
            lettuce_types::PageRequest::default(),
        )
        .expect("groups");
        assert!(
            groups.items.is_empty(),
            "failed preparation must not leave a group"
        );
    }

    #[test]
    fn a_multi_speaker_transcript_becomes_a_new_group_chat() {
        let backend = crate::AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let model = crate::launch::tests::seed_model(
            backend.database(),
            lettuce_models::ProviderProtocol::Anthropic,
            "anthropic",
        );
        crate::launch::tests::set_application_default_model(backend.database(), model);
        let ada = character(&backend, false);
        let ben = named(&backend, "Ben", false);
        let raw = [
            r#"{"user_name":"You","character_name":"Harbour crew","chat_metadata":{"group":true,"note_prompt":"Stay in the harbour"}}"#,
            r#"{"name":"You","is_user":true,"mes":"Hello both","send_date":"2026-01-02T03:04:05.000Z"}"#,
            r#"{"name":"Ada","is_user":false,"mes":"Hi","send_date":"2026-01-02T03:04:06.000Z"}"#,
            r#"{"name":"Ben","is_user":false,"mes":"Hey","send_date":"2026-01-02T03:04:07.000Z"}"#,
        ]
        .join("\n");
        let files = backend.chat_files();
        let partial = std::collections::BTreeMap::from([("Ada".to_owned(), ada)]);
        assert!(matches!(
            apply(backend.database(), files.prepare_group(lettuce_transfer::parse_chat_jsonl(&raw, 50).expect("parse transcript"), &partial, TimestampMillis::new(50)), TimestampMillis::new(50)),
            Err(ChatFileError::UnresolvedParticipants(names)) if names == "Ben"
        ));
        let alone =
            std::collections::BTreeMap::from([("Ada".to_owned(), ada), ("Ben".to_owned(), ada)]);
        let direct = apply(
            backend.database(),
            files.prepare_group(
                lettuce_transfer::parse_chat_jsonl(&raw, 50).expect("parse transcript"),
                &alone,
                TimestampMillis::new(50),
            ),
            TimestampMillis::new(50),
        )
        .expect("one character");
        assert!(matches!(
            ConversationReader::get(backend.database(), direct)
                .expect("direct")
                .conversation
                .kind,
            ConversationKind::Direct(_)
        ));
        let map =
            std::collections::BTreeMap::from([("Ada".to_owned(), ada), ("Ben".to_owned(), ben)]);
        let conversation_id = apply(
            backend.database(),
            files.prepare_group(
                lettuce_transfer::parse_chat_jsonl(&raw, 50).expect("parse transcript"),
                &map,
                TimestampMillis::new(50),
            ),
            TimestampMillis::new(50),
        )
        .expect("import group");
        let conversation = ConversationReader::get(backend.database(), conversation_id)
            .expect("conversation")
            .conversation;
        assert_eq!(conversation.title, "Harbour crew");
        assert!(matches!(conversation.kind, ConversationKind::Group(_)));
        assert_eq!(
            conversation
                .current_settings
                .and_then(|settings| settings.author_note)
                .as_deref(),
            Some("Stay in the harbour")
        );
        let exported = files
            .export(conversation_id, TimestampMillis::new(70))
            .expect("export");
        let parsed = lettuce_transfer::parse_chat_jsonl(&exported.content, 0).expect("parse");
        assert!(parsed.is_group());
        assert_eq!(parsed.author_note(), Some("Stay in the harbour"));
        let speakers = parsed
            .messages
            .iter()
            .map(|message| (message.name.clone(), message.content.clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            speakers,
            vec![
                (Some("User".to_owned()), Some("Hello both".to_owned())),
                (Some("Ada".to_owned()), Some("Hi".to_owned())),
                (Some("Ben".to_owned()), Some("Hey".to_owned())),
            ]
        );
    }
}
