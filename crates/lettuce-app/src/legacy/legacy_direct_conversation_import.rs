use std::collections::BTreeMap;

use lettuce_companions::{
    CompanionRuntimeState, CompanionStateOwner, EmotionalState, RelationshipState,
};
use lettuce_conversations::{
    BranchStatus, Conversation, ConversationAggregate, ConversationBranch, ConversationKind,
    ConversationLifecycle, ConversationParticipant, ConversationParticipantDraft,
    GenerationAttempt, GenerationAttemptStatus, GenerationInput, GenerationOperation,
    GenerationTarget, GenerationTurn, GenerationTurnStatus, IdempotencyKey, InferenceUsage,
    InitialMessageDraft, InitialMessageOrigin, Message, MessageCandidate, MessagePart,
    MessageRenderSource, MessageRevision, MessageRole, MessageVisibility, ModelSelectionSnapshot,
    ParticipantRole, SnapshotArtifactDraft, SnapshotSelection, UsageCounters, UsageOutcome,
    UsageRecord, UsageUnavailableReason,
};
use lettuce_memory::{
    MemoryCategory, MemoryItem, MemoryShortId, MemorySpaceSnapshot, MemorySummary, Score,
};
use lettuce_transfer::{
    BackupConversation, BackupMemoryProjection, BackupMemoryProjectionState, BackupMemorySpace,
    BackupMessage, LegacyBackupDirectSession, LegacyBackupMemoryEmbeddingOwner,
    LegacyBackupMemoryMaterialization, LegacyBackupMemoryOwnerKind, LegacyConversationRecord,
    LegacyDirectConversationMaterializationRequest, LegacyIdScope, LegacyImportAdmission,
    LegacyImportAssignment, LegacyImportPlan, LegacyImportRepository, LegacyImportRepositoryError,
    LegacyImportStageReceipt,
};
use lettuce_transfer::{
    LegacyBackupCompanionMaterialization, LegacyBackupCompanionSharedMemory,
    LegacyBackupScheduledNote, LegacyCompanionConversation, LegacyCompanionEpisodeRecord,
};
use lettuce_types::{
    CharacterId, ConversationBranchId, ConversationId, ConversationParticipantId,
    GenerationAttemptId, GenerationTurnId, MemoryId, MemorySpaceId, MessageCandidateId, MessageId,
    MessageRevisionId, ModelProfileId, PersonaId, ProviderAccountId, Revision, SceneId,
    TimestampMillis, UsageEventId,
};
use lettuce_usage::UsageEvent;

use crate::{
    ConversationLaunchPlanner, DIRECT_LAUNCH_REQUEST_FORMAT_V1, DirectConversationLaunchRequest,
    DirectLaunchSources, DirectUserParticipant, LaunchSelection,
};

type Error = LegacyImportRepositoryError;

#[derive(Debug)]
pub struct LegacyDirectConversationImportCoordinator<'a, S> {
    sources: &'a S,
}

pub(crate) struct ImportContext {
    models: BTreeMap<ModelProfileId, (ModelProfileId, ProviderAccountId)>,
    pub(crate) personas: BTreeMap<PersonaId, PersonaId>,
    prompts: BTreeMap<String, lettuce_types::PromptDocumentId>,
    lorebooks: BTreeMap<lettuce_types::LorebookId, lettuce_types::LorebookId>,
    media: BTreeMap<String, lettuce_types::AssetId>,
    backgrounds: BTreeMap<(String, bool), lettuce_types::AssetId>,
    pub(crate) scope: LegacyIdScope,
    dynamic_memory_enabled: bool,
}

impl ImportContext {
    /// A context with no legacy references, for a file imported on its own.
    pub(crate) fn fresh(scope: LegacyIdScope) -> Self {
        Self {
            models: BTreeMap::new(),
            personas: BTreeMap::new(),
            prompts: BTreeMap::new(),
            lorebooks: BTreeMap::new(),
            media: BTreeMap::new(),
            backgrounds: BTreeMap::new(),
            scope,
            dynamic_memory_enabled: false,
        }
    }

    pub(crate) fn model_destination(&self, legacy: ModelProfileId) -> Option<ModelProfileId> {
        self.models.get(&legacy).map(|(model, _)| *model)
    }

    /// A session's own legacy background: `value` is what it set, `None` when
    /// it followed its scene, character or group. A background whose image
    /// did not import (recorded) shows none, as legacy did.
    pub(crate) fn background(
        &self,
        session_id: &str,
        group: bool,
        value: Option<&str>,
    ) -> Option<lettuce_conversations::ConversationBackground> {
        value?;
        Some(
            match self.backgrounds.get(&(session_id.to_owned(), group)) {
                Some(asset_id) => lettuce_conversations::ConversationBackground::Image {
                    asset_id: *asset_id,
                },
                None => lettuce_conversations::ConversationBackground::Hidden,
            },
        )
    }

    /// The imported media parts of legacy attachment columns, in legacy order
    /// and once per attachment id; attachments the media plan left out (and
    /// recorded) have no asset.
    fn attachment_parts(&self, columns: &[&str]) -> Vec<MessagePart> {
        let mut seen = std::collections::BTreeSet::new();
        columns
            .iter()
            .flat_map(|raw| lettuce_transfer::legacy_message_attachments(raw))
            .filter(|attachment| seen.insert(attachment.id.clone()))
            .filter_map(|attachment| {
                let asset_id = *self.media.get(attachment.stored_path()?)?;
                Some(MessagePart::MediaAsset {
                    asset_id,
                    role: lettuce_conversations::MediaAssetRole::Attachment,
                })
            })
            .collect()
    }
}

/// The per-session values legacy let a chat override on top of its launch
/// sources.
pub(crate) struct SessionSettingsSource<'a> {
    pub author_note: Option<&'a str>,
    pub prompt_source_id: Option<&'a str>,
    pub prompt_purposes: &'a [lettuce_context::PromptPurpose],
    pub prompt_snapshot_purpose: lettuce_conversations::PromptPurposeSnapshot,
    pub lorebook_source_ids: Option<&'a [String]>,
    pub speaker_selection: Option<lettuce_conversations::GroupSpeakerSelectionSnapshot>,
    pub memory: Option<lettuce_conversations::MemorySettingsSnapshot>,
    pub model_settings: &'a lettuce_models::ModelSettingsLayer,
    pub background: Option<lettuce_conversations::ConversationBackground>,
    pub companion_clock: Option<lettuce_conversations::ConversationClockSettings>,
    /// Legacy `persona_disabled`: the chat turned its persona off.
    pub persona_disabled: bool,
    /// A group session's own `disableCharacterLorebooks` override.
    pub disable_character_lorebooks: Option<bool>,
    /// Which of its members, muted flags and member models a group session
    /// set itself (`characterIds`, `mutedCharacterIds`,
    /// `characterModelOverrides`).
    pub participant_overrides: lettuce_conversations::ParticipantOverrides,
}

/// One legacy chat row in the shape both direct and group sessions share.
pub(crate) struct TimelineMessage<'a> {
    pub source_id: &'a str,
    pub role: &'a str,
    pub content: &'a str,
    pub created_at: i64,
    pub effective_at: Option<i64>,
    pub visible_in_chat: bool,
    pub pinned: bool,
    pub scene_edited: bool,
    pub author: Option<ConversationParticipantId>,
    pub model_source_id: Option<&'a str>,
    pub usage: (Option<u64>, Option<u64>, Option<u64>),
    pub selected_variant_source_id: Option<&'a str>,
    pub reasoning: Option<&'a str>,
    pub attachments_json: &'a str,
    /// The message row's speed stats, which are its selected variant's.
    pub speed: TimelineSpeed<'a>,
    pub variants: Vec<TimelineVariant<'a>>,
}

/// A row's generation speed columns (`first_token_ms`, `tokens_per_second`,
/// and `mtp_stats`, which holds MTP and DFlash stats alike).
#[derive(Clone, Copy, Default)]
pub(crate) struct TimelineSpeed<'a> {
    pub first_token_ms: Option<u64>,
    pub tokens_per_second: Option<f64>,
    pub mtp_stats_json: Option<&'a str>,
}

impl TimelineSpeed<'_> {
    fn is_empty(&self) -> bool {
        self.first_token_ms.is_none()
            && self.tokens_per_second.is_none()
            && self.mtp_stats_json.is_none()
    }

    /// The summary a local generation records for its message, with the
    /// runtime's keys; an `mtp_stats` value that is not JSON is left out.
    fn summary(&self, variant: &TimelineVariant<'_>) -> serde_json::Value {
        let mut summary = serde_json::Map::new();
        let mut put = |key: &str, value: Option<serde_json::Value>| {
            if let Some(value) = value {
                summary.insert(key.to_owned(), value);
            }
        };
        put("promptTokens", variant.prompt_tokens.map(Into::into));
        put(
            "completionTokens",
            variant.completion_tokens.map(Into::into),
        );
        put("totalTokens", variant.total_tokens.map(Into::into));
        put("ttftMs", self.first_token_ms.map(Into::into));
        put(
            "decodeTokensPerSecond",
            self.tokens_per_second
                .and_then(serde_json::Number::from_f64)
                .map(serde_json::Value::Number),
        );
        put(
            "mtpStats",
            self.mtp_stats_json
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                .filter(|value| !value.is_null()),
        );
        serde_json::Value::Object(summary)
    }
}

pub(crate) struct TimelineVariant<'a> {
    /// Absent for the copy of the message row itself.
    pub source_id: Option<&'a str>,
    pub content: &'a str,
    pub created_at: i64,
    pub model_source_id: Option<&'a str>,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub reasoning: Option<&'a str>,
    /// Legacy group variants kept their own attachments; direct ones had none.
    pub attachments_json: Option<&'a str>,
    pub author: Option<ConversationParticipantId>,
    pub speed: TimelineSpeed<'a>,
}

impl<'a> TimelineMessage<'a> {
    fn stored_variant(&self) -> TimelineVariant<'a> {
        TimelineVariant {
            source_id: None,
            content: self.content,
            created_at: self.created_at,
            model_source_id: self.model_source_id,
            prompt_tokens: self.usage.0,
            completion_tokens: self.usage.1,
            total_tokens: self.usage.2,
            reasoning: self.reasoning,
            attachments_json: None,
            author: self.author,
            speed: self.speed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BranchOrigin {
    pub conversation_id: ConversationId,
    pub message_id: Option<MessageId>,
}

/// The source ID, role, creation time and text of a message.
pub(crate) type LegacyMessageKey<'a> = (&'a str, &'a str, i64, &'a str);

/// The branch names its own copy. For tied timestamps the copied prefix
/// distinguishes repeated messages with the same text.
pub(crate) fn branch_origin<'a>(
    scope: LegacyIdScope,
    parent_source_id: &str,
    branch_source_id: &str,
    parent: Vec<LegacyMessageKey<'a>>,
    branch: Vec<LegacyMessageKey<'a>>,
    branched_from: Option<&str>,
) -> BranchOrigin {
    let message_id = branch
        .iter()
        .find(|(id, ..)| Some(*id) == branched_from)
        .and_then(|&(copy, role, at, content)| {
            let mut matches = parent
                .iter()
                .filter(|&&(_, candidate, time, _)| candidate == role && time == at);
            if matches.clone().nth(1).is_none() {
                return matches.next();
            }
            if let Ok(copy_id) = uuid::Uuid::parse_str(copy)
                && let Some(original) = matches.clone().find(|(id, ..)| {
                    let seed = format!("sync-message-copy\0{branch_source_id}\0{id}");
                    let mut bytes = [0; 16];
                    bytes.copy_from_slice(&blake3::hash(seed.as_bytes()).as_bytes()[..16]);
                    uuid::Builder::from_random_bytes(bytes).into_uuid() == copy_id
                })
            {
                return Some(original);
            }
            let earlier = || {
                branch
                    .iter()
                    .take_while(|(id, ..)| Some(*id) != branched_from)
                    .filter(|&&(_, candidate, time, _)| candidate == role && time == at)
            };
            if let Some(original) = matches.clone().nth(earlier().count())
                && original.3 == content
            {
                return Some(original);
            }
            let previous = earlier().filter(|(.., text)| *text == content).count();
            matches
                .filter(|(_, _, _, text)| *text == content)
                .nth(previous)
        })
        .map(|(id, ..)| MessageId::from_uuid(scope.source("message", id)));
    BranchOrigin {
        conversation_id: ConversationId::from_uuid(scope.source("conversation", parent_source_id)),
        message_id,
    }
}

