use std::time::Duration;

use lettuce_characters::{CharacterRepository, PersonaRepository};
use lettuce_context::{
    LifecycleStatus, PromptConditionContext, PromptDocument, PromptEntryChatMode, PromptEntryRole,
    PromptRenderContext, PromptRenderValues, PromptRepository, PromptVariable as Variable,
    render_prompt,
};
use lettuce_conversations::{
    ConversationKind, ConversationReader, ConversationRepositoryError, GenerationOperation,
    InferenceOutcome, InferencePort, InferenceRequest, MessagePart, MessageRole, MessageVisibility,
    OutputPolicy, ParticipantSource, PortError, ProviderContextPart, ProviderFailureKind,
    ProviderNeutralContext, ProviderNeutralMessage, ProviderReplayArtifactPort,
    ResolvedInferenceProfile, SafetyContext, ToolPolicy, effective_persona,
};
use lettuce_jobs::{
    JobError, JobErrorCode, JobSnapshot, JobStore, ResourceAvailability, StoreError, SubjectKind,
    WorkerId, handle::JobHandle,
};
use lettuce_models::{
    ChatParameterResolutionInput, ChatRequirements, ExpectedModelIdentity, ModelProfileRepository,
    ProviderAccountRepository,
};
use lettuce_settings::{GlobalSettingsStore, HelpMeReplyStyle};
use lettuce_types::{
    ConversationId, GenerationAttemptId, GenerationTurnId, PageLimit, PageRequest, RequestId,
    TimestampMillis,
};
use lettuce_usage::JobUsageLedger;

use crate::generation::runtime_text::{RuntimeText, RuntimeTextError};
use crate::jobs::job_inference_usage::{JobInferenceError, run_job_inference};
use crate::{BuiltInPromptId, cleanup_outcome_replays};

const HELP_ME_REPLY_STAGE: &str = "reply-helper";

/// `HELP_ME_REPLY_DEFAULTS` over the model's help-me-reply slot. Only the
/// direct helper passes top_k, the penalties and prompt caching.
fn help_me_reply_parameters(
    slot: &lettuce_models::FeatureGenerationParameters,
    group: bool,
    protocol: lettuce_models::ProviderProtocol,
    global: &lettuce_models::ModelSettingsLayer,
) -> ChatParameterResolutionInput {
    let fields = if group {
        crate::FeatureRequestFields::Sampling
    } else {
        crate::FeatureRequestFields::Full
    };
    crate::feature_parameter_input(
        slot,
        crate::HELP_ME_REPLY_DEFAULTS,
        fields,
        protocol,
        global,
    )
}

/// One "help me reply" request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyHelperRequest {
    pub conversation_id: ConversationId,
    pub request_id: RequestId,
    pub current_draft: Option<String>,
    pub swap_places: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyHelperReply {
    pub text: String,
    pub job: JobSnapshot,
}

