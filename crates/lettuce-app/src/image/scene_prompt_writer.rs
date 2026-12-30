//! Scene image prompts for a chat message: a writer model turns the messages
//! around the chosen one into one image prompt. It sees the cast's and the
//! chat background's images when the scene image model is remote, and the
//! cast's LoRA keywords when it runs locally.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use lettuce_characters::{CharacterRepository, GroupRepository, PersonaRepository};
use lettuce_context::{
    PromptConditionContext, PromptDocument, PromptEntryChatMode, PromptEntryImageSlot,
    PromptEntryPosition, PromptEntryRole, PromptRenderContext, PromptRenderValues,
    PromptRepository, PromptVariable as Variable, SceneImageProtocolKind,
};
use lettuce_conversations::{
    ConversationReader, ConversationRepositoryError, GenerationOperation, InferenceOutcome,
    InferencePort, InferenceRequest, MediaAssetRole, MessagePart, MessageRenderSource, MessageRole,
    OutputPolicy, PortError, ProviderContextPart, ProviderFailureKind, ProviderNeutralContext,
    ProviderNeutralMessage, ProviderReplayArtifactPort, ResolvedInferenceProfile, SafetyContext,
    TimelineItem, ToolPolicy,
};
use lettuce_image_generation::ImageMedia;
use lettuce_image_generation::sd_runtime::lora_library::LoraLibraryRepository;
use lettuce_jobs::{
    JobError, JobErrorCode, JobSnapshot, JobStore, ResourceAvailability, StoreError, SubjectKind,
    WorkerId, handle::JobHandle,
};
use lettuce_models::{
    CapabilityStatus, ChatRequirements, ExpectedModelIdentity, ModelCatalog, ReasoningMode,
};
use lettuce_settings::{GlobalSettings, GlobalSettingsStore};
use lettuce_types::{
    AssetId, ConversationId, GenerationAttemptId, GenerationTurnId, MessageId, PageLimit,
    PageRequest, RequestId, TimestampMillis,
};
use lettuce_usage::JobUsageLedger;

use crate::generation::feature_prompt_entries::{
    FeatureEntry, condense, message_role, render_feature_entries, strip_tokens,
};
use crate::generation::runtime_text::RuntimeText;
use crate::image::scene_cast::{SceneCast, SceneCastError, SceneCastSelection};
use crate::image::scene_image::{ReferenceSource, SceneReferences, SceneSubject};
use crate::jobs::job_inference_usage::{JobInferenceError, run_job_inference};
use crate::{BuiltInPromptId, ImageFeature, ImageFeatureModelError, cleanup_outcome_replays};