pub(crate) struct LegacyConversationSource<'a> {
    pub source_id: &'a str,
    pub origin: Option<BranchOrigin>,
    pub title: String,
    pub kind: ConversationKind,
    pub participants: Vec<ConversationParticipantDraft>,
    pub initial_timeline: &'a [InitialMessageDraft],
    pub snapshots: Vec<SnapshotArtifactDraft>,
    pub model: Option<ModelSelectionSnapshot>,
    pub archived: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub messages: Vec<TimelineMessage<'a>>,
    pub memory: Option<&'a LegacyBackupMemoryEmbeddingOwner>,
    pub memory_texts: Option<&'a str>,
    pub memory_summary: Option<&'a str>,
    pub memory_summary_token_count: u64,
    pub memory_tool_events: Option<&'a str>,
    pub settings: Option<lettuce_conversations::CurrentConversationSettings>,
}

impl<'a, S> LegacyDirectConversationImportCoordinator<'a, S>
where
    S: DirectLaunchSources + LegacyImportRepository,
{
    #[must_use]
    pub const fn new(sources: &'a S) -> Self {
        Self { sources }
    }

    /// Converts each legacy direct session into a finished conversation: launch
    /// snapshots come from the imported character, persona and models, and each
    /// assistant variant becomes a candidate of its own historical turn.
    #[allow(clippy::too_many_arguments)]
    pub fn execute(
        &self,
        admission: &LegacyImportAdmission,
        plan: &LegacyImportPlan,
        sessions: &[LegacyBackupDirectSession],
        memories: &[LegacyBackupMemoryEmbeddingOwner],
        companions: &[LegacyBackupCompanionSharedMemory],
        scheduled_notes: &[LegacyBackupScheduledNote],
        completed_at: TimestampMillis,
    ) -> Result<LegacyImportStageReceipt, Error> {
        self.execute_with_effects(
            admission,
            plan,
            sessions,
            memories,
            companions,
            scheduled_notes,
            &[],
            &std::collections::BTreeSet::new(),
            completed_at,
        )
    }

    /// `unshared` names the legacy characters whose chats did not read their
    /// companion's shared memory.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn execute_with_effects(
        &self,
        admission: &LegacyImportAdmission,
        plan: &LegacyImportPlan,
        sessions: &[LegacyBackupDirectSession],
        memories: &[LegacyBackupMemoryEmbeddingOwner],
        companions: &[LegacyBackupCompanionSharedMemory],
        scheduled_notes: &[LegacyBackupScheduledNote],
        preserved: &[lettuce_transfer::LegacyPreservedRow],
        unshared: &std::collections::BTreeSet<CharacterId>,
        completed_at: TimestampMillis,
    ) -> Result<LegacyImportStageReceipt, Error> {
        let plan_fingerprint = crate::legacy::legacy_import::plan_fingerprint(plan);
        if plan_fingerprint != admission.plan_fingerprint {
            return Err(Error::Conflict);
        }
        let source_fingerprint = plan.source_fingerprint.clone().ok_or(Error::InvalidInput)?;
        if let Some(receipt) = committed_stage(
            self.sources,
            admission,
            &source_fingerprint,
            lettuce_transfer::LegacyImportStage::DirectConversations,
            sessions.len(),
        )? {
            return Ok(receipt);
        }
        let mut context = import_context(admission, plan);
        context.dynamic_memory_enabled = lettuce_settings::GlobalSettingsStore::load(self.sources)
            .map_err(|_| Error::Storage)?
            .settings
            .dynamic_memory
            .enabled;
        let mut mapped = Vec::with_capacity(sessions.len());
        for session in sessions {
            let memory = memory_owner(
                memories,
                LegacyBackupMemoryOwnerKind::DirectConversation,
                &session.source_id,
            );
            mapped.push(self.map_session(session, sessions, memory, companions, &context)?);
        }
        let mut dynamic_companions = std::collections::BTreeSet::new();
        for (session, (_, pending)) in sessions.iter().zip(&mapped) {
            if pending.is_none() && !started_as_companion(session) {
                continue;
            }
            let character_id = CharacterId::from_uuid(context.scope.uuid(
                "character",
                parse::<CharacterId>(&session.character_source_id)?.as_uuid(),
            ));
            if self.dynamic_memory_active(character_id, &context)? {
                dynamic_companions.insert(character_id);
            }
        }
        let companion_pools = companion_pools(
            &mapped,
            sessions,
            memories,
            companions,
            unshared,
            &dynamic_companions,
            context.scope,
        )?;
        let mut conversations = assign_companion_episodes(mapped)?;
        attach_companion_effects(
            &mut conversations,
            sessions,
            preserved,
            &companion_pools,
            context.scope,
        );
        conversations.sort_by_key(|record| {
            let episode = record
                .companion
                .as_ref()
                .map(|companion| &companion.episode);
            (
                episode.map_or(
                    record.history.aggregate.conversation.created_at,
                    |episode| episode.started_at,
                ),
                episode.map_or(0, |episode| episode.episode_index),
                record.history.aggregate.conversation.id,
            )
        });
        let companion_characters = conversations
            .iter()
            .filter_map(|record| record.companion.as_ref())
            .map(|companion| companion.owner.character_id)
            .collect::<std::collections::BTreeSet<_>>();
        let companion_souls = companion_souls(companions, context.scope, |id| {
            self.is_companion(id, &companion_characters)
        })?;
        let character =
            |id: CharacterId| CharacterId::from_uuid(context.scope.uuid("character", id.as_uuid()));
        let mut notes = Vec::new();
        for note in scheduled_notes {
            let note = lettuce_companions::CompanionScheduledNote {
                id: context.scope.uuid("scheduled_note", note.note.id),
                character_id: character(note.note.character_id),
                ..note.note.clone()
            };
            if note.clone().normalize().is_ok()
                && self.is_companion(note.character_id, &companion_characters)?
            {
                notes.push(note);
            }
        }
        let scheduled_notes = notes;
        self.sources.materialize_direct_conversations(
            LegacyDirectConversationMaterializationRequest {
                run_id: admission.run_id,
                plan_fingerprint,
                source_fingerprint,
                conversations,
                companion_souls,
                companion_pools,
                scheduled_notes,
                completed_at,
            },
        )
    }

    pub fn execute_database_import(
        &self,
        admission: &LegacyImportAdmission,
        import: &crate::LegacyDatabaseImportPlan,
        completed_at: TimestampMillis,
    ) -> Result<LegacyImportStageReceipt, Error> {
        let unshared = import
            .compatibility
            .authored_plan()
            .characters
            .iter()
            .filter(|character| !character.defaults.companion_shares_memory)
            .map(|character| character.id)
            .collect();
        self.execute_with_effects(
            admission,
            &import.plan,
            &import.compatibility.direct_sessions().sessions,
            &import.compatibility.memory_embeddings().owners,
            &import.compatibility.memory_embeddings().source.states,
            &import.compatibility.memory_embeddings().source.source.notes,
            &import.preserved,
            &unshared,
            completed_at,
        )
    }

    /// Whether legacy ran this character's chats on dynamic memory: the
    /// global switch and the character's dynamic memory type.
    fn dynamic_memory_active(
        &self,
        character_id: CharacterId,
        context: &ImportContext,
    ) -> Result<bool, Error> {
        Ok(context.dynamic_memory_enabled
            && lettuce_characters::CharacterRepository::get(self.sources, character_id)
                .map_err(|_| Error::Storage)?
                .is_some_and(|details| {
                    details.character.defaults.memory_policy
                        == lettuce_characters::MemoryPolicy::Dynamic
                }))
    }

    /// Soul facts and scheduled notes belong to companion characters the
    /// import wrote; a character imported in another interaction mode keeps none.
    fn is_companion(
        &self,
        character_id: CharacterId,
        imported_companions: &std::collections::BTreeSet<CharacterId>,
    ) -> Result<bool, Error> {
        if imported_companions.contains(&character_id) {
            return Ok(true);
        }
        Ok(
            lettuce_characters::CharacterRepository::get(self.sources, character_id)
                .map_err(|_| Error::Storage)?
                .is_some_and(|details| {
                    crate::launch::policy::is_companion(&details.character.defaults)
                }),
        )
    }

    /// A session imported as a companion chat (its character is a companion,
    /// so the import seeds companion state and every turn runs on the
    /// companion prompt chain) imports no prompt override, since legacy never
    /// consulted a companion session's prompt template; the value stays only
    /// in the legacy source. A session whose own mode alone was companion
    /// runs as a direct chat and keeps its override. Any other session whose
    /// template was empty or did not import has no override, so it follows the
    /// live character like legacy.
    fn map_session(
        &self,
        session: &LegacyBackupDirectSession,
        sessions: &[LegacyBackupDirectSession],
        memory: Option<&LegacyBackupMemoryEmbeddingOwner>,
        companions: &[LegacyBackupCompanionSharedMemory],
        context: &ImportContext,
    ) -> Result<(LegacyConversationRecord, Option<PendingCompanion>), Error> {
        let mut rows = session.messages.iter().collect::<Vec<_>>();
        rows.sort_by_key(|message| message.ordinal);
        let persona = persona_selection(
            session.persona_disabled,
            session.persona_source_id.as_deref(),
            context,
        )?;
        let scene = match &session.selected_scene_source_id {
            Some(id) => LaunchSelection::Explicit(SceneId::from_uuid(
                context.scope.uuid("scene", parse::<SceneId>(id)?.as_uuid()),
            )),
            None => LaunchSelection::Disabled,
        };
        let legacy_character = parse::<CharacterId>(&session.character_source_id)?;
        let character_id =
            CharacterId::from_uuid(context.scope.uuid("character", legacy_character.as_uuid()));
        let title = if session.title.trim().is_empty() {
            lettuce_characters::CharacterRepository::get(self.sources, character_id)
                .map_err(|_| Error::Storage)?
                .map(|details| crate::launch::policy::character_display_name(&details.character))
                .ok_or(Error::InvalidInput)?
        } else {
            session.title.clone()
        };
        let memory_texts = shown_memory_texts(
            self.dynamic_memory_active(character_id, context)?,
            memory,
            &session.memories_json,
        );
        let request = DirectConversationLaunchRequest {
            format_version: DIRECT_LAUNCH_REQUEST_FORMAT_V1,
            title,
            user: legacy_user(),
            character_id,
            scene,
            starter: LaunchSelection::Disabled,
            persona,
            operation_key: launch_key(context.scope, &session.source_id)?,
        };
        let (prepared, launch_companion, _) = ConversationLaunchPlanner::new(self.sources)
            .prepare_direct_parts(&request)
            .map_err(|_| Error::Conflict)?;
        let (plan, mut snapshots) = prepared.into_parts();
        let conversation_id =
            ConversationId::from_uuid(context.scope.source("conversation", &session.source_id));
        let companion_time_awareness = launch_companion
            .as_ref()
            .is_some_and(|(_, _, time_awareness)| *time_awareness);
        let companion_session = launch_companion.is_some();
        let companion = launch_companion.map(|(owner, initial, _)| {
            let owner = CompanionStateOwner {
                conversation_id,
                ..owner
            };
            let shared = companions
                .iter()
                .find(|state| state.character_id == legacy_character);
            let mut initial = session
                .companion_state_json
                .as_deref()
                .and_then(|json| legacy_companion_state(json, &initial))
                .unwrap_or(initial);
            // Legacy read a chat with its persona off under the default key.
            let persona_id = session
                .persona_source_id
                .as_deref()
                .filter(|_| !session.persona_disabled)
                .and_then(|id| id.parse::<PersonaId>().ok());
            if let Some(relationship) = shared.and_then(|state| {
                state
                    .relationship_states
                    .iter()
                    .find(|relationship| relationship.persona_id == persona_id)
            }) {
                initial.relationship_state = relationship.state.clone();
            }
            let legacy_episode = shared
                .and_then(|state| {
                    state
                        .episodes
                        .iter()
                        .find(|episode| episode.conversation_source_id == session.source_id)
                })
                .map(|episode| {
                    Ok::<_, Error>(LegacyCompanionEpisodeRecord {
                        episode_index: episode.episode_index,
                        previous_conversation_id: None,
                        started_at: timestamp(episode.started_at)?,
                        ended_at: episode.ended_at.map(timestamp).transpose()?,
                        updated_at: timestamp(episode.updated_at)?,
                    })
                })
                .transpose()?;
            Ok::<_, Error>(PendingCompanion {
                owner,
                initial,
                legacy_episode,
                created_at: timestamp(session.created_at)?,
            })
        });
        let companion = companion.transpose()?;
        let character = plan
            .participants
            .iter()
            .find(|participant| participant.role == ParticipantRole::Character)
            .map(|participant| participant.id)
            .ok_or(Error::InvalidInput)?;
        let ConversationKind::Direct(details) = &plan.kind else {
            return Err(Error::InvalidInput);
        };
        let (settings, settings_snapshots) = session_settings(
            self.sources,
            &session.source_id,
            context,
            SessionSettingsSource {
                author_note: session.author_note.as_deref(),
                prompt_source_id: session
                    .prompt_source_id
                    .as_deref()
                    .filter(|_| !companion_session),
                prompt_purposes: &crate::launch::policy::DIRECT_SELECTION_PURPOSES,
                prompt_snapshot_purpose: lettuce_conversations::PromptPurposeSnapshot::Direct,
                lorebook_source_ids: session.lorebook_source_ids_override.as_deref(),
                speaker_selection: None,
                memory: None,
                persona_disabled: session.persona_disabled,
                disable_character_lorebooks: None,
                participant_overrides: lettuce_conversations::ParticipantOverrides::default(),
                model_settings: &session.generation_settings.model_settings,
                background: context.background(
                    &session.source_id,
                    false,
                    lettuce_transfer::legacy_direct_session_background(
                        session.background_image_locator.as_deref(),
                    )
                    .as_deref(),
                ),
                companion_clock: if companion_session {
                    session
                        .companion_state_json
                        .as_deref()
                        .and_then(legacy_companion_clock)
                        .or_else(|| {
                            companion_time_awareness.then(|| {
                                lettuce_conversations::ConversationClockSettings {
                                    time_awareness_enabled: true,
                                    ..Default::default()
                                }
                            })
                        })
                } else {
                    None
                },
            },
        )?;
        snapshots.extend(settings_snapshots);
        let model = selected_model(&details.model);
        let messages = rows
            .iter()
            .map(|row| TimelineMessage {
                source_id: &row.source_id,
                role: &row.role,
                content: &row.content,
                created_at: row.created_at,
                effective_at: row.effective_at,
                visible_in_chat: row.visible_in_chat,
                pinned: row.pinned,
                scene_edited: row.scene_edited,
                author: (row.role == "assistant").then_some(character),
                model_source_id: row.model_source_id.as_deref(),
                usage: (
                    row.usage.prompt_tokens,
                    row.usage.completion_tokens,
                    row.usage.total_tokens,
                ),
                selected_variant_source_id: row.selected_variant_source_id.as_deref(),
                reasoning: row.reasoning.as_deref(),
                attachments_json: &row.attachments_json,
                speed: TimelineSpeed {
                    first_token_ms: row.usage.first_token_ms,
                    tokens_per_second: row.usage.tokens_per_second,
                    mtp_stats_json: row.usage.mtp_stats_json.as_deref(),
                },
                variants: row
                    .variants
                    .iter()
                    .map(|variant| TimelineVariant {
                        source_id: Some(&variant.source_id),
                        content: &variant.content,
                        created_at: variant.created_at,
                        model_source_id: None,
                        prompt_tokens: variant.usage.prompt_tokens,
                        completion_tokens: variant.usage.completion_tokens,
                        total_tokens: variant.usage.total_tokens,
                        reasoning: variant.reasoning.as_deref(),
                        attachments_json: None,
                        author: Some(character),
                        speed: TimelineSpeed {
                            first_token_ms: variant.usage.first_token_ms,
                            tokens_per_second: variant.usage.tokens_per_second,
                            mtp_stats_json: variant.usage.mtp_stats_json.as_deref(),
                        },
                    })
                    .collect(),
            })
            .collect();
        conversation_record(
            self.sources,
            LegacyConversationSource {
                source_id: &session.source_id,
                origin: sessions
                    .iter()
                    .find(|parent| {
                        session.parent_session_source_id.as_ref() == Some(&parent.source_id)
                    })
                    .map(|parent| {
                        branch_origin(
                            context.scope,
                            &parent.source_id,
                            &session.source_id,
                            message_keys(parent),
                            message_keys(session),
                            session.branched_from_message_source_id.as_deref(),
                        )
                    }),
                title: plan.title.clone(),
                kind: plan.kind.clone(),
                participants: plan.participants.clone(),
                initial_timeline: &plan.initial_timeline.entries,
                snapshots,
                model,
                archived: session.archived,
                created_at: session.created_at,
                updated_at: session.updated_at,
                messages,
                memory,
                memory_texts,
                memory_summary: session.memory_summary.as_deref(),
                memory_summary_token_count: session.memory_summary_token_count,
                memory_tool_events: Some(session.memory_tool_events_json.as_str()),
                settings,
            },
            context,
        )
        .map(|record| (record, companion))
    }
}