#[derive(Debug, thiserror::Error)]
pub enum ReplyHelperError {
    #[error("Help Me Reply is disabled in settings")]
    Disabled,
    #[error("reply helper settings are unavailable: {0}")]
    Settings(lettuce_settings::GlobalSettingsStoreError),
    #[error("reply helper conversation lookup failed: {0}")]
    Conversation(ConversationRepositoryError),
    #[error("reply helper character lookup failed: {0:?}")]
    Character(lettuce_characters::RepositoryError),
    #[error("No characters found in group session")]
    NoCharacters,
    #[error("No conversation history to base reply on")]
    NoHistory,
    #[error("No model configured for Help Me Reply")]
    MissingModel,
    #[error("Help Me Reply model is invalid: {0}")]
    InvalidModel(lettuce_models::ChatProfileResolutionError),
    #[error("Help Me Reply model could not be read: {reason}")]
    ModelUnavailable { reason: String },
    #[error("Help Me Reply prompt is unavailable: {reason}")]
    MissingPrompt { reason: String },
    #[error("Help Me Reply prompt could not be rendered: {reason}")]
    InvalidPrompt { reason: String },
    #[error("reply helper job storage failed: {0}")]
    Jobs(#[from] StoreError),
    #[error("reply helper request was already settled")]
    AlreadySettled,
    #[error("reply helper job could not be claimed")]
    NotClaimed,
    #[error("reply helper inference failed: {0}")]
    Inference(PortError),
    #[error("reply helper usage evidence could not be recorded: {reason}")]
    Evidence { reason: String },
    #[error("Failed to extract text from response")]
    EmptyResponse,
    #[error("reply helper request was cancelled")]
    Cancelled,
    #[error("reply helper replay cleanup failed: {reason}")]
    ReplayCleanup { reason: String },
    #[error("reply helper result could not be stored: {reason}")]
    ResultStorage { reason: String },
}

impl From<crate::jobs::one_shot_job::OneShotJobError> for ReplyHelperError {
    fn from(error: crate::jobs::one_shot_job::OneShotJobError) -> Self {
        match error {
            crate::jobs::one_shot_job::OneShotJobError::Jobs(error) => Self::Jobs(error),
            crate::jobs::one_shot_job::OneShotJobError::AlreadySettled => Self::AlreadySettled,
            crate::jobs::one_shot_job::OneShotJobError::NotClaimed => Self::NotClaimed,
        }
    }
}

impl crate::jobs::one_shot_job::OneShotFailure for ReplyHelperError {
    fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    fn job_error(&self) -> JobError {
        job_error(self)
    }
}

/// Every port the reply helper reads; the composition root's database is one.
pub trait ReplyHelperSources:
    GlobalSettingsStore
    + ConversationReader
    + CharacterRepository
    + PersonaRepository
    + ModelProfileRepository
    + lettuce_models::GlobalModelSettingsRepository
    + ProviderAccountRepository
    + PromptRepository
    + JobStore
    + JobUsageLedger
    + ProviderReplayArtifactPort
{
}

impl<T> ReplyHelperSources for T where
    T: GlobalSettingsStore
        + ConversationReader
        + CharacterRepository
        + PersonaRepository
        + ModelProfileRepository
        + lettuce_models::GlobalModelSettingsRepository
        + ProviderAccountRepository
        + PromptRepository
        + JobStore
        + JobUsageLedger
        + ProviderReplayArtifactPort
{
}

/// A one-shot completion, driven by the live settings and sources, that
/// drafts the user's next message. It runs as a job so its usage evidence
/// and cancellation follow every other feature request.
#[derive(Debug)]
pub struct ReplyHelperCoordinator<'a, R: ?Sized, I: ?Sized> {
    repository: &'a R,
    inference: &'a I,
    cancellations: Option<&'a lettuce_inference::InferenceRuntime>,
    cancellation: Option<&'a lettuce_jobs::handle::CancellationToken>,
    claim: Option<&'a lettuce_jobs::ClaimRef>,
    recorder: Option<&'a dyn ResultRecorder>,
}

/// Stores a finished run's text before its job settles, so a reader of the
/// settled job finds it.
pub trait ResultRecorder: std::fmt::Debug + Send + Sync {
    /// `false` when the text could not be stored.
    fn record(&self, job_id: lettuce_types::JobId, text: &str) -> bool;
}

impl<'a, R: ?Sized, I: ?Sized> ReplyHelperCoordinator<'a, R, I> {
    #[must_use]
    pub const fn new(repository: &'a R, inference: &'a I) -> Self {
        Self {
            repository,
            inference,
            cancellations: None,
            cancellation: None,
            recorder: None,
            claim: None,
        }
    }

    pub(crate) fn with_claim(mut self, claim: &'a lettuce_jobs::ClaimRef) -> Self {
        self.claim = Some(claim);
        self
    }

    /// Stops the run with `token` when its runner cancels the job.
    #[must_use]
    pub const fn with_cancellation(
        mut self,
        token: &'a lettuce_jobs::handle::CancellationToken,
    ) -> Self {
        self.cancellation = Some(token);
        self
    }

    /// Hands each finished run's text to `recorder` before the job settles.
    #[must_use]
    pub const fn with_result_recorder(mut self, recorder: &'a dyn ResultRecorder) -> Self {
        self.recorder = Some(recorder);
        self
    }