const STAGE: &str = "scene-prompt";
const SESSION_WINDOW: usize = 120;
const CHARACTER_TOKEN: &str = "{{image[character]}}";
const PERSONA_TOKEN: &str = "{{image[persona]}}";
const BACKGROUND_TOKEN: &str = "{{image[chatBackground]}}";
const BACKGROUND_ALIAS_TOKEN: &str = "{{image[chat_background]}}";
const CAST_TOKEN: &str = "{{image[cast]}}";
pub(crate) const SCENE_TOKENS: [&str; 5] = [
    CAST_TOKEN,
    CHARACTER_TOKEN,
    PERSONA_TOKEN,
    BACKGROUND_TOKEN,
    BACKGROUND_ALIAS_TOKEN,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenePromptRequest {
    pub conversation_id: ConversationId,
    pub message_id: MessageId,
    pub request_id: RequestId,
    pub recent_context: Option<String>,
    /// The cast the user picked; `None` uses the message's own.
    pub cast: Option<SceneCastSelection>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenePromptReply {
    pub text: String,
    pub job: JobSnapshot,
}

#[derive(Debug, thiserror::Error)]
pub enum ScenePromptError {
    #[error(transparent)]
    Model(#[from] ImageFeatureModelError),
    #[error("Session not found")]
    ConversationNotFound,
    #[error("Character not found")]
    CharacterNotFound,
    #[error("the cast names a character that is not in the conversation")]
    ForeignCastMember,
    #[error("the scene has nobody to depict")]
    EmptyCast,
    #[error("Message not found in loaded session window")]
    MessageNotFound,
    #[error("No conversation context available for scene prompt generation")]
    NoContext,
    #[error("Scene generation prompt template rendered no usable entries")]
    NoEntries,
    #[error("Scene prompt writer model is invalid: {0}")]
    InvalidModel(lettuce_models::ChatProfileResolutionError),
    #[error("Scene prompt writer prompt is unavailable: {reason}")]
    MissingPrompt { reason: String },
    #[error("Scene prompt writer prompt could not be rendered: {reason}")]
    InvalidPrompt { reason: String },
    #[error("scene prompt storage failed: {reason}")]
    Storage { reason: String },
    #[error("scene prompt job storage failed: {0}")]
    Jobs(#[from] StoreError),
    #[error("scene prompt request was already settled")]
    AlreadySettled,
    #[error("scene prompt job could not be claimed")]
    NotClaimed,
    #[error("scene prompt inference failed: {0}")]
    Inference(PortError),
    #[error("scene prompt usage evidence could not be recorded: {reason}")]
    Evidence { reason: String },
    #[error("Failed to extract text from response")]
    NoText,
    #[error("Scene prompt generation returned an empty result")]
    Empty,
    #[error("scene prompt request was cancelled")]
    Cancelled,
    #[error("scene prompt replay cleanup failed: {reason}")]
    ReplayCleanup { reason: String },
    #[error("scene prompt result could not be stored: {reason}")]
    ResultStorage { reason: String },
}

impl From<SceneCastError> for ScenePromptError {
    fn from(error: SceneCastError) -> Self {
        match error {
            SceneCastError::CharacterNotFound => Self::CharacterNotFound,
            SceneCastError::ForeignCharacter => Self::ForeignCastMember,
            SceneCastError::Empty => Self::EmptyCast,
            SceneCastError::MessageNotFound => Self::MessageNotFound,
            SceneCastError::Storage { reason } => Self::Storage { reason },
        }
    }
}

impl From<crate::jobs::one_shot_job::OneShotJobError> for ScenePromptError {
    fn from(error: crate::jobs::one_shot_job::OneShotJobError) -> Self {
        match error {
            crate::jobs::one_shot_job::OneShotJobError::Jobs(error) => Self::Jobs(error),
            crate::jobs::one_shot_job::OneShotJobError::AlreadySettled => Self::AlreadySettled,
            crate::jobs::one_shot_job::OneShotJobError::NotClaimed => Self::NotClaimed,
        }
    }
}

impl crate::jobs::one_shot_job::OneShotFailure for ScenePromptError {
    fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    fn job_error(&self) -> JobError {
        let (code, retryable, message) = match self {
            Self::Inference(PortError::Unavailable)
            | Self::Evidence { .. }
            | Self::ReplayCleanup { .. }
            | Self::NotClaimed
            | Self::AlreadySettled => (
                JobErrorCode::ResourceUnavailable,
                true,
                "scene-prompt-unavailable",
            ),
            Self::Inference(PortError::Provider(failure))
                if failure.kind == ProviderFailureKind::Unavailable =>
            {
                (
                    JobErrorCode::ResourceUnavailable,
                    true,
                    "scene-prompt-unavailable",
                )
            }
            Self::NoText | Self::Empty => (
                JobErrorCode::WorkerFailed,
                false,
                crate::jobs::failure_labels::SCENE_PROMPT_NO_REPLY,
            ),
            Self::Inference(_) => (
                JobErrorCode::WorkerFailed,
                false,
                "scene-prompt-inference-failed",
            ),
            Self::ResultStorage { .. } => (
                JobErrorCode::StorageFailure,
                true,
                crate::jobs::failure_labels::RESULT_STORAGE_FAILED,
            ),
            Self::Jobs(_)
            | Self::Storage { .. }
            | Self::Model(ImageFeatureModelError::Storage { .. }) => (
                JobErrorCode::StorageFailure,
                true,
                "scene-prompt-storage-failed",
            ),
            Self::Model(ImageFeatureModelError::SceneDisabled) => (
                JobErrorCode::InvalidInput,
                false,
                crate::jobs::failure_labels::SCENE_PROMPT_DISABLED,
            ),
            Self::Model(
                ImageFeatureModelError::NoImageModel
                | ImageFeatureModelError::SceneModelUnsupported
                | ImageFeatureModelError::SceneWriter(_)
                | ImageFeatureModelError::NoModel
                | ImageFeatureModelError::ModelNotFound,
            ) => (
                JobErrorCode::InvalidInput,
                false,
                crate::jobs::failure_labels::SCENE_PROMPT_NO_MODEL,
            ),
            Self::Model(_)
            | Self::ConversationNotFound
            | Self::CharacterNotFound
            | Self::ForeignCastMember
            | Self::EmptyCast
            | Self::MessageNotFound
            | Self::NoContext
            | Self::NoEntries
            | Self::InvalidModel(_)
            | Self::MissingPrompt { .. }
            | Self::InvalidPrompt { .. }
            | Self::Cancelled => (
                JobErrorCode::InvalidInput,
                false,
                "scene-prompt-invalid-input",
            ),
        };
        JobError::new(code, retryable, message).expect("constant job error is valid")
    }
}

/// Every port the scene prompt writer reads; the composition root's database
/// is one.
pub trait ScenePromptSources:
    GlobalSettingsStore
    + ConversationReader
    + CharacterRepository
    + PersonaRepository
    + GroupRepository
    + ModelCatalog
    + lettuce_models::GlobalModelSettingsRepository
    + PromptRepository
    + LoraLibraryRepository
    + JobStore
    + JobUsageLedger
    + ProviderReplayArtifactPort
{
}

impl<T> ScenePromptSources for T where
    T: GlobalSettingsStore
        + ConversationReader
        + CharacterRepository
        + PersonaRepository
        + GroupRepository
        + ModelCatalog
        + lettuce_models::GlobalModelSettingsRepository
        + PromptRepository
        + LoraLibraryRepository
        + JobStore
        + JobUsageLedger
        + ProviderReplayArtifactPort
{
}

#[derive(Debug)]
pub struct ScenePromptWriter<'a, R: ?Sized, D: ?Sized, I: ?Sized> {
    repository: &'a R,
    media: &'a D,
    inference: &'a I,
    cancellations: Option<&'a lettuce_inference::InferenceRuntime>,
    cancellation: Option<&'a lettuce_jobs::handle::CancellationToken>,
    claim: Option<&'a lettuce_jobs::ClaimRef>,
    recorder: Option<&'a dyn crate::ResultRecorder>,
}

impl<'a, R: ?Sized, D: ?Sized, I: ?Sized> ScenePromptWriter<'a, R, D, I> {
    #[must_use]
    pub const fn new(repository: &'a R, media: &'a D, inference: &'a I) -> Self {
        Self {
            repository,
            media,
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
    pub const fn with_result_recorder(mut self, recorder: &'a dyn crate::ResultRecorder) -> Self {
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

impl<R, D, I> ScenePromptWriter<'_, R, D, I>
where
    R: ScenePromptSources + ?Sized,
    D: ImageMedia + ?Sized,
    I: InferencePort + ?Sized,
{
    pub(crate) fn capture_recent(
        &self,
        conversation_id: ConversationId,
        message_id: MessageId,
    ) -> Result<String, ScenePromptError> {
        let aggregate =
            ConversationReader::get(self.repository, conversation_id).map_err(|error| {
                ScenePromptError::Storage {
                    reason: error.to_string(),
                }
            })?;
        let window = self.session_window(&aggregate.conversation)?;
        let text =
            RuntimeText::load(self.repository, BuiltInPromptId::ChatRuntime).map_err(|error| {
                ScenePromptError::MissingPrompt {
                    reason: error.to_string(),
                }
            })?;
        let names = SpeakerNames::of(self.repository, &aggregate.conversation);
        recent_messages(&text, &window, message_id, &names)
    }

    /// Queues the request as a job, or returns the one an earlier admission
    /// of it created.
    pub fn admit(
        &self,
        request: &ScenePromptRequest,
    ) -> Result<lettuce_jobs::JobSnapshot, ScenePromptError> {
        crate::jobs::one_shot_job::admit_one_shot(
            self.repository,
            crate::jobs::one_shot_job::OneShotJob {
                name: "scene-prompt",
                stage: STAGE,
                subject_kind: SubjectKind::Conversation,
                subject: &request.conversation_id.to_string(),
                request_id: request.request_id,
            },
        )
        .map_err(ScenePromptError::Jobs)
    }

    #[tracing::instrument(level = "debug", skip_all, err(level = "debug"))]
    pub async fn generate(
        &self,
        request: &ScenePromptRequest,
        worker_id: WorkerId,
        now: TimestampMillis,
        lease_for: Duration,
        allowed: &ResourceAvailability,
    ) -> Result<ScenePromptReply, ScenePromptError> {
        let settings = GlobalSettingsStore::load(self.repository)
            .map_err(|error| ScenePromptError::Storage {
                reason: error.to_string(),
            })?
            .settings;
        if !settings.image_generation.scene_enabled {
            return Err(ImageFeatureModelError::SceneDisabled.into());
        }
        let settings = &settings;
        let (text, job) = crate::jobs::one_shot_job::run_one_shot_job(
            self.repository,
            crate::jobs::one_shot_job::OneShotJob {
                name: "scene-prompt",
                stage: STAGE,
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
                let text = self.run(settings, request, &handle, now).await?;
                if let Some(recorder) = self.recorder
                    && !recorder.record(handle.id(), &text)
                {
                    return Err(ScenePromptError::ResultStorage {
                        reason: "the result recorder rejected the text".to_owned(),
                    });
                }
                Ok(text)
            },
        )
        .await?;
        Ok(ScenePromptReply { text, job })
    }

    async fn run(
        &self,
        settings: &GlobalSettings,
        request: &ScenePromptRequest,
        handle: &JobHandle,
        now: TimestampMillis,
    ) -> Result<String, ScenePromptError> {
        let inference_request = self.prepare(settings, request, handle)?;
        if handle.cancellation_token().is_cancelled() {
            return Err(ScenePromptError::Cancelled);
        }
        let outcome = match run_job_inference(
            self.repository,
            self.inference,
            handle.id(),
            inference_request,
            now,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(JobInferenceError::Provider(PortError::Cancelled)) => {
                return Err(ScenePromptError::Cancelled);
            }
            Err(JobInferenceError::Provider(error)) => {
                return Err(ScenePromptError::Inference(error));
            }
            Err(JobInferenceError::Evidence { reason }) => {
                return Err(ScenePromptError::Evidence { reason });
            }
        };
        let text = generated_text(&outcome);
        cleanup_outcome_replays(self.repository, &outcome).map_err(|error| {
            ScenePromptError::ReplayCleanup {
                reason: error.to_string(),
            }
        })?;
        let cleaned = clean_scene_prompt(&text.ok_or(ScenePromptError::NoText)?);
        if cleaned.is_empty() {
            return Err(ScenePromptError::Empty);
        }
        Ok(cleaned)
    }

    fn prepare(
        &self,
        settings: &GlobalSettings,
        request: &ScenePromptRequest,
        handle: &JobHandle,
    ) -> Result<InferenceRequest, ScenePromptError> {
        let aggregate =
            ConversationReader::get(self.repository, request.conversation_id).map_err(|error| {
                match error {
                    ConversationRepositoryError::NotFound => ScenePromptError::ConversationNotFound,
                    error => ScenePromptError::Storage {
                        reason: error.to_string(),
                    },
                }
            })?;
        let conversation = &aggregate.conversation;
        let window = self.session_window(conversation)?;
        let cast = crate::image::scene_cast::scene_cast(
            self.repository,
            conversation,
            request.message_id,
            request.cast.as_ref(),
        )?;
        let image_model =
            crate::image_feature_model(self.repository, settings, ImageFeature::Scene)?;
        let local = image_model.is_local_diffusion();
        let writer = crate::scene_writer_model(self.repository, settings, !local)?;
        let text =
            RuntimeText::load(self.repository, BuiltInPromptId::ChatRuntime).map_err(|error| {
                ScenePromptError::MissingPrompt {
                    reason: error.to_string(),
                }
            })?;
        let recent = match &request.recent_context {
            Some(recent) => recent.clone(),
            None => {
                let names = SpeakerNames::of(self.repository, conversation);
                recent_messages(&text, &window, request.message_id, &names)?
            }
        };
        let references = if local {
            SceneReferences::resolve::<D>(&cast, None)
        } else {
            SceneReferences::resolve(&cast, Some(self.media))
        };
        let loras = cast
            .subjects
            .iter()
            .map(|subject| {
                if !local {
                    return String::new();
                }
                let lora = crate::image::scene_loras::recommendation_lora(
                    self.repository,
                    subject.recommendation.as_ref(),
                );
                match crate::image::scene_loras::subject_binding(lora.as_ref()) {
                    lettuce_conversations::SceneLoraBinding::Keywords(keywords) => keywords,
                    lettuce_conversations::SceneLoraBinding::NoLora => text
                        .render_with(
                            if subject.is_persona() {
                                "scene_lora_secondary_subject"
                            } else {
                                "scene_lora_primary_subject"
                            },
                            [],
                        )
                        .unwrap_or_default(),
                }
            })
            .collect::<Vec<_>>();
        let values = render_values(
            &text,
            WriterInputs {
                cast: &cast,
                references: &references,
                loras: &loras,
                recent: recent.clone(),
                image_model_instructions: image_model
                    .profile
                    .config
                    .stable_diffusion
                    .prompt_writer_instructions
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or_default()
                    .to_owned(),
            },
        )?;
        let selected_speaker = window
            .iter()
            .find(|item| item.message.id == request.message_id)
            .filter(|_| cast.group)
            .and_then(|item| item.message.author_participant_id);
        let effective =
            lettuce_conversations::resolve_effective_settings(conversation, selected_speaker)
                .map_err(|error| ScenePromptError::Storage {
                    reason: error.to_string(),
                })?;
        let primary = cast.primary();
        let primary_character = match primary.map(|subject| subject.kind) {
            Some(crate::image::scene_cast::CastSubjectKind::Character(id)) => {
                CharacterRepository::get(self.repository, id).map_err(|error| {
                    ScenePromptError::Storage {
                        reason: error.to_string(),
                    }
                })?
            }
            _ => None,
        };
        let scene_id = effective
            .scene
            .as_ref()
            .map(|scene| scene.source_id)
            .or(primary_character
                .as_ref()
                .filter(|_| !cast.group)
                .and_then(|character| character.character.defaults.default_scene_id));
        let primary_references = references.primary(&cast);
        let persona_references = references.persona();
        let capabilities = &writer.profile.config.capabilities;
        let conditions = PromptConditionContext {
            chat_mode: if cast.group {
                PromptEntryChatMode::Group
            } else {
                PromptEntryChatMode::Direct
            },
            scene_generation_enabled: true,
            avatar_generation_enabled: settings.image_generation.avatar_enabled,
            is_local_image_generation_model: local,
            is_scene_generation_local_image_model: local,
            scene_image_protocol: Some(if local {
                SceneImageProtocolKind::Local
            } else {
                SceneImageProtocolKind::Remote
            }),
            has_scene: scene_id.is_some(),
            has_scene_direction: scene_id
                .zip(primary_character.as_ref())
                .and_then(|(id, character)| character.scenes.iter().find(|scene| scene.id == id))
                .and_then(|scene| scene.direction.as_deref())
                .is_some_and(|direction| !direction.trim().is_empty()),
            has_persona: cast.persona().is_some(),
            message_count: window.len(),
            participant_count: cast.subjects.len(),
            recent_text: recent,
            does_author_note_exists: effective
                .author_note
                .as_deref()
                .is_some_and(|note| !note.trim().is_empty()),
            has_character_reference_images: primary_references
                .is_some_and(|subject| !subject.references.is_empty()),
            has_chat_background: references.background.is_some(),
            has_persona_reference_images: persona_references
                .is_some_and(|persona| !persona.references.is_empty()),
            has_character_reference_text: primary_references.is_some_and(has_reference_text),
            has_persona_reference_text: persona_references.is_some_and(has_reference_text),
            input_scopes: crate::generation::conversation_generation_input::modality_scopes(
                capabilities.input_modalities,
            ),
            output_scopes: crate::generation::conversation_generation_input::modality_scopes(
                capabilities.output_modalities,
            ),
            provider_id: Some(writer.account.provider_kind.clone()),
            reasoning_enabled: writer.profile.config.chat_parameters.reasoning_mode
                == Some(ReasoningMode::Enabled),
            vision_enabled: capabilities.input_modalities.image == CapabilityStatus::Supported,
            ..Default::default()
        };
        let document = crate::image::prompt_selection::selected_prompt(
            self.repository,
            settings.image_generation.scene_writer_prompt_id,
            BuiltInPromptId::ScenePromptWriter,
        )
        .map_err(|error| ScenePromptError::MissingPrompt {
            reason: error.to_string(),
        })?
        .ok_or(ScenePromptError::MissingPrompt {
            reason: "the scene prompt writer prompt is not stored".to_owned(),
        })?;
        let entries = render_entries(&document, PromptRenderContext { conditions, values })?;
        if entries.is_empty() {
            return Err(ScenePromptError::NoEntries);
        }
        let messages = writer_messages(&entries, &references);
        let mut seen = HashSet::new();
        let media_grants = messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match part {
                ProviderContextPart::MediaAsset { asset_id, .. } if seen.insert(*asset_id) => {
                    Some(*asset_id)
                }
                _ => None,
            })
            .collect();
        let global =
            lettuce_models::GlobalModelSettingsRepository::global_model_settings(self.repository)
                .map_err(|error| ScenePromptError::Storage {
                    reason: error.to_string(),
                })?
                .0;
        let (model, account) = (&writer.profile, &writer.account);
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
            model,
            account,
            &crate::feature_parameter_input(
                &model.config.feature_parameters.scene_writer,
                crate::SCENE_WRITER_DEFAULTS,
                crate::FeatureRequestFields::SamplingAndPromptCache,
                account.protocol,
                &global,
            ),
            &ChatRequirements::default(),
        )
        .map_err(ScenePromptError::InvalidModel)?;
        let inference_request = InferenceRequest {
            turn_id: GenerationTurnId::from_uuid(request.request_id.as_uuid()),
            attempt_id: GenerationAttemptId::from_uuid(uuid::Uuid::new_v5(
                &handle.id().as_uuid(),
                STAGE.as_bytes(),
            )),
            operation: GenerationOperation::Send,
            profile: ResolvedInferenceProfile {
                chat_profile,
                tool_policy: ToolPolicy::Disabled,
                output_policy: OutputPolicy::Plain,
                safety_policy: SafetyContext::Standard,
                correlation_id: None,
            },
            context: ProviderNeutralContext {
                messages,
                attributions: Default::default(),
                budget: Default::default(),
            },
            cancellation: Some(handle.id()),
            stream_sink: None,
            media_grants,
            tools: None,
            prompt_cache_key: None,
        };
        inference_request
            .validate()
            .map_err(|error| ScenePromptError::InvalidPrompt {
                reason: error.to_string(),
            })?;
        Ok(inference_request)
    }

    /// The loaded window: the latest messages of the active branch plus every
    /// older pinned one, oldest first, whatever their visibility.
    fn session_window(
        &self,
        conversation: &lettuce_conversations::Conversation,
    ) -> Result<Vec<TimelineItem>, ScenePromptError> {
        let mut window = Vec::new();
        let mut seen = 0usize;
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
                .map_err(|error| ScenePromptError::Storage {
                    reason: error.to_string(),
                })?;
            for item in page.items {
                if seen < SESSION_WINDOW || item.message.pinned {
                    window.push(item);
                }
                seen += 1;
            }
            let Some(next) = page.next_cursor else {
                break;
            };
            cursor = Some(next);
        }
        window.reverse();
        Ok(window)
    }
}

pub(crate) struct WriterInputs<'a> {
    pub(crate) cast: &'a SceneCast,
    pub(crate) references: &'a SceneReferences,
    /// Each subject's LoRA binding, in cast order; blank for a remote model.
    pub(crate) loras: &'a [String],
    pub(crate) recent: String,
    pub(crate) image_model_instructions: String,
}

/// A subject's description followed by its design notes.
fn subject_description(text: &RuntimeText, description: &str, notes: Option<&str>) -> String {
    [
        Some(description.trim())
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        notes
            .map(str::trim)
            .filter(|notes| !notes.is_empty())
            .map(|notes| {
                text.render_with(
                    "scene_writer_design_notes",
                    [(Variable::SubjectDescription, notes.to_owned())],
                )
                .unwrap_or_default()
            }),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n\n")
}

/// `{{scene_cast}}`: one block per subject with its role, description,
/// design notes and the hint about its reference images.
fn cast_text(text: &RuntimeText, cast: &SceneCast, references: &SceneReferences) -> String {
    cast.subjects
        .iter()
        .zip(&references.subjects)
        .map(|(subject, reference)| {
            let header = text
                .render_with(
                    "scene_cast_member",
                    [
                        (Variable::SubjectName, subject.name.clone()),
                        (
                            Variable::SubjectRole,
                            text.render_with(
                                if subject.is_persona() {
                                    "scene_cast_role_persona"
                                } else {
                                    "scene_cast_role_character"
                                },
                                [],
                            )
                            .unwrap_or_default(),
                        ),
                    ],
                )
                .unwrap_or_default();
            [
                header,
                subject_description(text, &subject.description, subject.design_notes.as_deref()),
                reference_hint(text, reference),
            ]
            .into_iter()
            .filter(|section| !section.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `{{scene_cast_lora}}`: one line per subject with its LoRA binding.
fn cast_lora_text(text: &RuntimeText, cast: &SceneCast, loras: &[String]) -> String {
    cast.subjects
        .iter()
        .zip(loras)
        .map(|(subject, keywords)| {
            text.render_with(
                "scene_cast_lora_line",
                [
                    (Variable::SubjectName, subject.name.clone()),
                    (Variable::SubjectDescription, keywords.clone()),
                ],
            )
            .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The placeholder values of the scene generation prompt. The single
/// character placeholders older prompts use name the cast's primary
/// character and its persona.
pub(crate) fn render_values(
    text: &RuntimeText,
    inputs: WriterInputs<'_>,
) -> Result<PromptRenderValues, ScenePromptError> {
    let WriterInputs {
        cast,
        references,
        loras,
        recent,
        image_model_instructions,
    } = inputs;
    let missing = |error: crate::generation::runtime_text::RuntimeTextError| {
        ScenePromptError::MissingPrompt {
            reason: error.to_string(),
        }
    };
    let index_of = |subject: Option<&crate::image::scene_cast::CastSubject>| {
        subject.and_then(|subject| {
            cast.subjects
                .iter()
                .position(|candidate| candidate.kind == subject.kind)
        })
    };
    let primary = index_of(cast.primary());
    let persona = index_of(cast.persona());
    let persona_name = persona.map_or_else(
        || {
            text.render_with("scene_writer_default_persona_name", [])
                .unwrap_or_default()
        },
        |index| cast.subjects[index].name.clone(),
    );
    let description = |index: Option<usize>| {
        index
            .map(|index| {
                let subject = &cast.subjects[index];
                subject_description(text, &subject.description, subject.design_notes.as_deref())
            })
            .unwrap_or_default()
    };
    let names = cast
        .subjects
        .iter()
        .map(|subject| subject.name.as_str())
        .collect::<Vec<_>>();
    let scene_request = match names.as_slice() {
        [] => String::new(),
        [only] => text
            .render_with(
                "scene_writer_request",
                [(Variable::SubjectName, (*only).to_owned())],
            )
            .map_err(missing)?,
        [rest @ .., last] => text
            .render_with(
                "scene_writer_request_with_persona",
                [
                    (Variable::SubjectName, rest.join(", ")),
                    (Variable::OtherSubjectName, (*last).to_owned()),
                ],
            )
            .map_err(missing)?,
    };
    let lora = |index: Option<usize>| {
        index
            .and_then(|index| loras.get(index))
            .cloned()
            .unwrap_or_default()
    };
    let reference = |index: Option<usize>| {
        index
            .and_then(|index| references.subjects.get(index))
            .map(|subject| reference_text(text, subject))
            .unwrap_or_default()
    };
    let mut purpose_values = BTreeMap::from([
        (Variable::RecentMessages, recent),
        (Variable::SceneRequest, scene_request),
        (Variable::SceneCast, cast_text(text, cast, references)),
        (
            Variable::SceneCastLoraKeywords,
            cast_lora_text(text, cast, loras),
        ),
        (Variable::CharacterReferenceText, reference(primary)),
        (Variable::PersonaReferenceText, reference(persona)),
        (Variable::CharacterLoraKeywords, lora(primary)),
        (Variable::PersonaLoraKeywords, lora(persona)),
        (Variable::ImageModelInstructions, image_model_instructions),
        (Variable::CastImage, CAST_TOKEN.to_owned()),
        (Variable::CharacterImage, CHARACTER_TOKEN.to_owned()),
        (Variable::PersonaImage, PERSONA_TOKEN.to_owned()),
        (Variable::ChatBackgroundImage, BACKGROUND_TOKEN.to_owned()),
    ]);
    if references.background.is_some() {
        purpose_values.insert(
            Variable::ChatBackgroundReferenceText,
            text.render_with("scene_writer_background_notes", [])
                .map_err(missing)?,
        );
    }
    Ok(PromptRenderValues {
        character_name: primary.map_or_else(String::new, |index| cast.subjects[index].name.clone()),
        character_description: description(primary),
        persona_name: persona_name.clone(),
        persona_description: description(persona),
        user_name: persona_name,
        purpose_values,
        ..Default::default()
    })
}

/// The names the recent messages give their speakers: each character's
/// live name, else its participant name, and the persona's.
#[derive(Debug, Default)]
struct SpeakerNames {
    conversation: Option<lettuce_conversations::Conversation>,
    characters: Vec<(lettuce_types::CharacterId, String)>,
    persona: Option<String>,
}

impl SpeakerNames {
    fn of<R: crate::image::scene_cast::SceneCastSources + ?Sized>(
        repository: &R,
        conversation: &lettuce_conversations::Conversation,
    ) -> Self {
        let subjects = crate::image::scene_cast::chat_cast(repository, conversation)
            .inspect_err(|error| tracing::warn!(?error, "the scene speakers could not be read"))
            .unwrap_or_default();
        let mut names = Self {
            conversation: Some(conversation.clone()),
            ..Self::default()
        };
        for subject in subjects {
            match subject.kind {
                crate::image::scene_cast::CastSubjectKind::Character(id) => {
                    names.characters.push((id, subject.name));
                }
                crate::image::scene_cast::CastSubjectKind::Persona(_) => {
                    names.persona = Some(subject.name);
                }
            }
        }
        names
    }

    fn of_item(&self, item: &TimelineItem) -> Option<String> {
        let conversation = self.conversation.as_ref()?;
        match item.message.role {
            MessageRole::User => self.persona.clone(),
            MessageRole::Assistant => {
                let character = crate::image::scene_cast::author_character(conversation, item);
                character
                    .and_then(|id| {
                        self.characters
                            .iter()
                            .find(|(candidate, _)| *candidate == id)
                            .map(|(_, name)| name.clone())
                    })
                    .or_else(|| {
                        let author = item.message.author_participant_id?;
                        conversation
                            .participants
                            .iter()
                            .find(|participant| participant.id == author)
                            .map(|participant| participant.display_name.clone())
                    })
            }
            MessageRole::Scene | MessageRole::System => None,
        }
        .filter(|name| !name.trim().is_empty())
    }
}

/// What a message shows now, without inline image tokens.
fn shown_text(item: &TimelineItem) -> String {
    let parts = match item.message.active_render_source {
        MessageRenderSource::Candidate(_) => item
            .active_candidate
            .as_ref()
            .map(|candidate| candidate.parts.as_slice()),
        MessageRenderSource::Revision(_) => item
            .active_revision
            .as_ref()
            .map(|revision| revision.parts.as_slice()),
    }
    .unwrap_or_default();
    strip_inline_image_tokens(&message_text(parts))
}

/// Drops every `{{image:…}}` span; an unclosed span and what follows it
/// stay.
fn strip_inline_image_tokens(text: &str) -> String {
    const PREFIX: &str = "{{image:";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(PREFIX) {
        let Some(end) = rest[start..].find("}}") else {
            break;
        };
        out.push_str(&rest[..start]);
        rest = &rest[start + end + 2..];
    }
    out.push_str(rest);
    out
}

/// The message and the two positions before it in the loaded window, as
/// "Speaker: text" lines; a speaker without a name gets its role's label.
fn recent_messages(
    text: &RuntimeText,
    window: &[TimelineItem],
    message_id: MessageId,
    names: &SpeakerNames,
) -> Result<String, ScenePromptError> {
    let target = window
        .iter()
        .position(|item| item.message.id == message_id)
        .ok_or(ScenePromptError::MessageNotFound)?;
    let mut lines = Vec::new();
    for item in &window[target.saturating_sub(2)..=target] {
        let label = match item.message.role {
            MessageRole::User => "scene_writer_role_user",
            MessageRole::Assistant => "scene_writer_role_assistant",
            MessageRole::Scene => "scene_writer_role_scene",
            MessageRole::System => continue,
        };
        let content = shown_text(item);
        let content = content.trim();
        if content.is_empty() {
            continue;
        }
        let label = match names.of_item(item) {
            Some(name) => name,
            None => {
                text.render_with(label, [])
                    .map_err(|error| ScenePromptError::MissingPrompt {
                        reason: error.to_string(),
                    })?
            }
        };
        lines.push(
            text.render_with(
                "scene_writer_message_line",
                [
                    (Variable::SpeakerName, label),
                    (Variable::MessageText, content.to_owned()),
                ],
            )
            .map_err(|error| ScenePromptError::MissingPrompt {
                reason: error.to_string(),
            })?,
        );
    }
    let context = lines.join("\n\n");
    if context.trim().is_empty() {
        return Err(ScenePromptError::NoContext);
    }
    Ok(context)
}

/// The hint about a subject's reference images, from what the subject
/// stores.
fn reference_hint(text: &RuntimeText, subject: &SceneSubject) -> String {
    let name = (Variable::SubjectName, subject.name.clone());
    match subject.stored_source {
        Some(ReferenceSource::Design) if subject.stored_design_count > 0 => text.render_with(
            if subject.stored_design_count == 1 {
                "scene_writer_design_hint_one"
            } else {
                "scene_writer_design_hint_many"
            },
            [
                (
                    Variable::ItemNumber,
                    subject.stored_design_count.to_string(),
                ),
                name,
            ],
        ),
        Some(ReferenceSource::Avatar) => text.render_with("scene_writer_avatar_hint", [name]),
        _ => Ok(String::new()),
    }
    .unwrap_or_default()
}

/// The subject's design notes and the hint about its reference images.
fn reference_text(text: &RuntimeText, subject: &SceneSubject) -> String {
    let notes = subject.design_notes.as_ref().map(|notes| {
        text.render_with(
            "scene_writer_reference_notes",
            [
                (Variable::SubjectName, subject.name.clone()),
                (Variable::SubjectDescription, notes.clone()),
            ],
        )
        .unwrap_or_default()
    });
    notes
        .into_iter()
        .chain(Some(reference_hint(text, subject)))
        .filter(|section| !section.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Whether the reference text for the images actually sent is non-empty.
fn has_reference_text(subject: &SceneSubject) -> bool {
    subject.design_notes.is_some() || subject.source.is_some()
}

/// The scene generation prompt's rendered entries.
fn render_entries(
    document: &PromptDocument,
    context: PromptRenderContext,
) -> Result<Vec<FeatureEntry>, ScenePromptError> {
    render_feature_entries(document, &context, &SCENE_TOKENS).map_err(|error| {
        ScenePromptError::InvalidPrompt {
            reason: error.to_string(),
        }
    })
}

/// The images an entry carries: its payload slot's, else those its image
/// tokens name. The character slot is the cast's primary character.
fn entry_images(entry: &FeatureEntry, references: &SceneReferences) -> Vec<AssetId> {
    let persona = || {
        references
            .persona()
            .map(|persona| persona.references.clone())
            .unwrap_or_default()
    };
    let character = || {
        references
            .characters()
            .next()
            .map(|character| character.references.clone())
            .unwrap_or_default()
    };
    let cast = || {
        references
            .subjects
            .iter()
            .flat_map(|subject| subject.references.iter().copied())
            .collect::<Vec<_>>()
    };
    match entry.slot {
        Some(PromptEntryImageSlot::Cast) => cast(),
        Some(PromptEntryImageSlot::Character) => character(),
        Some(PromptEntryImageSlot::Persona) => persona(),
        Some(PromptEntryImageSlot::ChatBackground) => references.background.into_iter().collect(),
        Some(PromptEntryImageSlot::Avatar | PromptEntryImageSlot::References) => Vec::new(),
        None => {
            let mut images = Vec::new();
            if entry.content.contains(CAST_TOKEN) {
                images.extend(cast());
            }
            if entry.content.contains(CHARACTER_TOKEN) {
                images.extend(character());
            }
            if entry.content.contains(PERSONA_TOKEN) {
                images.extend(persona());
            }
            if entry.content.contains(BACKGROUND_TOKEN)
                || entry.content.contains(BACKGROUND_ALIAS_TOKEN)
            {
                images.extend(references.background);
            }
            images
        }
    }
}

/// An entry with images becomes a user message with its text first; an
/// image entry without images is dropped. Tokens left in other entries are
/// removed. A blank message is `Some(None)`: not sent, but still a position
/// for in-chat placement.
fn entry_message(
    entry: &FeatureEntry,
    references: &SceneReferences,
) -> Option<Option<ProviderNeutralMessage>> {
    let images = entry_images(entry, references);
    if !images.is_empty() {
        let text = condense(&strip_tokens(&entry.content, &SCENE_TOKENS));
        return Some(Some(ProviderNeutralMessage {
            role: MessageRole::User,
            parts: (!text.is_empty())
                .then_some(ProviderContextPart::Text { text })
                .into_iter()
                .chain(
                    images
                        .into_iter()
                        .map(|asset_id| ProviderContextPart::MediaAsset {
                            asset_id,
                            role: MediaAssetRole::Reference,
                        }),
                )
                .collect(),
        }));
    }
    let has_tokens = SCENE_TOKENS
        .iter()
        .any(|token| entry.content.contains(token));
    if entry.slot.is_some() || (has_tokens && entry.role == PromptEntryRole::User) {
        return None;
    }
    let text = strip_tokens(&entry.content, &SCENE_TOKENS);
    Some((!text.trim().is_empty()).then(|| ProviderNeutralMessage {
        role: message_role(entry.role),
        parts: vec![ProviderContextPart::Text { text }],
    }))
}

/// Whether an in-chat entry is inserted, against the number of relative
/// messages.
fn inserts_in_chat(entry: &FeatureEntry, turn_count: usize) -> bool {
    match entry.position {
        PromptEntryPosition::InChat => true,
        PromptEntryPosition::Conditional => {
            turn_count >= entry.conditional_min_messages.unwrap_or(1) as usize
        }
        PromptEntryPosition::Interval => {
            let interval = entry.interval_turns.unwrap_or_default() as usize;
            interval > 0 && turn_count > 0 && turn_count.is_multiple_of(interval)
        }
        PromptEntryPosition::Relative => false,
    }
}

/// The relative entries as messages, then each in-chat entry placed `depth`
/// messages from the end, shifted by the entries placed before it (dropped
/// ones included).
fn writer_messages(
    entries: &[FeatureEntry],
    references: &SceneReferences,
) -> Vec<ProviderNeutralMessage> {
    let mut messages = entries
        .iter()
        .filter(|entry| entry.position == PromptEntryPosition::Relative)
        .filter_map(|entry| entry_message(entry, references))
        .collect::<Vec<_>>();
    let base_len = messages.len();
    let mut inserts = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            entry.position != PromptEntryPosition::Relative && inserts_in_chat(entry, base_len)
        })
        .map(|(index, entry)| (base_len.saturating_sub(entry.depth as usize), index, entry))
        .collect::<Vec<_>>();
    inserts.sort_by_key(|(position, index, _)| (*position, *index));
    for (offset, (position, _, entry)) in inserts.into_iter().enumerate() {
        let at = (position + offset).min(messages.len());
        if let Some(message) = entry_message(entry, references) {
            messages.insert(at, message);
        }
    }
    messages.into_iter().flatten().collect()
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
    let candidate = outcome.candidates.first()?;
    candidate
        .parts
        .iter()
        .any(|part| matches!(part, MessagePart::Text { .. }))
        .then(|| message_text(&candidate.parts))
}

/// Cleans up the writer's answer.
fn clean_scene_prompt(text: &str) -> String {
    condense(
        text.trim()
            .trim_matches('"')
            .trim()
            .trim_start_matches("<img>")
            .trim_end_matches("</img>")
            .trim_end_matches("[CONTINUE]")
            .trim_end_matches("[continue]")
            .trim_end_matches("[/continue]")
            .trim(),
    )
}

#[cfg(test)]
mod tests {
    use lettuce_conversations::{Message, MessageRevision, MessageVisibility};
    use lettuce_types::{ConversationBranchId, MessageRevisionId, Revision};

    use super::*;
    use crate::image::scene_cast::{CastSubject, CastSubjectKind};

    fn subject(
        name: &str,
        notes: Option<&str>,
        references: Vec<AssetId>,
        source: Option<ReferenceSource>,
        persona: bool,
    ) -> SceneSubject {
        SceneSubject {
            name: name.to_owned(),
            persona,
            design_notes: notes.map(str::to_owned),
            stored_design_count: if source == Some(ReferenceSource::Design) {
                references.len()
            } else {
                0
            },
            stored_source: source,
            references,
            source,
        }
    }

    fn cast_subject(
        name: &str,
        description: &str,
        notes: Option<&str>,
        persona: bool,
    ) -> CastSubject {
        CastSubject {
            kind: if persona {
                CastSubjectKind::Persona(lettuce_types::PersonaId::new())
            } else {
                CastSubjectKind::Character(lettuce_types::CharacterId::new())
            },
            name: name.to_owned(),
            description: description.to_owned(),
            design_notes: notes.map(str::to_owned),
            design: Vec::new(),
            avatars: Vec::new(),
            recommendation: None,
        }
    }

    fn cast(subjects: Vec<CastSubject>, group: bool) -> SceneCast {
        SceneCast {
            speaker: subjects.iter().find_map(|subject| match subject.kind {
                CastSubjectKind::Character(id) => Some(id),
                CastSubjectKind::Persona(_) => None,
            }),
            subjects,
            background: None,
            group,
        }
    }

    fn texts(message: &ProviderNeutralMessage) -> Vec<&str> {
        message
            .parts
            .iter()
            .filter_map(|part| match part {
                ProviderContextPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn images(message: &ProviderNeutralMessage) -> Vec<AssetId> {
        message
            .parts
            .iter()
            .filter_map(|part| match part {
                ProviderContextPart::MediaAsset { asset_id, .. } => Some(*asset_id),
                _ => None,
            })
            .collect()
    }

    fn conditions(local: bool, references: &SceneReferences) -> PromptConditionContext {
        PromptConditionContext {
            is_local_image_generation_model: local,
            is_scene_generation_local_image_model: local,
            has_persona: references.persona().is_some(),
            has_chat_background: references.background.is_some(),
            ..Default::default()
        }
    }

    fn rendered(
        cast: &SceneCast,
        references: &SceneReferences,
        loras: &[String],
        recent: &str,
        local: bool,
        condense: bool,
    ) -> Vec<ProviderNeutralMessage> {
        let text = RuntimeText::from_seed(BuiltInPromptId::ChatRuntime);
        let values = render_values(
            &text,
            WriterInputs {
                cast,
                references,
                loras,
                recent: recent.into(),
                image_model_instructions: if local {
                    String::new()
                } else {
                    "Use tags.".into()
                },
            },
        )
        .expect("values");
        let mut document =
            crate::generation::built_in_prompts::seed_document(BuiltInPromptId::ScenePromptWriter);
        document.condense = condense;
        let entries = render_entries(
            &document,
            PromptRenderContext {
                conditions: conditions(local, references),
                values,
            },
        )
        .expect("entries");
        writer_messages(&entries, references)
    }

    #[test]
    fn remote_writer_messages_carry_the_whole_cast() {
        let (first, second, avatar, background) = (
            AssetId::new(),
            AssetId::new(),
            AssetId::new(),
            AssetId::new(),
        );
        let cast = cast(
            vec![
                cast_subject("Mira", "A sailor.", Some("red coat"), false),
                cast_subject("Sol", "A traveler.", None, true),
            ],
            false,
        );
        let references = SceneReferences {
            subjects: vec![
                subject(
                    "Mira",
                    Some("red coat"),
                    vec![first, second],
                    Some(ReferenceSource::Design),
                    false,
                ),
                subject(
                    "Sol",
                    None,
                    vec![avatar],
                    Some(ReferenceSource::Avatar),
                    true,
                ),
            ],
            background: Some(background),
        };
        let messages = rendered(
            &cast,
            &references,
            &[],
            "Sol: Hello\n\nMira: Hi",
            false,
            false,
        );
        let roles = messages
            .iter()
            .map(|message| message.role)
            .collect::<Vec<_>>();
        assert_eq!(
            roles,
            [
                [MessageRole::System; 4].as_slice(),
                [MessageRole::User; 4].as_slice()
            ]
            .concat()
        );
        assert_eq!(texts(&messages[1]), ["Use tags."]);
        assert_eq!(
            texts(&messages[4]),
            [
                "# Scene Cast\nCharacter: Mira\nA sailor.\n\nVisual design notes: red coat\n\
                 The image model will receive 2 saved design reference images for Mira.\n\n\
                 Persona: Sol\nA traveler.\n\
                 The image model will receive Sol's base avatar as a visual reference.\n\n\
                 Recent Messages:\nSol: Hello\n\nMira: Hi"
            ]
        );
        assert!(texts(&messages[5]).is_empty());
        assert_eq!(images(&messages[5]), [first, second, avatar]);
        assert!(texts(&messages[6])[0].starts_with("# Chat Background Reference\n"));
        assert_eq!(images(&messages[6]), [background]);
        assert_eq!(
            texts(&messages[7]),
            [
                "# Scene Request\nCreate one polished scene image prompt for the visual moment \
              described by the recent messages. Focus on the currently active beat involving \
              Mira and Sol. Keep Mira and Sol visually distinct, and make the result \
              immediately usable for image generation."
            ]
        );

        let lone = super::tests::cast(
            vec![cast_subject("Mira", "A sailor.", Some("red coat"), false)],
            false,
        );
        let lone_references = SceneReferences {
            subjects: vec![references.subjects[0].clone()],
            background: Some(background),
        };
        let messages = rendered(&lone, &lone_references, &[], "User: Hello", false, true);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].role, MessageRole::System);
        let merged = texts(&messages[0])[0];
        assert!(merged.contains("Recent Messages:\nUser: Hello"));
        assert!(merged.contains("involving Mira. Make the result immediately usable"));
        assert!(merged.ends_with("do not wrap the result in quotes."));
        assert_eq!(images(&messages[1]), [first, second]);
        assert_eq!(images(&messages[2]), [background]);
    }

    #[test]
    fn group_writer_requests_name_every_subject() {
        let cast = cast(
            vec![
                cast_subject("Mira", "", None, false),
                cast_subject("Tom", "", None, false),
                cast_subject("Sol", "", None, true),
            ],
            true,
        );
        let references = SceneReferences {
            subjects: vec![
                subject("Mira", None, Vec::new(), None, false),
                subject("Tom", None, Vec::new(), None, false),
                subject("Sol", None, Vec::new(), None, true),
            ],
            background: None,
        };
        let messages = rendered(&cast, &references, &[], "Tom: Look", false, false);
        let request = messages
            .iter()
            .flat_map(texts)
            .find(|text| text.starts_with("# Scene Request"))
            .expect("request");
        assert!(
            request
                .contains("involving Mira, Tom and Sol. Keep Mira, Tom and Sol visually distinct")
        );
        assert!(messages.iter().all(|message| images(message).is_empty()));
    }

    #[test]
    fn local_writer_messages_carry_the_lora_bindings() {
        let cast = cast(
            vec![
                cast_subject("Mira", "", Some("red coat"), false),
                cast_subject("Sol", "", None, true),
            ],
            false,
        );
        let references = SceneReferences {
            subjects: vec![
                subject("Mira", Some("red coat"), Vec::new(), None, false),
                subject("Sol", None, Vec::new(), None, true),
            ],
            background: None,
        };
        let messages = rendered(
            &cast,
            &references,
            &["mira_v2".into(), "secondary subject".into()],
            "User: Hello",
            true,
            false,
        );
        let roles = messages
            .iter()
            .map(|message| message.role)
            .collect::<Vec<_>>();
        assert_eq!(
            roles,
            [
                MessageRole::System,
                MessageRole::System,
                MessageRole::System,
                MessageRole::User
            ]
        );
        assert_eq!(
            texts(&messages[3]),
            [
                "Subject trigger keywords:\n- Mira: mira_v2\n- Sol: secondary subject\n\nRecent Messages:\nUser: Hello"
            ]
        );
    }

    fn entry(
        content: &str,
        position: PromptEntryPosition,
        depth: u32,
        slot: Option<PromptEntryImageSlot>,
    ) -> FeatureEntry {
        FeatureEntry {
            role: PromptEntryRole::System,
            content: content.to_owned(),
            slot,
            position,
            depth,
            conditional_min_messages: Some(3),
            interval_turns: Some(2),
        }
    }

    #[test]
    fn in_chat_entries_are_placed_like_legacy() {
        use PromptEntryPosition::{Conditional, InChat, Interval, Relative};
        let references = SceneReferences {
            subjects: vec![subject("Mira", None, Vec::new(), None, false)],
            background: None,
        };
        let entries = [
            entry("A", Relative, 0, None),
            entry("B", Relative, 0, None),
            entry("X", InChat, 1, None),
            entry("", InChat, 0, Some(PromptEntryImageSlot::Persona)),
            entry("Y", InChat, 0, None),
            entry("Z", Conditional, 0, None),
            entry("W", Interval, 0, None),
            entry("T {{image[character]}}", InChat, 0, None),
        ];
        let messages = writer_messages(&entries, &references);
        let contents = messages
            .iter()
            .map(|message| texts(message)[0])
            .collect::<Vec<_>>();
        assert_eq!(contents, ["A", "X", "B", "Y", "W", "T "]);

        let blank = [
            entry("A", Relative, 0, None),
            entry("{{image[persona]}}", Relative, 0, None),
            entry("B", Relative, 0, None),
            entry("X", InChat, 2, None),
            entry("Z", Conditional, 0, None),
        ];
        let messages = writer_messages(&blank, &references);
        let contents = messages
            .iter()
            .map(|message| texts(message)[0])
            .collect::<Vec<_>>();
        assert_eq!(contents, ["A", "X", "B", "Z"]);
    }

    fn timeline_item(role: MessageRole, text: &str) -> TimelineItem {
        let id = MessageId::new();
        let revision = MessageRevisionId::new();
        TimelineItem {
            message: Message {
                id,
                conversation_id: ConversationId::new(),
                branch_id: ConversationBranchId::new(),
                parent_message_id: None,
                author_participant_id: None,
                role,
                logical_time: TimestampMillis::new(1),
                effective_time: TimestampMillis::new(1),
                visibility: MessageVisibility::Hidden,
                pinned: false,
                scene_edited: false,
                active_render_source: MessageRenderSource::Revision(revision),
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(1),
                updated_at: TimestampMillis::new(1),
            },
            active_revision: Some(MessageRevision {
                id: revision,
                message_id: id,
                sequence: Revision::INITIAL,
                parts: vec![MessagePart::Text { text: text.into() }],
                authored_at: TimestampMillis::new(1),
                source_turn_id: None,
                provider_replay: None,
                supersedes_candidate_id: None,
            }),
            active_candidate: None,
            initial_origin: None,
        }
    }

    #[test]
    fn recent_messages_take_the_target_and_two_positions_before_it() {
        let text = RuntimeText::from_seed(BuiltInPromptId::ChatRuntime);
        let names = SpeakerNames::default();
        let window = [
            timeline_item(MessageRole::User, "Too early"),
            timeline_item(MessageRole::System, "Rules"),
            timeline_item(MessageRole::Scene, " A harbor {{image:abc}}at dusk "),
            timeline_item(MessageRole::Assistant, "{{image:x}}"),
            timeline_item(MessageRole::User, "After"),
        ];
        assert_eq!(
            recent_messages(&text, &window, window[3].message.id, &names).expect("context"),
            "Scene: A harbor at dusk"
        );
        assert!(matches!(
            recent_messages(&text, &window[1..4], window[3].message.id, &names)
                .map(|context| context.len()),
            Ok(23)
        ));
        let silent = [
            timeline_item(MessageRole::System, "Rules"),
            timeline_item(MessageRole::Assistant, "{{image:x}}"),
        ];
        assert!(matches!(
            recent_messages(&text, &silent, silent[1].message.id, &names),
            Err(ScenePromptError::NoContext)
        ));
        assert!(matches!(
            recent_messages(&text, &window, MessageId::new(), &names),
            Err(ScenePromptError::MessageNotFound)
        ));
        assert_eq!(
            recent_messages(&text, &window, window[4].message.id, &names).expect("context"),
            "Scene: A harbor at dusk\n\nUser: After"
        );
    }

    #[test]
    fn writer_answers_are_cleaned_like_legacy() {
        assert_eq!(
            clean_scene_prompt("  \"<img>harbor at dusk\n\n\n\nsoft light</img>\" "),
            "harbor at dusk\n\nsoft light"
        );
        assert_eq!(clean_scene_prompt("harbor[continue][CONTINUE]"), "harbor");
        assert_eq!(clean_scene_prompt("harbor</img>[CONTINUE]"), "harbor</img>");
        assert_eq!(clean_scene_prompt("\"\""), "");
        assert_eq!(
            strip_inline_image_tokens("a {{image:1}}b {{image:open"),
            "a b {{image:open"
        );
    }
}