fn message_keys(session: &LegacyBackupDirectSession) -> Vec<LegacyMessageKey<'_>> {
    session
        .messages
        .iter()
        .map(|row| {
            (
                row.source_id.as_str(),
                row.role.as_str(),
                row.created_at,
                row.content.as_str(),
            )
        })
        .collect()
}

/// A companion session's state before its continuity episode is placed in the
/// character's chain.
struct PendingCompanion {
    owner: CompanionStateOwner,
    initial: CompanionRuntimeState,
    legacy_episode: Option<LegacyCompanionEpisodeRecord>,
    created_at: TimestampMillis,
}

/// Places every companion conversation in its character and persona chain by
/// start time. Legacy created episodes lazily and keyed sessions without a
/// persona apart from the default persona they launch with, so indexes are
/// renumbered along the merged chain; a legacy episode keeps its timestamps, a
/// session legacy never recorded starts at its creation and ends where the next
/// one starts. Every conversation keeps the relationship it showed.
fn assign_companion_episodes(
    mapped: Vec<(LegacyConversationRecord, Option<PendingCompanion>)>,
) -> Result<Vec<LegacyConversationRecord>, Error> {
    let start = |pending: &PendingCompanion| {
        pending
            .legacy_episode
            .as_ref()
            .map_or(pending.created_at, |episode| episode.started_at)
    };
    type Chains<'a> =
        BTreeMap<(CharacterId, Option<PersonaId>), Vec<(usize, &'a PendingCompanion)>>;
    let mut chains = Chains::new();
    for (index, (_, pending)) in mapped.iter().enumerate() {
        if let Some(pending) = pending {
            chains
                .entry((pending.owner.character_id, pending.owner.persona_id))
                .or_default()
                .push((index, pending));
        }
    }
    let mut assigned = BTreeMap::new();
    for chain in chains.values_mut() {
        chain.sort_by_key(|(_, pending)| {
            (
                start(pending),
                pending
                    .legacy_episode
                    .as_ref()
                    .map_or(u32::MAX, |episode| episode.episode_index),
                pending.owner.conversation_id,
            )
        });
        for (position, (index, pending)) in chain.iter().enumerate() {
            let episode_index = u32::try_from(position + 1).map_err(|_| Error::InvalidInput)?;
            let previous_conversation_id = position
                .checked_sub(1)
                .map(|previous| chain[previous].1.owner.conversation_id);
            let episode = match &pending.legacy_episode {
                Some(legacy) => LegacyCompanionEpisodeRecord {
                    episode_index,
                    previous_conversation_id,
                    ..legacy.clone()
                },
                None => {
                    let ended_at = chain.get(position + 1).map(|(_, next)| start(next));
                    LegacyCompanionEpisodeRecord {
                        episode_index,
                        previous_conversation_id,
                        started_at: pending.created_at,
                        ended_at,
                        updated_at: ended_at.unwrap_or(pending.created_at),
                    }
                }
            };
            assigned.insert(
                *index,
                LegacyCompanionConversation {
                    owner: pending.owner,
                    initial: pending.initial.clone(),
                    episode,
                },
            );
        }
    }
    Ok(mapped
        .into_iter()
        .enumerate()
        .map(|(index, (mut record, _))| {
            record.companion = assigned.remove(&index);
            record
        })
        .collect())
}

/// The Soul the old app shared across each companion's chats, with its memory
/// sources renamed to the imported ids.
pub(crate) fn companion_souls(
    companions: &[LegacyBackupCompanionSharedMemory],
    scope: LegacyIdScope,
    is_companion: impl Fn(CharacterId) -> Result<bool, Error>,
) -> Result<Vec<(CharacterId, Vec<lettuce_companions::SoulFact>)>, Error> {
    let mut souls = Vec::new();
    for state in companions {
        let character =
            CharacterId::from_uuid(scope.uuid("character", state.character_id.as_uuid()));
        if state.soul_materialization == LegacyBackupCompanionMaterialization::ExactInitialSnapshot
            && is_companion(character)?
            && let Some(facts) = state.soul_facts.clone()
        {
            let pool = format!("companion-pool:{}", state.character_id);
            let facts = facts
                .into_iter()
                .map(|fact| lettuce_companions::SoulFact {
                    source_memory_ids: fact
                        .source_memory_ids
                        .iter()
                        .map(|id| memory_item_id(scope, &pool, id).to_string())
                        .collect(),
                    ..fact
                })
                .collect();
            souls.push((character, facts));
        }
    }
    Ok(souls)
}

/// The memory each companion shared across its conversations, which every one
/// of them takes a copy of; a companion whose sharing was off or that kept no
/// shared memory has none. A chat started as a companion chat read it even
/// after its character became a roleplay one. The summary belongs to the chat
/// of the newest memory cycle, and each chat keeps how far its own messages
/// were read.
fn companion_pools(
    mapped: &[(LegacyConversationRecord, Option<PendingCompanion>)],
    sessions: &[LegacyBackupDirectSession],
    memories: &[LegacyBackupMemoryEmbeddingOwner],
    companions: &[LegacyBackupCompanionSharedMemory],
    unshared: &std::collections::BTreeSet<CharacterId>,
    dynamic_companions: &std::collections::BTreeSet<CharacterId>,
    scope: LegacyIdScope,
) -> Result<Vec<lettuce_transfer::LegacyCompanionPool>, Error> {
    let mut sharers = BTreeMap::<CharacterId, Vec<usize>>::new();
    for (index, (_, pending)) in mapped.iter().enumerate() {
        if pending.is_some() || started_as_companion(&sessions[index]) {
            sharers
                .entry(parse(&sessions[index].character_source_id)?)
                .or_default()
                .push(index);
        }
    }
    let mut pools = Vec::new();
    for (legacy_character_id, chats) in sharers {
        if unshared.contains(&legacy_character_id) {
            continue;
        }
        let Some(state) = companions
            .iter()
            .find(|state| state.character_id == legacy_character_id)
        else {
            continue;
        };
        let character_id =
            CharacterId::from_uuid(scope.uuid("character", legacy_character_id.as_uuid()));
        let owner = memory_owner(
            memories,
            LegacyBackupMemoryOwnerKind::CompanionShared,
            &legacy_character_id.to_string(),
        );
        let tool_events = Some(state.memory_tool_events_json.as_str());
        let anchors = chats
            .iter()
            .map(|index| {
                (
                    *index,
                    legacy_summary_anchor(scope, tool_events, &mapped[*index].0.history.messages),
                )
            })
            .collect::<Vec<_>>();
        let Some((carrier, _)) = anchors.iter().max_by_key(|(index, anchor)| {
            (
                anchor.map(|(cycle, _)| cycle),
                sessions[*index].updated_at,
                *index,
            )
        }) else {
            continue;
        };
        let conversation = |index: usize| &mapped[index].0.history.aggregate.conversation;
        let (space, projections) = memory_space(
            scope,
            conversation(*carrier).id,
            conversation(*carrier).active_branch_id,
            &format!("companion-pool:{legacy_character_id}"),
            owner,
            shown_memory_texts(
                dynamic_companions.contains(&character_id),
                owner,
                &state.memories_json,
            ),
            state.memory_summary.as_deref(),
            state.memory_summary_token_count,
            tool_events,
            &mapped[*carrier].0.history.messages,
            conversation(*carrier).updated_at,
        )?;
        let Some(mut space) = space else {
            continue;
        };
        space.branch_id = None;
        space.shared_conversation_ids = chats
            .iter()
            .filter(|index| *index != carrier)
            .map(|index| conversation(*index).id)
            .collect();
        let mut cursors = Vec::new();
        for (index, anchor) in &anchors {
            let window_end = legacy_window_end(*anchor, &mapped[*index].0.history.messages);
            if window_end > 0 {
                cursors.push(lettuce_transfer::BackupMemoryCursor {
                    conversation_id: conversation(*index).id,
                    branch_id: conversation(*index).active_branch_id,
                    window_end: u64::try_from(window_end).map_err(|_| Error::InvalidInput)?,
                });
            }
        }
        pools.push(lettuce_transfer::LegacyCompanionPool {
            character_id,
            space,
            projections,
            cursors,
        });
    }
    Ok(pools)
}

fn started_as_companion(session: &LegacyBackupDirectSession) -> bool {
    session.mode.eq_ignore_ascii_case("companion")
}

/// Legacy `companion_time_awareness_enabled` / `companion_effective_now` over
/// the saved `companionState`: its `preferences` switch (off when absent) and
/// time override, where an override missing its anchor ran on real time. A
/// session without saved state takes the companion's default, which legacy
/// seeded on its next save.
fn legacy_companion_clock(json: &str) -> Option<lettuce_conversations::ConversationClockSettings> {
    use lettuce_conversations::{ConversationClockSettings, ConversationTimeOverride};
    let state = serde_json::from_str::<serde_json::Value>(json).ok()?;
    if state.is_null() {
        return None;
    }
    let preferences = state.get("preferences");
    let time_awareness_enabled = preferences
        .and_then(|value| {
            value
                .get("timeAwarenessEnabled")
                .or_else(|| value.get("time_awareness_enabled"))
        })
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let time_override = preferences.and_then(|value| value.get("timeOverride"));
    let millis = |key: &str| {
        time_override
            .and_then(|value| value.get(key))
            .and_then(lettuce_transfer::legacy_timestamp_value)
            .filter(|value| key != "setAtMs" || *value >= 0)
            .map(TimestampMillis::new)
    };
    let time_override = match time_override
        .and_then(|value| value.get("mode"))
        .and_then(serde_json::Value::as_str)
    {
        Some("frozen") => millis("anchorMs").map_or(ConversationTimeOverride::Live, |anchor_at| {
            ConversationTimeOverride::Frozen { anchor_at }
        }),
        Some("ticking") => match (millis("anchorMs"), millis("setAtMs")) {
            (Some(anchor_at), Some(set_at)) => {
                ConversationTimeOverride::Ticking { anchor_at, set_at }
            }
            _ => ConversationTimeOverride::Live,
        },
        _ => ConversationTimeOverride::Live,
    };
    Some(ConversationClockSettings {
        time_awareness_enabled,
        time_override,
    })
}

/// Legacy stored a companion session's runtime state as camelCase JSON: the relationship is clamped into
/// the current ranges, the ten legacy emotions are not carried over (the feelings rest), and an
/// unreadable state keeps the launch initial state.
fn legacy_companion_state(
    json: &str,
    initial: &CompanionRuntimeState,
) -> Option<CompanionRuntimeState> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Emotional {
        #[serde(
            default,
            deserialize_with = "lettuce_transfer::deserialize_legacy_timestamp"
        )]
        updated_at: i64,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Relationship {
        closeness: f64,
        trust: f64,
        affection: f64,
        tension: f64,
        stability: f64,
        #[serde(default)]
        interaction_count: u32,
        #[serde(
            default,
            deserialize_with = "lettuce_transfer::deserialize_legacy_timestamp"
        )]
        last_interaction_at: i64,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct State {
        emotional_state: Emotional,
        relationship_state: Relationship,
        #[serde(
            default,
            deserialize_with = "lettuce_transfer::deserialize_legacy_timestamp"
        )]
        updated_at: i64,
    }
    let finite = |value: f64, low: f64, high: f64, fallback: f64| {
        if value.is_finite() {
            value.clamp(low, high)
        } else {
            fallback
        }
    };
    let legacy = serde_json::from_str::<State>(json).ok()?;
    let updated_at = legacy.updated_at;
    let emotional_updated_at = legacy.emotional_state.updated_at.min(updated_at);
    Some(CompanionRuntimeState {
        emotional_state: EmotionalState::resting(TimestampMillis::new(emotional_updated_at)),
        relationship_state: RelationshipState {
            closeness: finite(
                legacy.relationship_state.closeness,
                -1.0,
                1.0,
                initial.relationship_state.closeness,
            ),
            trust: finite(
                legacy.relationship_state.trust,
                -1.0,
                1.0,
                initial.relationship_state.trust,
            ),
            affection: finite(
                legacy.relationship_state.affection,
                -1.0,
                1.0,
                initial.relationship_state.affection,
            ),
            tension: finite(
                legacy.relationship_state.tension,
                0.0,
                1.0,
                initial.relationship_state.tension,
            ),
            stability: finite(
                legacy.relationship_state.stability,
                0.0,
                1.0,
                initial.relationship_state.stability,
            ),
            interaction_count: legacy.relationship_state.interaction_count,
            last_interaction_at: TimestampMillis::new(
                legacy.relationship_state.last_interaction_at,
            ),
        },
        active_signals: Vec::new(),
        updated_at: TimestampMillis::new(updated_at),
    })
}