    /// Registers each run's cancellation token in `runtime`, so a stop
    /// request for the run's job id reaches it.
    #[must_use]
    pub const fn with_inference_runtime(
        mut self,
        runtime: &'a lettuce_inference::InferenceRuntime,
    ) -> Self {
        self.cancellations = Some(runtime);
        self
    }
}

struct PreparedReply {
    request: InferenceRequest,
    user_name: String,
}

struct Speakers {
    character_name: String,
    character_description: String,
    persona_name: String,
    persona_description: String,
}

struct Cast {
    speakers: Speakers,
    swap_places: bool,
    members: Vec<(
        lettuce_types::ConversationParticipantId,
        lettuce_characters::CharacterProfile,
    )>,
    group: bool,
}

struct DialogueLine {
    role: MessageRole,
    author: Option<lettuce_types::ConversationParticipantId>,
    text: String,
}

/// The character's definition, else its description.
fn character_description(profile: &lettuce_characters::CharacterProfile) -> &str {
    profile
        .definition
        .as_deref()
        .or(profile.description.as_deref())
        .unwrap_or_default()
}

impl<R, I> ReplyHelperCoordinator<'_, R, I>
where
    R: ReplyHelperSources + ?Sized,
    I: InferencePort + ?Sized,
{
    /// Queues the request as a job, or returns the one an earlier admission
    /// of it created.
    pub fn admit(&self, request: &ReplyHelperRequest) -> Result<JobSnapshot, ReplyHelperError> {
        crate::jobs::one_shot_job::admit_one_shot(
            self.repository,
            crate::jobs::one_shot_job::OneShotJob {
                name: "reply-helper",
                stage: HELP_ME_REPLY_STAGE,
                subject_kind: SubjectKind::Conversation,
                subject: &request.conversation_id.to_string(),
                request_id: request.request_id,
            },
        )
        .map_err(ReplyHelperError::Jobs)
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn generate(
        &self,
        request: &ReplyHelperRequest,
        worker_id: WorkerId,
        now: TimestampMillis,
        lease_for: Duration,
        allowed: &ResourceAvailability,
    ) -> Result<ReplyHelperReply, ReplyHelperError> {
        let stored =
            GlobalSettingsStore::load(self.repository).map_err(ReplyHelperError::Settings)?;
        if !stored.settings.help_me_reply.enabled {
            return Err(ReplyHelperError::Disabled);
        }
        let stored = &stored;
        let (text, job) = crate::jobs::one_shot_job::run_one_shot_job(
            self.repository,
            crate::jobs::one_shot_job::OneShotJob {
                name: "reply-helper",
                stage: HELP_ME_REPLY_STAGE,
                subject_kind: SubjectKind::Conversation,
                subject: &request.conversation_id.to_string(),
                request_id: request.request_id,
            },
            crate::jobs::one_shot_job::OneShotLease {
                claim: self.claim,
                worker_id,
                now,
                lease_for,
                allowed,
                cancellations: self.cancellations,
                cancellation: self.cancellation,
            },
            |handle| async move {
                let text = self.run(stored, request, &handle, now).await?;
                if let Some(recorder) = self.recorder
                    && !recorder.record(handle.id(), &text)
                {
                    return Err(ReplyHelperError::ResultStorage {
                        reason: "the result recorder rejected the text".to_owned(),
                    });
                }
                Ok(text)
            },
        )
        .await?;
        Ok(ReplyHelperReply { text, job })
    }

    async fn run(
        &self,
        stored: &lettuce_settings::StoredGlobalSettings,
        request: &ReplyHelperRequest,
        handle: &JobHandle,
        now: TimestampMillis,
    ) -> Result<String, ReplyHelperError> {
        let prepared = self.prepare(stored, request, handle)?;
        if handle.cancellation_token().is_cancelled() {
            return Err(ReplyHelperError::Cancelled);
        }
        let outcome = match run_job_inference(
            self.repository,
            self.inference,
            handle.id(),
            prepared.request,
            now,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(JobInferenceError::Provider(PortError::Cancelled)) => {
                return Err(ReplyHelperError::Cancelled);
            }
            Err(JobInferenceError::Provider(error)) => {
                return Err(ReplyHelperError::Inference(error));
            }
            Err(JobInferenceError::Evidence { reason }) => {
                return Err(ReplyHelperError::Evidence { reason });
            }
        };
        let text = generated_text(&outcome);
        cleanup_outcome_replays(self.repository, &outcome).map_err(|error| {
            ReplyHelperError::ReplayCleanup {
                reason: error.to_string(),
            }
        })?;
        let text = text.ok_or(ReplyHelperError::EmptyResponse)?;
        Ok(clean_reply(&text, &prepared.user_name))
    }

    fn prepare(
        &self,
        stored: &lettuce_settings::StoredGlobalSettings,
        request: &ReplyHelperRequest,
        handle: &JobHandle,
    ) -> Result<PreparedReply, ReplyHelperError> {
        let settings = &stored.settings.help_me_reply;
        let aggregate = ConversationReader::get(self.repository, request.conversation_id)
            .map_err(ReplyHelperError::Conversation)?;
        let text =
            RuntimeText::load(self.repository, BuiltInPromptId::ChatRuntime).map_err(|error| {
                ReplyHelperError::MissingPrompt {
                    reason: error.to_string(),
                }
            })?;
        let persona = effective_persona(&aggregate.conversation)
            .map(|persona| PersonaRepository::get(self.repository, persona.source_id))
            .transpose()
            .map_err(ReplyHelperError::Character)?
            .flatten();
        let persona = persona
            .as_ref()
            .map(|persona| (persona.title.as_str(), persona.description.as_str()));
        let cast = match &aggregate.conversation.kind {
            ConversationKind::Direct(details) => {
                let character =
                    CharacterRepository::get(self.repository, details.character.source_id)
                        .map_err(ReplyHelperError::Character)?
                        .ok_or(ReplyHelperError::NoCharacters)?
                        .character;
                Cast {
                    speakers: speakers(
                        &character.profile.name,
                        character_description(&character.profile),
                        persona,
                        request.swap_places,
                    ),
                    swap_places: request.swap_places,
                    members: Vec::new(),
                    group: false,
                }
            }
            ConversationKind::Group(_) => {
                let mut members = Vec::new();
                for participant in &aggregate.conversation.participants {
                    let ParticipantSource::Character(character_id) = participant.source else {
                        continue;
                    };
                    if !participant.enabled {
                        continue;
                    }
                    if let Some(details) = CharacterRepository::get(self.repository, character_id)
                        .map_err(ReplyHelperError::Character)?
                    {
                        members.push((participant.id, details.character.profile));
                    }
                }
                if members.is_empty() {
                    return Err(ReplyHelperError::NoCharacters);
                }
                let character_list = members
                    .iter()
                    .map(|(_, profile)| {
                        let description = character_description(profile);
                        if description.is_empty() {
                            profile.name.clone()
                        } else {
                            format!("{} ({description})", profile.name)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let group_description = text
                    .render_with("runtime_group_reply_helper_character_description", [])
                    .map_err(|error| ReplyHelperError::MissingPrompt {
                        reason: error.to_string(),
                    })?;
                Cast {
                    speakers: speakers(&character_list, &group_description, persona, false),
                    swap_places: false,
                    members,
                    group: true,
                }
            }
        };
        let history = self.recent_dialogue(&aggregate.conversation, settings.history_count())?;
        if history.is_empty() {
            return Err(ReplyHelperError::NoHistory);
        }
        let speakers = &cast.speakers;
        let model_id = settings
            .model_profile_id
            .or(stored.default_model_profile_id)
            .ok_or(ReplyHelperError::MissingModel)?;
        let model = ModelProfileRepository::get(self.repository, model_id)
            .map_err(|error| ReplyHelperError::ModelUnavailable {
                reason: error.to_string(),
            })?
            .ok_or(ReplyHelperError::MissingModel)?;
        let account = ProviderAccountRepository::get(self.repository, model.provider_account_id)
            .map_err(|error| ReplyHelperError::ModelUnavailable {
                reason: error.to_string(),
            })?
            .ok_or(ReplyHelperError::MissingModel)?;
        let streaming = settings.streaming;
        let chat_profile = lettuce_models::resolve_chat_profile(
            &ExpectedModelIdentity {
                model_profile_id: model.id,
                model_revision: model.revision,
                provider_account_id: account.id,
                provider_account_revision: account.revision,
                external_model_id: model.external_model_id.clone(),
                display_name: model.display_name.clone(),
                provider_protocol: account.protocol,
                model_kind: model.kind,
            },
            &model,
            &account,
            &help_me_reply_parameters(
                &model.config.feature_parameters.help_me_reply,
                cast.group,
                account.protocol,
                &lettuce_models::GlobalModelSettingsRepository::global_model_settings(
                    self.repository,
                )
                .map_err(|error| ReplyHelperError::ModelUnavailable {
                    reason: error.to_string(),
                })?
                .0,
            ),
            &ChatRequirements::default(),
        )
        .map_err(ReplyHelperError::InvalidModel)?;
        let streaming = streaming
            && chat_profile.streaming_enabled
            && model.config.capabilities.streaming != lettuce_models::CapabilityStatus::Unsupported;
        let (override_id, built_in) = match settings.style {
            HelpMeReplyStyle::Roleplay => {
                (settings.roleplay_prompt_id, BuiltInPromptId::ReplyHelper)
            }
            HelpMeReplyStyle::Conversational => (
                settings.conversational_prompt_id,
                BuiltInPromptId::ReplyHelperConversational,
            ),
        };
        let document = match override_id
            .map(|id| PromptRepository::get(self.repository, id))
            .transpose()
            .map_err(|error| ReplyHelperError::MissingPrompt {
                reason: error.to_string(),
            })?
            .flatten()
            .filter(|document| {
                document.status == LifecycleStatus::Active && document.purpose == built_in.purpose()
            }) {
            Some(document) => document,
            None => crate::generation::built_in_prompts::active_built_in_prompt(
                self.repository,
                built_in,
            )
            .map_err(|error| ReplyHelperError::MissingPrompt {
                reason: error.to_string(),
            })?
            .ok_or(ReplyHelperError::MissingPrompt {
                reason: "the built-in reply helper prompt is not stored".to_owned(),
            })?,
        };
        let mut messages = render_entries(&document, speakers, request.current_draft.as_deref())?;
        messages.push(ProviderNeutralMessage {
            role: MessageRole::User,
            parts: vec![ProviderContextPart::Text {
                text: reply_input(&text, &history, &cast)?,
            }],
        });
        let context = ProviderNeutralContext {
            messages,
            attributions: Default::default(),
            budget: Default::default(),
        };
        let request = InferenceRequest {
            turn_id: GenerationTurnId::from_uuid(request.request_id.as_uuid()),
            attempt_id: GenerationAttemptId::from_uuid(uuid::Uuid::new_v5(
                &handle.id().as_uuid(),
                b"reply-helper",
            )),
            operation: GenerationOperation::Send,
            profile: ResolvedInferenceProfile {
                chat_profile,
                tool_policy: ToolPolicy::Disabled,
                output_policy: OutputPolicy::Plain,
                safety_policy: SafetyContext::Standard,
                correlation_id: None,
            },
            context,
            cancellation: Some(handle.id()),
            stream_sink: streaming.then_some(request.request_id),
            media_grants: Vec::new(),
            tools: None,
            prompt_cache_key: None,
        };
        request
            .validate()
            .map_err(|error| ReplyHelperError::InvalidPrompt {
                reason: error.to_string(),
            })?;
        Ok(PreparedReply {
            request,
            user_name: cast.speakers.persona_name,
        })
    }

    /// The last `limit` visible messages of every role on the active branch,
    /// oldest first, with their current text.
    fn recent_dialogue(
        &self,
        conversation: &lettuce_conversations::Conversation,
        limit: usize,
    ) -> Result<Vec<DialogueLine>, ReplyHelperError> {
        let mut recent = Vec::new();
        let mut cursor = None;
        loop {
            let page = self
                .repository
                .timeline_page(
                    conversation.id,
                    conversation.active_branch_id,
                    &PageRequest {
                        cursor,
                        limit: PageLimit::new(200),
                    },
                )
                .map_err(ReplyHelperError::Conversation)?;
            for item in &page.items {
                if recent.len() >= limit {
                    break;
                }
                if item.message.visibility != MessageVisibility::Visible {
                    continue;
                }
                let parts = item
                    .active_candidate
                    .as_ref()
                    .map(|candidate| candidate.parts.as_slice())
                    .or_else(|| {
                        item.active_revision
                            .as_ref()
                            .map(|revision| revision.parts.as_slice())
                    })
                    .unwrap_or_default();
                recent.push(DialogueLine {
                    role: item.message.role,
                    author: item.message.author_participant_id,
                    text: message_text(parts),
                });
            }
            if recent.len() >= limit {
                break;
            }
            let Some(next) = page.next_cursor else {
                break;
            };
            cursor = Some(next);
        }
        recent.reverse();
        Ok(recent)
    }
}

/// With `swap_places` and a persona, the character speaks as the persona and
/// the persona as the character; without a persona the names stay ("user"
/// with no description).
fn speakers(
    character_name: &str,
    character_description: &str,
    persona: Option<(&str, &str)>,
    swap_places: bool,
) -> Speakers {
    let (persona_name, persona_description) = persona.unwrap_or(("user", ""));
    if swap_places && persona.is_some() {
        Speakers {
            character_name: persona_name.to_owned(),
            character_description: persona_description.to_owned(),
            persona_name: character_name.to_owned(),
            persona_description: character_description.to_owned(),
        }
    } else {
        Speakers {
            character_name: character_name.to_owned(),
            character_description: character_description.to_owned(),
            persona_name: persona_name.to_owned(),
            persona_description: persona_description.to_owned(),
        }
    }
}

fn render_entries(
    document: &PromptDocument,
    speakers: &Speakers,
    current_draft: Option<&str>,
) -> Result<Vec<ProviderNeutralMessage>, ReplyHelperError> {
    let mut values = PromptRenderValues {
        character_name: speakers.character_name.clone(),
        character_description: speakers.character_description.clone(),
        persona_name: speakers.persona_name.clone(),
        persona_description: speakers.persona_description.clone(),
        user_name: speakers.persona_name.clone(),
        user_description: speakers.persona_description.clone(),
        ai_name: speakers.character_name.clone(),
        ai_description: speakers.character_description.clone(),
        ..Default::default()
    };
    values.purpose_values.insert(
        Variable::CurrentDraft,
        current_draft
            .filter(|draft| !draft.trim().is_empty())
            .unwrap_or_default()
            .to_owned(),
    );
    let rendered = render_prompt(
        document,
        &PromptRenderContext {
            conditions: PromptConditionContext {
                chat_mode: PromptEntryChatMode::Direct,
                ..Default::default()
            },
            values,
        },
    )
    .map_err(|error| ReplyHelperError::InvalidPrompt {
        reason: error.to_string(),
    })?;
    Ok(rendered
        .relative
        .into_iter()
        .chain(rendered.in_chat)
        .filter(|message| !message.content.trim().is_empty())
        .map(|message| ProviderNeutralMessage {
            role: match message.role {
                PromptEntryRole::System => MessageRole::System,
                PromptEntryRole::User => MessageRole::User,
                PromptEntryRole::Assistant => MessageRole::Assistant,
            },
            parts: vec![ProviderContextPart::Text {
                text: message.content,
            }],
        })
        .collect())
}

/// The runtime user entry: every recent message as "{name}: {text}" (roles
/// swapped with the speakers when `swap_places`; group replies name each
/// message's character, "Character" when it is unknown), then the request to
/// draft the persona's next line.
fn reply_input(
    text: &RuntimeText,
    history: &[DialogueLine],
    cast: &Cast,
) -> Result<String, ReplyHelperError> {
    let speakers = &cast.speakers;
    let unknown = if cast.group {
        text.render_with("runtime_group_reply_helper_unknown_speaker", [])
            .map_err(|error| ReplyHelperError::MissingPrompt {
                reason: error.to_string(),
            })?
    } else {
        String::new()
    };
    let line = |name: &str, content: &str| {
        text.render_with(
            "runtime_reply_helper_line",
            [
                (Variable::SpeakerName, name.to_owned()),
                (Variable::MessageText, content.to_owned()),
            ],
        )
    };
    let lines = history
        .iter()
        .map(|entry| {
            let user_spoke = (entry.role == MessageRole::User) != cast.swap_places;
            let name = if user_spoke {
                speakers.persona_name.as_str()
            } else if cast.group {
                cast.members
                    .iter()
                    .find(|(participant, _)| Some(*participant) == entry.author)
                    .map_or(unknown.as_str(), |(_, profile)| profile.name.as_str())
            } else {
                speakers.character_name.as_str()
            };
            line(name, &entry.text)
        })
        .collect::<Result<Vec<_>, RuntimeTextError>>()
        .map_err(|error| ReplyHelperError::MissingPrompt {
            reason: error.to_string(),
        })?
        .join("\n\n");
    text.render_with(
        if cast.group {
            "runtime_group_reply_helper_input"
        } else {
            "runtime_reply_helper_input"
        },
        [
            (Variable::SelectedMessages, lines),
            (Variable::SpeakerName, speakers.persona_name.clone()),
        ],
    )
    .map_err(|error| ReplyHelperError::MissingPrompt {
        reason: error.to_string(),
    })
}

fn message_text(parts: &[MessagePart]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            MessagePart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn generated_text(outcome: &InferenceOutcome) -> Option<String> {
    let text = outcome
        .candidates
        .first()
        .map(|candidate| message_text(&candidate.parts))
        .unwrap_or_default();
    (!text.trim().is_empty()).then_some(text)
}

/// Cleans the completion by trimming, dropping surrounding quotes, stripping
/// a leading "{user}:" and trimming again.
fn clean_reply(text: &str, user_name: &str) -> String {
    text.trim()
        .trim_matches('"')
        .trim_start_matches(&format!("{user_name}:"))
        .trim()
        .to_owned()
}

fn job_error(error: &ReplyHelperError) -> JobError {
    let (code, retryable, message) = match error {
        ReplyHelperError::Inference(PortError::Unavailable)
        | ReplyHelperError::Evidence { .. }
        | ReplyHelperError::ReplayCleanup { .. }
        | ReplyHelperError::NotClaimed
        | ReplyHelperError::AlreadySettled => (
            JobErrorCode::ResourceUnavailable,
            true,
            "reply-helper-unavailable",
        ),
        ReplyHelperError::Inference(PortError::Provider(failure))
            if failure.kind == ProviderFailureKind::Unavailable =>
        {
            (
                JobErrorCode::ResourceUnavailable,
                true,
                "reply-helper-unavailable",
            )
        }
        ReplyHelperError::EmptyResponse => (
            JobErrorCode::WorkerFailed,
            false,
            crate::jobs::failure_labels::HELP_ME_REPLY_NO_REPLY,
        ),
        ReplyHelperError::Inference(_) => (
            JobErrorCode::WorkerFailed,
            false,
            "reply-helper-inference-failed",
        ),
        ReplyHelperError::ResultStorage { .. } => (
            JobErrorCode::StorageFailure,
            true,
            crate::jobs::failure_labels::RESULT_STORAGE_FAILED,
        ),
        ReplyHelperError::Jobs(_)
        | ReplyHelperError::Settings(_)
        | ReplyHelperError::Conversation(_)
        | ReplyHelperError::Character(_) => (
            JobErrorCode::StorageFailure,
            true,
            "reply-helper-storage-failed",
        ),
        ReplyHelperError::Disabled => (
            JobErrorCode::InvalidInput,
            false,
            crate::jobs::failure_labels::HELP_ME_REPLY_DISABLED,
        ),
        ReplyHelperError::NoHistory => (
            JobErrorCode::InvalidInput,
            false,
            crate::jobs::failure_labels::HELP_ME_REPLY_NO_HISTORY,
        ),
        ReplyHelperError::MissingModel | ReplyHelperError::ModelUnavailable { .. } => (
            JobErrorCode::InvalidInput,
            false,
            crate::jobs::failure_labels::HELP_ME_REPLY_NO_MODEL,
        ),
        ReplyHelperError::NoCharacters
        | ReplyHelperError::InvalidModel(_)
        | ReplyHelperError::MissingPrompt { .. }
        | ReplyHelperError::InvalidPrompt { .. }
        | ReplyHelperError::Cancelled => (
            JobErrorCode::InvalidInput,
            false,
            "reply-helper-invalid-input",
        ),
    };
    JobError::new(code, retryable, message).expect("constant job error is valid")
}

#[cfg(test)]
mod tests {
    use lettuce_models::{ParameterOverride, ProviderProtocol};

    use super::{clean_reply, help_me_reply_parameters, speakers};

    #[test]
    fn the_slot_controls_output_tokens_and_inherits_when_unset() {
        let input = help_me_reply_parameters(
            &Default::default(),
            false,
            ProviderProtocol::OpenAiCompatible,
            &Default::default(),
        );
        assert_eq!(input.operation.temperature, ParameterOverride::Set(0.8));
        assert_eq!(input.operation.top_p, ParameterOverride::Set(1.0));
        assert_eq!(
            input.operation.max_output_tokens,
            ParameterOverride::Inherit
        );
        let mut slot = lettuce_models::FeatureGenerationParameters::default();
        slot.parameters.temperature = ParameterOverride::Set(0.35);
        slot.parameters.max_output_tokens = ParameterOverride::Set(64);
        slot.parameters.top_k = ParameterOverride::Set(30);
        let direct = help_me_reply_parameters(
            &slot,
            false,
            ProviderProtocol::OpenAiCompatible,
            &Default::default(),
        );
        assert_eq!(direct.operation.temperature, ParameterOverride::Set(0.35));
        assert_eq!(
            direct.operation.max_output_tokens,
            ParameterOverride::Set(64)
        );
        assert_eq!(direct.operation.top_k, ParameterOverride::Set(30));
        let group = help_me_reply_parameters(
            &slot,
            true,
            ProviderProtocol::OpenAiCompatible,
            &Default::default(),
        );
        assert_eq!(group.operation.top_k, ParameterOverride::Clear);
        assert_eq!(group.operation.prompt_caching, ParameterOverride::Clear);
        assert_eq!(
            group.operation.max_output_tokens,
            ParameterOverride::Set(64)
        );
        for group in [false, true] {
            for value in [ParameterOverride::Inherit, ParameterOverride::Clear] {
                slot.parameters.max_output_tokens = value.clone();
                let input = help_me_reply_parameters(
                    &slot,
                    group,
                    ProviderProtocol::OpenAiCompatible,
                    &Default::default(),
                );
                assert_eq!(input.operation.max_output_tokens, value);
            }
        }
    }

    #[test]
    fn replies_are_cleaned_like_legacy() {
        assert_eq!(clean_reply("  \"Mira: Let's go.\"  ", "Mira"), "Let's go.");
        assert_eq!(clean_reply("user: fine", "user"), "fine");
        assert_eq!(clean_reply("Nobody: stays", "Mira"), "Nobody: stays");
    }

    #[test]
    fn swapping_places_exchanges_the_speakers_only_with_a_persona() {
        let swapped = speakers("Ada", "An engineer", Some(("Mira", "A sailor")), true);
        assert_eq!(swapped.character_name, "Mira");
        assert_eq!(swapped.character_description, "A sailor");
        assert_eq!(swapped.persona_name, "Ada");
        assert_eq!(swapped.persona_description, "An engineer");
        let plain = speakers("Ada", "An engineer", None, true);
        assert_eq!(plain.character_name, "Ada");
        assert_eq!(plain.persona_name, "user");
        assert_eq!(plain.persona_description, "");
    }
}