/// A legacy session's author note, prompt and lorebook overrides and group
/// speaker selection as current conversation settings, snapshotting the
/// imported prompt and lorebooks they name. A prompt that is missing, archived
/// or of another purpose imports no override, so the chat follows its live
/// prompt chain like legacy's fallback.
pub(crate) fn session_settings<S: DirectLaunchSources>(
    sources: &S,
    source_id: &str,
    context: &ImportContext,
    input: SessionSettingsSource<'_>,
) -> Result<
    (
        Option<lettuce_conversations::CurrentConversationSettings>,
        Vec<SnapshotArtifactDraft>,
    ),
    Error,
> {
    use lettuce_context::{LorebookRepository, PromptLookupResult, PromptRepository};
    use lettuce_conversations::{
        CurrentConversationSettings, LorebookLaunchSnapshot, PromptLaunchSnapshot,
        SettingProvenance,
    };
    use lettuce_types::SnapshotArtifactId;

    let provenance = |present: bool| {
        if present {
            SettingProvenance::CurrentOverride
        } else {
            SettingProvenance::LaunchInherited
        }
    };
    let mut drafts = Vec::new();
    let author_note = input
        .author_note
        .filter(|note| !note.trim().is_empty())
        .map(str::to_owned);
    let mut prompt_snapshot = |prompt_source_id: Option<&str>,
                               purposes: &[lettuce_context::PromptPurpose],
                               purpose: lettuce_conversations::PromptPurposeSnapshot,
                               slot: &str|
     -> Result<Option<PromptLaunchSnapshot>, Error> {
        let Some(destination) = prompt_source_id.and_then(|id| context.prompts.get(id)) else {
            return Ok(None);
        };
        for lookup in purposes {
            if let PromptLookupResult::Available { document } =
                PromptRepository::lookup_exact(sources, *destination, *lookup)
                    .map_err(|_| Error::Storage)?
            {
                let draft = crate::launch::documents::draft(
                    SnapshotArtifactId::from_uuid(context.scope.derived(
                        "snapshot_artifact",
                        source_id,
                        slot,
                    )),
                    document.revision,
                    crate::launch::documents::prompt_body(&document),
                )
                .map_err(|_| Error::InvalidInput)?;
                let snapshot = PromptLaunchSnapshot {
                    snapshot_ref: draft.reference(),
                    source_id: document.id,
                    source_revision: document.revision,
                    title: document.name.clone(),
                    purpose,
                };
                drafts.push(draft);
                return Ok(Some(snapshot));
            }
        }
        Ok(None)
    };
    let prompt = prompt_snapshot(
        input.prompt_source_id,
        input.prompt_purposes,
        input.prompt_snapshot_purpose,
        "settings:prompt",
    )?;
    let lorebooks = input
        .lorebook_source_ids
        .map(|ids| {
            let mut books = Vec::new();
            for id in ids {
                let Some(destination) = id
                    .parse::<lettuce_types::LorebookId>()
                    .ok()
                    .and_then(|id| context.lorebooks.get(&id))
                else {
                    continue;
                };
                let Some(details) = LorebookRepository::get(sources, *destination)
                    .map_err(|_| Error::Storage)?
                    .filter(|details| {
                        details.book.status != lettuce_context::LifecycleStatus::Archived
                    })
                else {
                    continue;
                };
                if books
                    .iter()
                    .any(|book: &LorebookLaunchSnapshot| book.source_id == details.book.id)
                {
                    continue;
                }
                let draft = crate::launch::documents::draft(
                    SnapshotArtifactId::from_uuid(context.scope.derived(
                        "snapshot_artifact",
                        source_id,
                        &format!("settings:lorebook:{}", details.book.id),
                    )),
                    details.book.revision,
                    crate::launch::documents::lorebook_body(&details),
                )
                .map_err(|_| Error::InvalidInput)?;
                books.push(LorebookLaunchSnapshot {
                    snapshot_ref: draft.reference(),
                    source_id: details.book.id,
                    source_revision: details.book.revision,
                    name: details.book.name.clone(),
                });
                drafts.push(draft);
            }
            Ok::<_, Error>(books)
        })
        .transpose()?;
    let lorebooks_provenance = match &lorebooks {
        Some(books) if books.is_empty() => SettingProvenance::Disabled,
        Some(_) => SettingProvenance::CurrentOverride,
        None => SettingProvenance::LaunchInherited,
    };
    let lorebooks = lorebooks.filter(|books| !books.is_empty());
    if author_note.is_none()
        && prompt.is_none()
        && lorebooks_provenance == SettingProvenance::LaunchInherited
        && input.speaker_selection.is_none()
        && input.memory.is_none()
        && input.model_settings.is_empty()
        && input.background.is_none()
        && input.companion_clock.is_none()
        && !input.persona_disabled
        && input.disable_character_lorebooks.is_none()
        && !input.participant_overrides.any()
    {
        return Ok((None, drafts));
    }
    Ok((
        Some(CurrentConversationSettings {
            companion_clock: input.companion_clock,
            background: input.background,
            model_settings: input.model_settings.clone(),
            revision: Revision::INITIAL,
            author_note_provenance: provenance(author_note.is_some()),
            author_note,
            memory_provenance: provenance(input.memory.is_some()),
            memory: input.memory,
            model_override: None,
            model_provenance: SettingProvenance::LaunchInherited,
            voice: None,
            voice_provenance: SettingProvenance::LaunchInherited,
            prompt_provenance: provenance(prompt.is_some()),
            prompt,
            lorebooks_provenance,
            lorebooks,
            persona: None,
            persona_provenance: if input.persona_disabled {
                SettingProvenance::Disabled
            } else {
                SettingProvenance::LaunchInherited
            },
            scene: None,
            scene_provenance: SettingProvenance::LaunchInherited,
            speaker_selection_provenance: provenance(input.speaker_selection.is_some()),
            speaker_selection: input.speaker_selection,
            disable_character_lorebooks: input.disable_character_lorebooks,
            disable_character_notes: None,
            companion_mode: None,
            companion_pause: false,
            members_overridden: input.participant_overrides.members,
            muted_overridden: input.participant_overrides.muted,
            member_models_overridden: input.participant_overrides.member_models,
        }),
        drafts,
    ))
}

pub(crate) fn memory_owner<'a>(
    owners: &'a [LegacyBackupMemoryEmbeddingOwner],
    kind: LegacyBackupMemoryOwnerKind,
    source_id: &str,
) -> Option<&'a LegacyBackupMemoryEmbeddingOwner> {
    owners
        .iter()
        .find(|owner| owner.kind == kind && owner.source_id == source_id)
}

/// Legacy session memories that fit the rewrite's memory item become the
/// conversation's memory space, their stored embeddings become ready
/// projections, and the rolling summary covers the latest imported messages.
#[allow(clippy::too_many_arguments)]
fn memory_space(
    scope: LegacyIdScope,
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
    source_id: &str,
    owner: Option<&LegacyBackupMemoryEmbeddingOwner>,
    texts: Option<&str>,
    summary: Option<&str>,
    summary_token_count: u64,
    tool_events: Option<&str>,
    messages: &[BackupMessage],
    updated_at: TimestampMillis,
) -> Result<(Option<BackupMemorySpace>, Vec<BackupMemoryProjection>), Error> {
    let space_id = MemorySpaceId::from_uuid(scope.derived("memory_space", source_id, "memory"));
    let mut items: Vec<MemoryItem> = Vec::new();
    let mut projections = Vec::new();
    for memory in owner.into_iter().flat_map(|owner| &owner.memories) {
        let id = memory_item_id(scope, source_id, &memory.id);
        let short_id = MemoryShortId::allocate(id, |candidate| {
            items.iter().any(|item| item.short_id == candidate)
        });
        let score = |value: f32| {
            Score::from_ratio(if value.is_finite() {
                f64::from(value).clamp(0.0, 1.0)
            } else {
                0.0
            })
            .map_err(|_| Error::InvalidInput)
        };
        let created_at = TimestampMillis::new(memory.created_at);
        let last_accessed_at = TimestampMillis::new(memory.last_accessed_at).max(created_at);
        items.push(MemoryItem {
            id,
            short_id,
            text: memory.text.clone(),
            origin: lettuce_memory::MemoryOrigin::Import,
            category: memory
                .category
                .as_deref()
                .map(|value| MemoryCategory::parse_stored(value).ok_or(Error::InvalidInput))
                .transpose()?,
            source_message_id: memory
                .source_message_id
                .as_deref()
                .map(|value| MessageId::from_uuid(scope.source("message", value))),
            source_role: match memory.source_role.as_deref() {
                Some("user") => Some(MessageRole::User),
                Some("assistant") => Some(MessageRole::Assistant),
                _ => None,
            },
            observed_at: memory.observed_at.map(TimestampMillis::new),
            observed_time_precision: memory.observed_time_precision.clone(),
            superseded_by: memory
                .superseded_by
                .as_deref()
                .map(|value| memory_item_id(scope, source_id, value)),
            superseded_at: memory.superseded_at.map(TimestampMillis::new),
            supersedes: memory
                .supersedes
                .iter()
                .map(|value| memory_item_id(scope, source_id, value))
                .collect(),
            token_count: Some(memory.token_count),
            is_cold: memory.is_cold && !memory.is_pinned,
            is_pinned: memory.is_pinned,
            importance: score(memory.importance_score)?,
            persistence_importance: score(memory.persistence_importance)?,
            prompt_importance: score(memory.prompt_importance)?,
            volatility: score(memory.volatility)?,
            access_count: memory.access_count,
            created_at,
            last_accessed_at,
        });
        let dimensions = memory.embedding.len();
        if memory.materialization == LegacyBackupMemoryMaterialization::InitialItemAndProjection
            && matches!(dimensions, 64 | 128 | 256 | 512 | 768)
            && let Some(source_revision) = &memory.embedding_source_version
        {
            projections.push(BackupMemoryProjection {
                space_id,
                memory_id: id,
                source_revision: source_revision.clone(),
                dimensions: u16::try_from(dimensions).map_err(|_| Error::InvalidInput)?,
                source_text: memory.text.clone(),
                state: BackupMemoryProjectionState::Ready {
                    vector_le_hex: memory
                        .embedding
                        .iter()
                        .flat_map(|value| value.to_le_bytes())
                        .map(|byte| format!("{byte:02x}"))
                        .collect(),
                },
                updated_at: last_accessed_at,
            });
        }
    }
    for (index, text) in unembedded_memory_texts(owner, texts) {
        let id = memory_item_id(scope, source_id, &format!("text:{index}"));
        let short_id = MemoryShortId::allocate(id, |candidate| {
            items.iter().any(|item| item.short_id == candidate)
        });
        let mut item = MemoryItem::written(id, short_id, text, updated_at);
        item.origin = lettuce_memory::MemoryOrigin::Import;
        items.push(item);
    }
    let dialogue = messages
        .iter()
        .filter(in_dialogue)
        .map(|message| message.message.id)
        .collect::<Vec<_>>();
    let summary = summary
        .filter(|text| !text.trim().is_empty() && !dialogue.is_empty())
        .map(|text| {
            let end = legacy_window_end(
                legacy_summary_anchor(scope, tool_events, messages),
                messages,
            )
            .clamp(1, dialogue.len());
            Ok::<_, Error>(MemorySummary {
                origin: lettuce_memory::MemoryOrigin::Import,
                space_id,
                branch_id,
                text: text.to_owned(),
                token_count: Some(u32::try_from(summary_token_count).unwrap_or(u32::MAX)),
                window_start: 0,
                window_end: u64::try_from(end).map_err(|_| Error::InvalidInput)?,
                source_message_ids: dialogue[..end].to_vec(),
                updated_at,
            })
        })
        .transpose()?;
    if items.is_empty() && summary.is_none() {
        return Ok((None, Vec::new()));
    }
    Ok((
        Some(BackupMemorySpace {
            conversation_id,
            branch_id: Some(branch_id),
            perspective_character_id: None,
            snapshot: MemorySpaceSnapshot {
                id: space_id,
                revision: Revision::INITIAL,
                items,
            },
            summary,
            inherited_summary: None,
            shared_conversation_ids: Vec::new(),
        }),
        projections,
    ))
}

fn in_dialogue(message: &&BackupMessage) -> bool {
    message.message.visibility == MessageVisibility::Visible
        && matches!(
            message.message.role,
            MessageRole::User | MessageRole::Assistant
        )
}

/// How many of a chat's dialogue messages its memory has read, up to `anchor`.
fn legacy_window_end(anchor: Option<(usize, MessageId)>, messages: &[BackupMessage]) -> usize {
    messages
        .iter()
        .position(|message| anchor.is_some_and(|(_, id)| id == message.message.id))
        .map_or(0, |anchor| {
            messages[..=anchor].iter().filter(in_dialogue).count()
        })
}

/// Legacy `resolve_last_valid_window_end`: the last message of the newest
/// memory cycle that still advances the cursor (not reverted, not an error or
/// user edit) and whose anchor is a user or assistant message of this
/// conversation, with the cycle's position in the list.
fn legacy_summary_anchor(
    scope: LegacyIdScope,
    tool_events: Option<&str>,
    messages: &[BackupMessage],
) -> Option<(usize, MessageId)> {
    use serde_json::Value;
    let events = serde_json::from_str::<Vec<Value>>(tool_events?).ok()?;
    events.iter().enumerate().rev().find_map(|(cycle, event)| {
        if event.get("revertedAt").and_then(Value::as_u64).is_some()
            || matches!(
                event.get("status").and_then(Value::as_str),
                Some("error" | "user_edit")
            )
        {
            return None;
        }
        let anchor = MessageId::from_uuid(
            scope.source(
                "message",
                event
                    .get("windowMessageIds")?
                    .as_array()?
                    .last()?
                    .as_str()?,
            ),
        );
        messages
            .iter()
            .any(|message| {
                message.message.id == anchor
                    && matches!(
                        message.message.role,
                        MessageRole::User | MessageRole::Assistant
                    )
            })
            .then_some((cycle, anchor))
    })
}

/// The memory texts a chat showed: all of them on manual memory, and on
/// dynamic memory only while it had no embeddings.
pub(crate) fn shown_memory_texts<'a>(
    dynamic: bool,
    owner: Option<&LegacyBackupMemoryEmbeddingOwner>,
    texts: &'a str,
) -> Option<&'a str> {
    (!dynamic || owner.is_none_or(|owner| owner.memories.is_empty())).then_some(texts)
}

/// The owner's memory texts that none of its embeddings carries, with their
/// index in the text list.
fn unembedded_memory_texts(
    owner: Option<&LegacyBackupMemoryEmbeddingOwner>,
    texts: Option<&str>,
) -> Vec<(usize, String)> {
    let mut embedded = owner
        .into_iter()
        .flat_map(|owner| &owner.memories)
        .map(|memory| memory.text.trim())
        .collect::<Vec<_>>();
    let texts = texts
        .and_then(|texts| serde_json::from_str::<Vec<String>>(texts).ok())
        .unwrap_or_default();
    let mut unembedded = Vec::new();
    for (index, text) in texts.iter().enumerate() {
        let text = text.trim();
        if text.is_empty() || text.len() > lettuce_memory::MAX_MEMORY_TEXT_BYTES {
            continue;
        }
        match embedded.iter().position(|embedded| *embedded == text) {
            Some(position) => {
                embedded.swap_remove(position);
            }
            None => unembedded.push((index, text.to_owned())),
        }
    }
    unembedded
}

/// Turns legacy `companion_turn_effects` rows into effect records on the
/// imported conversations. A row becomes a record only when its assistant
/// message was imported with a generation turn (the newest one, which is the
/// generation the row last described) and its deltas are valid; memory
/// changes keep the memories the import wrote. Every row stays verbatim in
/// the run's provenance either way.
fn attach_companion_effects(
    conversations: &mut [LegacyConversationRecord],
    sessions: &[LegacyBackupDirectSession],
    preserved: &[lettuce_transfer::LegacyPreservedRow],
    pools: &[lettuce_transfer::LegacyCompanionPool],
    scope: LegacyIdScope,
) {
    for row in preserved
        .iter()
        .filter(|row| row.source_table == "companion_turn_effects")
    {
        let Ok(serde_json::Value::Object(row)) = serde_json::from_str(&row.row_json) else {
            continue;
        };
        let text = |column: &str| row.get(column).and_then(serde_json::Value::as_str);
        let Some(session) = text("session_id")
            .and_then(|id| sessions.iter().find(|session| session.source_id == id))
        else {
            continue;
        };
        let conversation_id =
            ConversationId::from_uuid(scope.source("conversation", &session.source_id));
        let Some(record) = conversations
            .iter_mut()
            .find(|record| record.history.aggregate.conversation.id == conversation_id)
        else {
            continue;
        };
        let pool = record
            .companion
            .as_ref()
            .and_then(|companion| {
                pools
                    .iter()
                    .find(|pool| pool.character_id == companion.owner.character_id)
            })
            .map(|pool| &pool.space);
        if let Some(effect) = legacy_companion_effect(&row, record, pool, session, scope) {
            record.companion_effects.push(effect);
        }
    }
}

fn legacy_companion_effect(
    row: &serde_json::Map<String, serde_json::Value>,
    record: &LegacyConversationRecord,
    pool: Option<&lettuce_transfer::BackupMemorySpace>,
    session: &LegacyBackupDirectSession,
    scope: LegacyIdScope,
) -> Option<lettuce_companions::CompanionTurnEffect> {
    use lettuce_companions::{
        CompanionEffectSourceWindow, CompanionEmotionDelta, CompanionMemoryChanges,
        CompanionSignalChanges, CompanionTurnEffect, CompanionTurnEffectSeed,
        CompanionTurnEffectStatus, RelationshipDelta,
    };
    let text = |column: &str| row.get(column).and_then(serde_json::Value::as_str);
    let json = |column: &str| {
        text(column).and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
    };
    let integer = |column: &str| row.get(column).and_then(serde_json::Value::as_i64);
    let conversation_id = record.history.aggregate.conversation.id;
    let imported = |legacy: &str| {
        let id = MessageId::from_uuid(scope.source("message", legacy));
        record
            .history
            .messages
            .iter()
            .any(|message| message.message.id == id)
            .then_some(id)
    };
    let assistant_message_id = imported(text("assistant_message_id")?)?;
    let turn = record
        .turns
        .iter()
        .filter(|turn| match turn.target {
            GenerationTarget::NewAssistant { message_id, .. }
            | GenerationTarget::ExistingCandidate { message_id, .. } => {
                message_id == assistant_message_id
            }
        })
        .max_by_key(|turn| (turn.created_at, turn.id))?;
    let status = match text("status")? {
        "processing" => CompanionTurnEffectStatus::Processing,
        "ready" => CompanionTurnEffectStatus::Ready,
        "failed" => CompanionTurnEffectStatus::Failed,
        _ => return None,
    };
    let seed = CompanionTurnEffectSeed {
        relationship_delta: serde_json::from_value::<RelationshipDelta>(json(
            "relationship_delta",
        )?)
        .ok()?,
        emotion_delta: serde_json::from_value::<CompanionEmotionDelta>(json("emotion_delta")?)
            .ok()?,
        signal_changes: serde_json::from_value::<CompanionSignalChanges>(json("signal_changes")?)
            .ok()?,
        ..Default::default()
    };
    seed.validate().ok()?;
    let memory_ids = record
        .memory
        .iter()
        .chain(pool)
        .flat_map(|space| space.snapshot.items.iter().map(|item| item.id))
        .collect::<std::collections::BTreeSet<_>>();
    let pool = format!("companion-pool:{}", session.character_source_id);
    let memory_changes = json("memory_changes")?;
    let changed = |kind: &str| {
        memory_changes
            .get(kind)
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| item.get("memoryId").and_then(serde_json::Value::as_str))
            .filter_map(|legacy| {
                [session.source_id.as_str(), pool.as_str()]
                    .into_iter()
                    .map(|source| memory_item_id(scope, source, legacy))
                    .find(|id| memory_ids.contains(id))
            })
            .collect::<Vec<_>>()
    };
    let user_message_id = text("user_message_id").and_then(imported);
    let created_at = integer("created_at")?;
    let window = json("source_window")?;
    let source_window = window
        .get("enqueuedAt")
        .and_then(serde_json::Value::as_i64)
        .map(|enqueued_at| CompanionEffectSourceWindow {
            // Legacy serialised the window's message ids from a `HashSet`
            // (`finalize_companion_turn_effects` in the old app), so their order was
            // not stable between instances. The window always covered exactly this
            // turn's user and assistant messages, so rebuild it in the canonical
            // [user?, assistant] order the backup graph verifies against instead of
            // trusting the stored order.
            message_ids: user_message_id
                .into_iter()
                .chain(std::iter::once(assistant_message_id))
                .collect(),
            // Legacy read the job's `enqueued_at` just before the effect's
            // `created_at` (two separate clock reads, enqueue first), so the window
            // can land a millisecond before the effect. The backup graph requires
            // the window not to predate the effect, so clamp it up to `created_at`.
            enqueued_at: TimestampMillis::new(enqueued_at.max(created_at)),
        });
    if status == CompanionTurnEffectStatus::Ready && source_window.is_none() {
        return None;
    }
    let summary = text("summary").map(str::to_owned);
    if summary.as_ref().is_some_and(|value| value.len() > 8 * 1024) {
        return None;
    }
    let updated_at = integer("updated_at")?.max(created_at);
    Some(CompanionTurnEffect {
        id: lettuce_types::CompanionEffectId::from_uuid(
            scope.source("companion_effect", text("id")?),
        ),
        conversation_id,
        turn_id: turn.id,
        user_message_id,
        assistant_message_id,
        status,
        summary,
        seed,
        memory_changes: CompanionMemoryChanges {
            added: changed("added"),
            updated: changed("updated"),
            superseded: changed("superseded"),
        },
        source_window,
        created_at: TimestampMillis::new(created_at),
        updated_at: TimestampMillis::new(updated_at),
    })
}

/// Legacy branch sessions copied their parent's memories with the same ids,
/// and memory ids are unique across spaces, so each owner derives its own.
fn memory_item_id(scope: LegacyIdScope, source_id: &str, legacy_id: &str) -> MemoryId {
    MemoryId::from_uuid(scope.derived("memory", source_id, &format!("memory-item:{legacy_id}")))
}

pub(crate) fn committed_stage<S: LegacyImportRepository>(
    sources: &S,
    admission: &LegacyImportAdmission,
    source_fingerprint: &lettuce_types::ContentHash,
    stage: lettuce_transfer::LegacyImportStage,
    record_count: usize,
) -> Result<Option<LegacyImportStageReceipt>, Error> {
    let Some(receipt) = sources.stage_receipt(
        admission.run_id,
        stage,
        (&admission.plan_fingerprint, source_fingerprint),
    )?
    else {
        return Ok(None);
    };
    if receipt.record_count != u64::try_from(record_count).map_err(|_| Error::InvalidInput)? {
        return Err(Error::Conflict);
    }
    Ok(Some(receipt))
}

pub(crate) fn launch_key(scope: LegacyIdScope, source_id: &str) -> Result<IdempotencyKey, Error> {
    IdempotencyKey::new(format!(
        "legacy-import.{}",
        scope.source("conversation", source_id)
    ))
    .map_err(|_| Error::InvalidInput)
}

pub(crate) fn opens_with_scene(first: Option<(&str, &str)>) -> bool {
    first.is_some_and(|(role, content)| role == "scene" && !content.trim().is_empty())
}

pub(crate) fn legacy_user() -> DirectUserParticipant {
    DirectUserParticipant {
        display_name: "User".to_owned(),
        authored_description: None,
    }
}

pub(crate) fn persona_selection(
    disabled: bool,
    persona_source_id: Option<&str>,
    context: &ImportContext,
) -> Result<LaunchSelection<PersonaId>, Error> {
    if disabled {
        return Ok(LaunchSelection::Disabled);
    }
    persona_source_id.map_or(Ok(LaunchSelection::Inherit), |id| {
        context
            .personas
            .get(&parse(id)?)
            .copied()
            .map(LaunchSelection::Explicit)
            .ok_or(Error::InvalidInput)
    })
}

pub(crate) fn selected_model(
    selection: &SnapshotSelection<ModelSelectionSnapshot>,
) -> Option<ModelSelectionSnapshot> {
    match selection {
        SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => {
            Some(model.clone())
        }
        _ => None,
    }
}

/// Freeze each referenced model once per conversation. A launch default
/// alone is not evidence of which model generated a historical reply.
fn historical_models<S: DirectLaunchSources>(
    sources: &S,
    context: &ImportContext,
    source: &mut LegacyConversationSource<'_>,
) -> Result<BTreeMap<ModelProfileId, ModelSelectionSnapshot>, Error> {
    use lettuce_models::{ModelProfileRepository, ProviderAccountRepository};

    let mut models = BTreeMap::new();
    for message in source
        .messages
        .iter()
        .skip(1)
        .filter(|m| m.role == "assistant")
    {
        let ids = message
            .variants
            .iter()
            .map(|variant| variant.model_source_id.or(message.model_source_id))
            .chain(
                message
                    .variants
                    .is_empty()
                    .then_some(message.model_source_id),
            )
            .flatten();
        for id in ids.filter_map(|id| id.parse::<ModelProfileId>().ok()) {
            let Some(destination) = context.model_destination(id) else {
                continue;
            };
            if models.contains_key(&id) {
                continue;
            }
            if let Some(model) = source.model.as_ref().filter(|m| m.source_id == destination) {
                models.insert(id, model.clone());
                continue;
            }
            let Some(profile) =
                ModelProfileRepository::get(sources, destination).map_err(|_| Error::Storage)?
            else {
                continue;
            };
            let Some(account) =
                ProviderAccountRepository::get(sources, profile.provider_account_id)
                    .map_err(|_| Error::Storage)?
            else {
                continue;
            };
            let draft = crate::launch::documents::draft(
                lettuce_types::SnapshotArtifactId::from_uuid(context.scope.derived(
                    "snapshot_artifact",
                    source.source_id,
                    &format!("history:model:{destination}"),
                )),
                profile.revision,
                crate::launch::documents::model_body(&profile, &account),
            )
            .map_err(|_| Error::InvalidInput)?;
            let snapshot = crate::launch::planner::model_snapshot(&profile, &account, &draft);
            models.insert(id, snapshot);
            source.snapshots.push(draft);
        }
    }
    Ok(models)
}

pub(crate) fn conversation_record<S: DirectLaunchSources>(
    sources: &S,
    mut source: LegacyConversationSource<'_>,
    context: &ImportContext,
) -> Result<LegacyConversationRecord, Error> {
    let conversation_id =
        ConversationId::from_uuid(context.scope.source("conversation", source.source_id));
    let branch_id = ConversationBranchId::from_uuid(context.scope.derived(
        "conversation_branch",
        source.source_id,
        "branch",
    ));
    let created_at = timestamp(source.created_at)?;
    let updated_at = timestamp(source.updated_at)?.max(created_at);
    let user = source
        .participants
        .iter()
        .find(|participant| participant.role == ParticipantRole::User)
        .map(|participant| participant.id)
        .ok_or(Error::InvalidInput)?;
    let scene_origin = source
        .initial_timeline
        .iter()
        .find_map(|entry| match &entry.origin {
            origin @ InitialMessageOrigin::SelectedScene { .. } => Some(origin.clone()),
            InitialMessageOrigin::StarterMessage { .. } => None,
        });
    let opens = opens_with_scene(
        source
            .messages
            .first()
            .map(|message| (message.role, message.content)),
    );
    // Preserve the saved edit even if its original variant disappeared.
    for message in &mut source.messages {
        if !message.variants.is_empty() {
            let active = &message.variants[active_variant_index(message)];
            message.author = active.author.or(message.author);
            if message.selected_variant_source_id.is_none() && active.content != message.content {
                message.variants.push(message.stored_variant());
            }
        }
    }
    let historical_models = historical_models(sources, context, &mut source)?;
    let mut writer = SessionWriter {
        conversation_id,
        branch_id,
        user,
        historical_models,
        context,
        messages: Vec::new(),
        turns: Vec::new(),
        usage: Vec::new(),
        generation_stats: Vec::new(),
        unlinked_stats: 0,
    };
    let mut parent: Option<(MessageId, MessageRole)> = None;
    for (index, message) in source.messages.iter().enumerate() {
        let origin = (index == 0 && opens)
            .then(|| scene_origin.clone())
            .flatten();
        parent = Some(writer.push(message, parent, origin)?);
    }
    if writer.unlinked_stats > 0 {
        tracing::warn!(
            conversation_id = %conversation_id,
            skipped = writer.unlinked_stats,
            "legacy speed stats of replies imported without a generation were not kept"
        );
    }
    let conversation = Conversation {
        origin_conversation_id: source.origin.map(|origin| origin.conversation_id),
        origin_message_id: source.origin.and_then(|origin| origin.message_id),
        id: conversation_id,
        lifecycle: if source.archived {
            ConversationLifecycle::Archived
        } else {
            ConversationLifecycle::Active
        },
        title: source.title,
        kind: source.kind,
        active_branch_id: branch_id,
        participants: source
            .participants
            .iter()
            .map(|draft| ConversationParticipant {
                id: draft.id,
                role: draft.role,
                ordinal: draft.ordinal,
                enabled: draft.enabled,
                muted: draft.muted,
                source: draft.source,
                display_name: draft.display_name.clone(),
                authored_description: draft.authored_description.clone(),
                model_selection: draft.model_selection.clone(),
                revision: Revision::INITIAL,
                created_at,
                updated_at: created_at,
                member_snapshot: None,
            })
            .collect(),
        current_settings: source.settings,
        revision: Revision::INITIAL,
        created_at,
        updated_at,
    };
    let branch = ConversationBranch {
        label: None,
        label_updated_at: None,
        id: branch_id,
        conversation_id,
        parent_branch_id: None,
        fork_message_id: None,
        head_message_id: parent.map(|(id, _)| id),
        status: BranchStatus::Active,
        revision: Revision::INITIAL,
        created_at,
        updated_at,
    };
    let (memory, memory_projections) = memory_space(
        context.scope,
        conversation_id,
        branch_id,
        source.source_id,
        source.memory,
        source.memory_texts,
        source.memory_summary,
        source.memory_summary_token_count,
        source.memory_tool_events,
        &writer.messages,
        updated_at,
    )?;
    Ok(LegacyConversationRecord {
        history: BackupConversation {
            aggregate: ConversationAggregate {
                conversation,
                branches: vec![branch],
            },
            messages: writer.messages,
        },
        turns: writer.turns,
        usage: writer.usage,
        generation_stats: writer.generation_stats,
        snapshots: source.snapshots,
        memory,
        memory_projections,
        companion: None,
        companion_effects: Vec::new(),
    })
}

struct SessionWriter<'a> {
    conversation_id: ConversationId,
    branch_id: ConversationBranchId,
    user: ConversationParticipantId,
    historical_models: BTreeMap<ModelProfileId, ModelSelectionSnapshot>,
    context: &'a ImportContext,
    messages: Vec<BackupMessage>,
    turns: Vec<GenerationTurn>,
    usage: Vec<UsageEvent>,
    generation_stats: Vec<lettuce_transfer::LegacyGenerationStats>,
    unlinked_stats: usize,
}

impl SessionWriter<'_> {
    /// A variant's own attachments (group chats) plus, for the variant legacy
    /// rendered, the message's attachments.
    fn variant_attachments(
        &self,
        legacy: &TimelineMessage<'_>,
        variant: &TimelineVariant<'_>,
        active: bool,
    ) -> Vec<MessagePart> {
        let mut columns = Vec::with_capacity(2);
        columns.extend(variant.attachments_json);
        if active {
            columns.push(legacy.attachments_json);
        }
        self.context.attachment_parts(&columns)
    }

    fn push(
        &mut self,
        legacy: &TimelineMessage<'_>,
        parent: Option<(MessageId, MessageRole)>,
        origin: Option<InitialMessageOrigin>,
    ) -> Result<(MessageId, MessageRole), Error> {
        let message_id =
            MessageId::from_uuid(self.context.scope.source("message", legacy.source_id));
        let created_at = timestamp(legacy.created_at)?;
        let effective_time = legacy
            .effective_at
            .map(TimestampMillis::new)
            .unwrap_or(created_at);
        let (role, author, visibility) = match (legacy.role, origin.is_some()) {
            ("scene", true) => (MessageRole::Scene, None, MessageVisibility::Visible),
            ("scene", false) => (MessageRole::System, None, MessageVisibility::Visible),
            ("user", _) => (
                MessageRole::User,
                Some(self.user),
                MessageVisibility::Visible,
            ),
            ("assistant", _) => (
                MessageRole::Assistant,
                Some(legacy.author.ok_or(Error::InvalidInput)?),
                MessageVisibility::Visible,
            ),
            ("system", _) => (
                MessageRole::System,
                None,
                if legacy.visible_in_chat {
                    MessageVisibility::Visible
                } else {
                    MessageVisibility::Hidden
                },
            ),
            _ => return Err(Error::InvalidInput),
        };
        let mut revisions = Vec::new();
        let mut candidates = Vec::new();
        let variants_as_candidates = role == MessageRole::Assistant && parent.is_some();
        if !variants_as_candidates {
            self.unlinked_stats += legacy
                .variants
                .iter()
                .enumerate()
                .filter(|(index, variant)| !variant_speed(legacy, variant, *index).is_empty())
                .count()
                .max(usize::from(
                    legacy.variants.is_empty() && !legacy.speed.is_empty(),
                ));
        }
        let active_render_source = if variants_as_candidates {
            self.push_candidates(legacy, message_id, parent, &mut candidates)?
        } else if legacy.variants.is_empty() {
            let revision = MessageRevision {
                id: MessageRevisionId::from_uuid(self.context.scope.derived(
                    "message_revision",
                    legacy.source_id,
                    "revision",
                )),
                message_id,
                sequence: Revision::INITIAL,
                parts: parts(
                    legacy.content,
                    legacy.reasoning,
                    self.context.attachment_parts(&[legacy.attachments_json]),
                ),
                authored_at: created_at,
                source_turn_id: None,
                provider_replay: None,
                supersedes_candidate_id: None,
            };
            let active = MessageRenderSource::Revision(revision.id);
            revisions.push(revision);
            active
        } else {
            let mut active = None;
            for (index, variant) in legacy.variants.iter().enumerate() {
                let revision = MessageRevision {
                    id: MessageRevisionId::from_uuid(self.context.scope.derived(
                        "message_revision",
                        variant.source_id.unwrap_or(legacy.source_id),
                        "revision",
                    )),
                    message_id,
                    sequence: Revision::new(
                        u64::try_from(index + 1).map_err(|_| Error::InvalidInput)?,
                    ),
                    parts: parts(
                        variant.content,
                        variant.reasoning.or((index == active_variant_index(legacy))
                            .then_some(legacy.reasoning)
                            .flatten()),
                        self.variant_attachments(
                            legacy,
                            variant,
                            index == active_variant_index(legacy),
                        ),
                    ),
                    authored_at: timestamp(variant.created_at)?,
                    source_turn_id: None,
                    provider_replay: None,
                    supersedes_candidate_id: None,
                };
                if index == active_variant_index(legacy) {
                    active = Some(revision.id);
                }
                revisions.push(revision);
            }
            MessageRenderSource::Revision(active.ok_or(Error::InvalidInput)?)
        };
        let author = match active_render_source {
            MessageRenderSource::Candidate(active) => candidates
                .iter()
                .find(|candidate| candidate.id == active)
                .map(|candidate| candidate.author_participant_id)
                .or(author),
            MessageRenderSource::Revision(_) => author,
        };
        let timeline_ordinal =
            u64::try_from(self.messages.len() + 1).map_err(|_| Error::InvalidInput)?;
        self.messages.push(BackupMessage {
            message: Message {
                id: message_id,
                conversation_id: self.conversation_id,
                branch_id: self.branch_id,
                parent_message_id: parent.map(|(id, _)| id),
                author_participant_id: author,
                role,
                logical_time: created_at,
                effective_time,
                visibility,
                pinned: legacy.pinned,
                scene_edited: legacy.scene_edited && role == MessageRole::Scene,
                active_render_source,
                revision: Revision::INITIAL,
                created_at,
                updated_at: created_at,
            },
            timeline_ordinal,
            initial_origin: origin,
            copied_scene_source: None,
            historical_media_revision_ids: revisions
                .iter()
                .filter(|revision| {
                    active_render_source != MessageRenderSource::Revision(revision.id)
                        && has_media(&revision.parts)
                })
                .map(|revision| revision.id)
                .collect(),
            historical_media_candidate_ids: candidates
                .iter()
                .filter(|candidate| {
                    active_render_source != MessageRenderSource::Candidate(candidate.id)
                        && has_media(&candidate.parts)
                })
                .map(|candidate| candidate.id)
                .collect(),
            revisions,
            candidates,
        });
        Ok((message_id, role))
    }

    fn push_candidates(
        &mut self,
        legacy: &TimelineMessage<'_>,
        message_id: MessageId,
        parent: Option<(MessageId, MessageRole)>,
        candidates: &mut Vec<MessageCandidate>,
    ) -> Result<MessageRenderSource, Error> {
        let (parent_id, parent_role) = parent.ok_or(Error::InvalidInput)?;
        let imported_variant = legacy.stored_variant();
        let imported = legacy.variants.is_empty();
        let variants: Vec<&TimelineVariant<'_>> = if imported {
            vec![&imported_variant]
        } else {
            legacy.variants.iter().collect()
        };
        let mut previous: Option<MessageCandidateId> = None;
        let mut active = None;
        let active_index = active_variant_index(legacy);
        for (index, variant) in variants.iter().copied().enumerate() {
            let model = variant
                .model_source_id
                .or(legacy.model_source_id)
                .and_then(|id| id.parse::<ModelProfileId>().ok())
                .and_then(|id| self.historical_models.get(&id));
            let key = variant
                .source_id
                .map_or_else(|| format!("{}.imported", legacy.source_id), str::to_owned);
            let candidate_id =
                MessageCandidateId::from_uuid(self.context.scope.source("message_candidate", &key));
            let turn_id = GenerationTurnId::from_uuid(self.context.scope.derived(
                "generation_turn",
                &key,
                "turn",
            ));
            let attempt_id = GenerationAttemptId::from_uuid(self.context.scope.derived(
                "generation_attempt",
                &key,
                "attempt",
            ));
            let usage_event_id =
                UsageEventId::from_uuid(self.context.scope.derived("usage_event", &key, "usage"));
            let at = timestamp(variant.created_at)?;
            let (operation, input, target) = match previous {
                None if parent_role == MessageRole::User => (
                    GenerationOperation::Send,
                    GenerationInput::UserMessage {
                        message_id: parent_id,
                    },
                    GenerationTarget::NewAssistant {
                        message_id,
                        parent_message_id: Some(parent_id),
                    },
                ),
                None => (
                    GenerationOperation::Continue,
                    GenerationInput::ExistingHead {
                        head_message_id: parent_id,
                    },
                    GenerationTarget::NewAssistant {
                        message_id,
                        parent_message_id: Some(parent_id),
                    },
                ),
                Some(prior) => (
                    GenerationOperation::Regenerate,
                    GenerationInput::ExistingCandidate {
                        message_id,
                        candidate_id: prior,
                    },
                    GenerationTarget::ExistingCandidate {
                        message_id,
                        prior_candidate_id: prior,
                    },
                ),
            };
            self.turns.push(GenerationTurn {
                id: turn_id,
                conversation_id: self.conversation_id,
                branch_id: self.branch_id,
                operation,
                input,
                target,
                swap_roles: false,
                retry_of_turn_id: None,
                idempotency_key: IdempotencyKey::new(format!("legacy-import.turn.{turn_id}"))
                    .map_err(|_| Error::InvalidInput)?,
                correlation_id: None,
                status: GenerationTurnStatus::Succeeded,
                selected_speaker: None,
                guidance: None,
                requested_model_override: None,
                forced_speaker: None,
                resolved_model: model.cloned(),
                prompt: None,
                lorebooks: Vec::new(),
                memory: None,
                candidate_ids: vec![candidate_id],
                selected_candidate_id: Some(candidate_id),
                attempts: vec![GenerationAttempt {
                    id: attempt_id,
                    turn_id,
                    ordinal: 0,
                    parent_attempt_id: None,
                    status: GenerationAttemptStatus::Succeeded,
                    job_idempotency_key: IdempotencyKey::new(format!(
                        "generation.{turn_id}.{attempt_id}"
                    ))
                    .map_err(|_| Error::InvalidInput)?,
                    job_id: None,
                    started_at: Some(at),
                    finished_at: Some(at),
                    candidate_ids: vec![candidate_id],
                    usage_event_id: Some(usage_event_id),
                    failure: None,
                }],
                failure: None,
                revision: Revision::INITIAL,
                created_at: at,
                updated_at: at,
            });
            let counters = match (variant.prompt_tokens, variant.completion_tokens) {
                (Some(input_tokens), Some(output_tokens)) if model.is_some() => {
                    UsageCounters::Known(InferenceUsage {
                        provider_reported_cost: None,
                        cache_write_tokens: None,
                        web_search_requests: None,
                        cached_input_tokens: None,
                        reasoning_tokens: None,
                        image_tokens: None,
                        audio_tokens: None,
                        total_tokens: variant.total_tokens,
                        input_tokens,
                        output_tokens,
                    })
                }
                _ if imported => UsageCounters::Unavailable(UsageUnavailableReason::Imported),
                _ => UsageCounters::Unavailable(UsageUnavailableReason::ProviderOmitted),
            };
            let speed = variant_speed(legacy, variant, index);
            // Known usage requires both model and provider provenance. Preserve
            // partial counts and counts from deleted models in message metrics.
            let has_counts = variant.prompt_tokens.is_some()
                || variant.completion_tokens.is_some()
                || variant.total_tokens.is_some();
            if !speed.is_empty()
                || (has_counts && matches!(counters, UsageCounters::Unavailable(_)))
            {
                self.generation_stats
                    .push(lettuce_transfer::LegacyGenerationStats {
                        attempt_id,
                        created_at: at,
                        summary: speed.summary(variant),
                    });
            }
            self.usage.push(UsageEvent {
                id: usage_event_id,
                origin: lettuce_usage::UsageEventOrigin::LegacyImport,
                record: UsageRecord {
                    snapshot: None,
                    turn_id,
                    attempt_id,
                    outcome: UsageOutcome::Succeeded,
                    usage: counters,
                    model_profile_id: model.map(|model| model.source_id),
                    model_revision: model.map(|model| model.source_revision),
                    provider_account_id: model.map(|model| model.provider_account_id),
                    provider_account_revision: model.map(|model| model.provider_account_revision),
                    recorded_at: at,
                },
            });
            candidates.push(MessageCandidate {
                id: candidate_id,
                message_id,
                turn_id,
                attempt_id,
                author_participant_id: variant
                    .author
                    .or(legacy.author)
                    .ok_or(Error::InvalidInput)?,
                ordinal: u16::try_from(index).map_err(|_| Error::InvalidInput)?,
                parts: parts(
                    variant.content,
                    variant.reasoning.or((index == active_index)
                        .then_some(legacy.reasoning)
                        .flatten()),
                    self.variant_attachments(legacy, variant, index == active_index),
                ),
                model: model.cloned(),
                created_at: at,
                provider_replay: None,
            });
            if index == active_index {
                active = Some(candidate_id);
            }
            previous = Some(candidate_id);
        }
        Ok(MessageRenderSource::Candidate(
            active.or(previous).ok_or(Error::InvalidInput)?,
        ))
    }
}

/// A variant's own speed stats; the rendered variant without any falls back
/// to the message row's, which are the rendered variant's.
fn variant_speed<'a>(
    legacy: &TimelineMessage<'a>,
    variant: &TimelineVariant<'a>,
    index: usize,
) -> TimelineSpeed<'a> {
    if variant.speed.is_empty() && index == active_variant_index(legacy) {
        legacy.speed
    } else {
        variant.speed
    }
}

/// Legacy rendered the selected variant, and without a selection the message
/// content, which edits kept equal to one variant; the last one is the
/// fallback when neither matches.
fn active_variant_index(legacy: &TimelineMessage<'_>) -> usize {
    legacy
        .selected_variant_source_id
        .and_then(|selected| {
            legacy
                .variants
                .iter()
                .position(|variant| variant.source_id == Some(selected))
        })
        .or_else(|| {
            legacy
                .variants
                .iter()
                .rposition(|variant| variant.content == legacy.content)
        })
        .unwrap_or_else(|| legacy.variants.len().saturating_sub(1))
}

pub(crate) fn import_context(
    admission: &LegacyImportAdmission,
    plan: &LegacyImportPlan,
) -> ImportContext {
    let mut providers = BTreeMap::new();
    let mut models = BTreeMap::new();
    let mut personas = BTreeMap::new();
    let mut prompts = BTreeMap::new();
    let mut lorebooks = BTreeMap::new();
    let mut media = BTreeMap::new();
    for assignment in &admission.assignments {
        match assignment {
            LegacyImportAssignment::Prompt {
                legacy_id,
                destination_id,
            } => {
                prompts.insert(legacy_id.clone(), *destination_id);
            }
            LegacyImportAssignment::Lorebook {
                legacy_id,
                destination_id,
            } => {
                lorebooks.insert(*legacy_id, *destination_id);
            }
            LegacyImportAssignment::ProviderAccount {
                legacy_id,
                destination_id,
                ..
            } => {
                providers.insert(*legacy_id, *destination_id);
            }
            LegacyImportAssignment::ModelProfile {
                legacy_id,
                destination_id,
            } => {
                models.insert(*legacy_id, *destination_id);
            }
            LegacyImportAssignment::Persona {
                legacy_id,
                destination_id,
            } => {
                personas.insert(*legacy_id, *destination_id);
            }
            LegacyImportAssignment::Media {
                relative_path,
                destination_id,
                ..
            } => {
                media.insert(relative_path.clone(), *destination_id);
            }
            _ => {}
        }
    }
    let models = plan
        .provider_models
        .model_profiles
        .iter()
        .filter_map(|model| {
            Some((
                model.id,
                (
                    *models.get(&model.id)?,
                    *providers.get(&model.provider_account_id)?,
                ),
            ))
        })
        .collect();
    let backgrounds = plan
        .media
        .media
        .iter()
        .flat_map(|candidate| {
            candidate
                .uses
                .iter()
                .filter_map(|media_use| match media_use {
                    lettuce_transfer::LegacyMediaUse::ConversationBackground {
                        session_id,
                        group,
                    } => Some((
                        (session_id.clone(), *group),
                        *media.get(&candidate.relative_path)?,
                    )),
                    _ => None,
                })
        })
        .collect();
    ImportContext {
        models,
        personas,
        prompts,
        lorebooks,
        media,
        backgrounds,
        scope: LegacyIdScope::new(),
        dynamic_memory_enabled: false,
    }
}

pub(crate) fn parse<T: std::str::FromStr>(value: &str) -> Result<T, Error> {
    value.parse().map_err(|_| Error::InvalidInput)
}

// Legacy timestamps are epoch millis and may be negative (pre-1970); the signed
// `TimestampMillis` preserves them, so every `i64` converts without rejection.
fn timestamp(value: i64) -> Result<TimestampMillis, Error> {
    Ok(TimestampMillis::new(value))
}

fn has_media(parts: &[MessagePart]) -> bool {
    parts
        .iter()
        .any(|part| matches!(part, MessagePart::MediaAsset { .. }))
}

/// Legacy chat parts: reasoning, the text, then its attachments.
fn parts(
    content: &str,
    reasoning: Option<&str>,
    attachments: Vec<MessagePart>,
) -> Vec<MessagePart> {
    let mut parts = Vec::new();
    if let Some(reasoning) = reasoning.filter(|value| !value.trim().is_empty()) {
        parts.push(MessagePart::ReasoningSummary {
            text: reasoning.to_owned(),
        });
    }
    if !content.is_empty() {
        parts.push(MessagePart::Text {
            text: content.to_owned(),
        });
    }
    parts.extend(attachments);
    parts
}

#[cfg(test)]
mod tests {
    use lettuce_conversations::{ConversationClockSettings, ConversationTimeOverride};

    use super::*;

    #[test]
    fn a_sync_branch_identifies_the_original_after_an_edit_at_a_tied_timestamp() {
        let hash = blake3::hash(b"sync-message-copy\0branch\0second");
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&hash.as_bytes()[..16]);
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let copy = uuid::Uuid::from_bytes(bytes).to_string();
        let scope = LegacyIdScope::new();
        let origin = branch_origin(
            scope,
            "parent",
            "branch",
            vec![
                ("first", "assistant", 10, "reply"),
                ("second", "assistant", 10, "edited"),
            ],
            vec![(&copy, "assistant", 10, "reply")],
            Some(&copy),
        );
        assert_eq!(
            origin.message_id.expect("message").as_uuid(),
            scope.source("message", "second")
        );
    }

    #[test]
    fn a_branch_keeps_its_place_among_equal_replies_after_an_earlier_edit() {
        let scope = LegacyIdScope::new();
        let origin = branch_origin(
            scope,
            "parent",
            "branch",
            vec![
                ("first", "assistant", 10, "OK"),
                ("second", "assistant", 10, "OK"),
            ],
            vec![
                ("copy-1", "assistant", 10, "edited"),
                ("copy-2", "assistant", 10, "OK"),
            ],
            Some("copy-2"),
        );
        assert_eq!(
            origin.message_id.expect("message").as_uuid(),
            scope.source("message", "second")
        );
    }

    #[test]
    fn signed_companion_runtime_dates_preserve_state_instead_of_falling_back() {
        let initial = lettuce_companions::initial_runtime_state(&Default::default());
        for date in [i64::MIN, -315_619_200_000, -1, 0, i64::MAX] {
            for encoded in [
                serde_json::json!(date),
                serde_json::json!(u64::from_le_bytes(date.to_le_bytes())),
            ] {
                let raw = serde_json::json!({
                    "emotionalState": { "felt": { "warmth": 0.7 }, "confidence": 0.75, "updatedAt": encoded },
                    "relationshipState": { "closeness": -0.4, "trust": -0.3, "affection": 0.2, "tension": 0.1, "stability": 0.6, "interactionCount": 7, "lastInteractionAt": encoded },
                    "activeSignals": ["greeting"], "updatedAt": encoded
                });
                let state = legacy_companion_state(&raw.to_string(), &initial)
                    .expect("legacy runtime state");
                assert_eq!(state.updated_at.get(), date);
                assert_eq!(state.emotional_state.updated_at.get(), date);
                assert_eq!(state.relationship_state.last_interaction_at.get(), date);
                assert_eq!(
                    state.emotional_state.levels,
                    lettuce_companions::FeelingLevels::default()
                );
                assert_eq!(state.relationship_state.closeness, -0.4);
                assert_eq!(state.relationship_state.interaction_count, 7);
                assert!(state.active_signals.is_empty());
                lettuce_companions::validate_runtime_state(&state).expect("valid imported state");
            }
        }
    }

    #[test]
    fn unsigned_legacy_clock_anchors_recover_the_signed_effective_time() {
        let date = -315_619_200_000_i64;
        for mode in ["frozen", "ticking"] {
            let raw = serde_json::json!({ "preferences": { "timeAwarenessEnabled": true, "timeOverride": {
                "mode": mode, "anchorMs": u64::from_le_bytes(date.to_le_bytes()), "setAtMs": 4
            } } });
            let clock = legacy_companion_clock(&raw.to_string()).expect("legacy clock");
            let expected = if mode == "frozen" {
                ConversationTimeOverride::Frozen {
                    anchor_at: TimestampMillis::new(date),
                }
            } else {
                ConversationTimeOverride::Ticking {
                    anchor_at: TimestampMillis::new(date),
                    set_at: TimestampMillis::new(4),
                }
            };
            assert_eq!(clock.time_override, expected);
            clock.validate().expect("valid clock");
        }
    }

    #[test]
    fn saved_companion_clock_preserves_dates_before_epoch() {
        for mode in ["frozen", "ticking"] {
            let json = serde_json::json!({"preferences": {
                "timeAwarenessEnabled": true,
                "timeOverride": {"mode": mode, "anchorMs": -315_619_200_000_i64, "setAtMs": 4}
            }})
            .to_string();
            let clock = legacy_companion_clock(&json).expect("companion clock");
            assert!(clock.time_awareness_enabled);
            assert_eq!(
                clock.time_override,
                if mode == "frozen" {
                    ConversationTimeOverride::Frozen {
                        anchor_at: TimestampMillis::new(-315_619_200_000),
                    }
                } else {
                    ConversationTimeOverride::Ticking {
                        anchor_at: TimestampMillis::new(-315_619_200_000),
                        set_at: TimestampMillis::new(4),
                    }
                }
            );
            clock.validate().expect("valid companion clock");
        }
    }

    #[test]
    fn saved_companion_state_decides_the_clock_like_legacy_temporal_reads() {
        assert_eq!(legacy_companion_clock("null"), None);
        assert_eq!(
            legacy_companion_clock("{}"),
            Some(ConversationClockSettings::default())
        );
        assert_eq!(
            legacy_companion_clock(
                r#"{"preferences":{"time_awareness_enabled":true,"timeOverride":{"mode":"frozen"}}}"#
            ),
            Some(ConversationClockSettings {
                time_awareness_enabled: true,
                time_override: ConversationTimeOverride::Live,
            })
        );
        assert_eq!(
            legacy_companion_clock(
                r#"{"preferences":{"timeAwarenessEnabled":true,"timeOverride":{"mode":"ticking","anchorMs":10,"setAtMs":4}}}"#
            ),
            Some(ConversationClockSettings {
                time_awareness_enabled: true,
                time_override: ConversationTimeOverride::Ticking {
                    anchor_at: TimestampMillis::new(10),
                    set_at: TimestampMillis::new(4),
                },
            })
        );
        assert_eq!(
            legacy_companion_clock(
                r#"{"preferences":{"timeAwarenessEnabled":true,"timeOverride":{"mode":"ticking","anchorMs":-10,"setAtMs":-4}}}"#
            ),
            Some(ConversationClockSettings {
                time_awareness_enabled: true,
                time_override: ConversationTimeOverride::Live,
            })
        );
    }
}
