mod generation_runner;
mod initial_inference;
mod group_companion_prompt;

use std::time::Duration;

use lettuce_characters::{
    Character, CharacterDefaults, CharacterMedia, CharacterPresentationV1, CharacterProfile,
    CharacterProvenance, CharacterRepository, ConversationStarter, CreateCharacterPlan,
    CreateGroupPlan, GroupMember, GroupProfile, GroupRepository, GroupStartingScene,
    InteractionMode, LifecycleStatus, MemoryPolicy, Persona, PersonaRepository, Scene,
    SceneDocumentV1, SceneOwner, ScenePart, SceneVariant, Selection, StarterMessage, StarterRole,
};
use lettuce_companions::{
    CompanionConsolidationRunRepository, CompanionConversationSender, CompanionGrowthRunRepository,
    CompanionScheduledNoteRepository, CompanionSoulWriterRunRepository, CompanionStateOwner,
    CompanionStateReplacement, CompanionStateRepository, CompanionTurnEffectRepository,
    CompanionTurnEffectStatus, CompanionTurnInput, EffectActor, EmotionClassification,
    EmotionLabelScore,
    GroupCompanionEffectReason, GroupCompanionRepository, GroupScheduledNoteRepository,
    PreparedCompanionSend, SoulRepository, apply_turn,
};
use lettuce_context::{
    BindingInsertionTarget, CharacterLorebookBindingRepository, DetectionPolicy,
    GroupLorebookBindingRepository, LorebookBehaviorVersion, LorebookBindingCreate,
    LorebookMetadataDraft, LorebookRepository, PersonaLorebookBindingRepository,
    PromptBehaviorVersion, PromptMetadataDraft, PromptPurpose, PromptRepository,
};
use lettuce_conversations::{
    AttachAttemptJob, CancelGeneration, ContextAssembler, ContextRequest, ContinueConversation,
    ConversationCreator, ConversationKind, ConversationReader, ConversationRepository,
    CreateConversationPlan, DirectConversationDetails, EditMessage, FinalizationDraft,
    GenerationCheckpointEnvelope, GenerationCheckpointEvent, GenerationInput, GenerationTurnStatus,
    GroupChatModeSnapshot, GroupConversationDetails, IdempotencyKey, InferenceCandidate,
    InferenceOutcome, InferencePort, InferenceRequest, InferenceUsage, InitialMessageOrigin,
    MemoryModeSnapshot, MessageDraft, MessageEditDraft, MessagePart, MessageRole,
    MessageVisibility, OperationToken, OutputPolicy, ParticipantRole, ParticipantSource, PortError,
    PromptPurposeSnapshot, ProposedToolCall, ProviderContextPart, ResolvedInferenceProfile,
    SafetyContext, SendConversation, SettleCancellation, SnapshotSelection, SnapshotSource,
    ToolPolicy,
};
use lettuce_database::Database;
use lettuce_embeddings::{EmbeddingRequest, EmbeddingVector};
use lettuce_jobs::{
    AttemptNo, CancellationPolicy, CancellationReason, Claim, ClaimRef, JobKind, JobOutcome,
    JobState, LeaseId, OutcomeRef, RecoveryPolicy, ResourceAvailability, ResourceClass, WorkerId,
    handle::CancellationToken, handle::JobHandle,
};
use lettuce_memory::{
    DynamicMemoryAttemptStatus, DynamicMemoryRoundFinishReason, DynamicMemoryRunRepository,
    DynamicMemorySourceMessage, MemoryCategory, MemoryChangeSet, MemoryItem,
    MemoryPolicy as DynamicMemoryPolicy, MemoryRepository, MemorySummary, MemorySummaryChange,
    MemorySummaryRepository, NewDynamicMemoryInferenceRound, NewDynamicMemoryRunAttempt,
    NewDynamicMemoryToolCall, Score,
};
use lettuce_models::{
    ModelKind, ModelProfile, ModelProfileConfig, ModelProfileRepository, ProviderAccount,
    ProviderAccountRepository, ProviderConfig, ProviderProtocol,
};
use lettuce_settings::{GlobalSettingsStore, SecretOwnerId};
use lettuce_types::{
    CharacterId, ContentHash, ConversationParticipantId, ConversationStarterId,
    DynamicMemoryAttemptId, DynamicMemoryRunId, GroupId, JobId, LorebookId, MemoryId,
    MemorySpaceId, MessageId, ModelProfileId, OperationRecordId, PageLimit, PageRequest, PersonaId,
    ProviderAccountId, RequestId, Revision, SceneId, SceneVariantId, StarterMessageId,
    TimestampMillis, ToolExecutionId, UsageEventId,
};

use super::planner::ConversationLaunchPlanner;
use super::policy;
use super::request::{
    DirectConversationLaunchRequest, DirectUserParticipant, GroupConversationLaunchRequest,
    LaunchSelection,
};
use crate::{
    AppBackend, BuiltInPromptId, BuiltInPromptService, CompanionEmotionEngine,
    CompanionEmotionGenerationError, CompanionTurnCoordinator, ConversationLaunchError,
};

const NOW: TimestampMillis = TimestampMillis::new(1_000);

struct ScenarioEmbeddingEngine;

impl crate::MemoryEmbeddingEngine for ScenarioEmbeddingEngine {
    fn source_revision(&self) -> &str {
        "scenario-v1"
    }

    fn dimensions(&self) -> lettuce_embeddings::EmbeddingDimensions {
        lettuce_embeddings::EmbeddingDimensions::D128
    }

    fn count_tokens(&self, text: &str) -> Result<u32, crate::EmbeddingGenerationError> {
        u32::try_from(text.split_whitespace().count())
            .map_err(|_| crate::EmbeddingGenerationError::Unavailable)
    }

    fn embed_memory(
        &self,
        request: &EmbeddingRequest,
        cancellation: &CancellationToken,
    ) -> Result<EmbeddingVector, crate::EmbeddingGenerationError> {
        if cancellation.is_cancelled() {
            return Err(crate::EmbeddingGenerationError::Cancelled);
        }
        let mut values = vec![0.0; request.dimensions.get()];
        values[0] = 1.0;
        Ok(EmbeddingVector {
            source_revision: self.source_revision().into(),
            values,
        })
    }
}

struct ScriptedInference {
    outcomes: Mutex<VecDeque<InferenceOutcome>>,
    requests: Mutex<Vec<InferenceRequest>>,
}

struct FallibleScriptedInference {
    outcomes: Mutex<VecDeque<Result<InferenceOutcome, PortError>>>,
    requests: Mutex<Vec<InferenceRequest>>,
}

struct BlockingInference {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    calls: std::sync::atomic::AtomicUsize,
    outcome: InferenceOutcome,
}

impl BlockingInference {
    fn new(outcome: InferenceOutcome) -> Self {
        Self {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
            calls: Default::default(),
            outcome,
        }
    }
}

#[async_trait::async_trait]
impl InferencePort for BlockingInference {
    async fn run(&self, _: InferenceRequest) -> Result<InferenceOutcome, PortError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.entered.notify_one();
        self.release.notified().await;
        Ok(self.outcome.clone())
    }
}

struct UnavailableInference;

#[async_trait::async_trait]
impl InferencePort for UnavailableInference {
    async fn run(&self, _request: InferenceRequest) -> Result<InferenceOutcome, PortError> {
        Err(PortError::Unavailable)
    }
}

#[async_trait::async_trait]
impl InferencePort for ScriptedInference {
    async fn run(&self, request: InferenceRequest) -> Result<InferenceOutcome, PortError> {
        self.requests.lock().expect("requests").push(request);
        self.outcomes
            .lock()
            .expect("outcomes")
            .pop_front()
            .ok_or(PortError::Empty)
    }
}

#[async_trait::async_trait]
impl InferencePort for FallibleScriptedInference {
    async fn run(&self, request: InferenceRequest) -> Result<InferenceOutcome, PortError> {
        self.requests.lock().expect("requests").push(request);
        self.outcomes
            .lock()
            .expect("outcomes")
            .pop_front()
            .unwrap_or(Err(PortError::Empty))
    }
}

fn database() -> Database {
    Database::open_in_memory().expect("open database")
}

fn database_with_builtins() -> Database {
    let database = database();
    BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(TimestampMillis::new(1))
        .expect("bootstrap prompts");
    database
}

fn key(value: &str) -> IdempotencyKey {
    IdempotencyKey::new(value).expect("idempotency key")
}

fn request(character_id: CharacterId, operation_key: &str) -> DirectConversationLaunchRequest {
    DirectConversationLaunchRequest {
        format_version: 1,
        title: "Session".into(),
        user: DirectUserParticipant {
            display_name: "Traveller".into(),
            authored_description: None,
        },
        character_id,
        scene: LaunchSelection::Inherit,
        starter: LaunchSelection::Inherit,
        persona: LaunchSelection::Inherit,
        operation_key: key(operation_key),
    }
}

/// Sends one user message whose log row carries `state`, then cancels the turn.
pub(crate) fn send_with_companion_state(
    database: &Database,
    owner: CompanionStateOwner,
    state: lettuce_companions::CompanionRuntimeState,
    operation_key: &str,
    at: TimestampMillis,
) {
    use lettuce_conversations::{CancelGeneration, SettleCancellation};
    let revision = |database: &Database| {
        ConversationReader::get(database, owner.conversation_id)
            .expect("conversation")
            .conversation
            .revision
    };
    let conversation = ConversationReader::get(database, owner.conversation_id)
        .expect("conversation")
        .conversation;
    let current = CompanionStateRepository::get(database, owner)
        .expect("state")
        .expect("companion state");
    let seed = lettuce_companions::CompanionTurnEffectSeed {
        pre_state: Some(current.state),
        post_state: Some(state.clone()),
        ..Default::default()
    };
    let sent = CompanionConversationSender::begin_companion_send(
        database,
        PreparedCompanionSend::new(
            direct_send_command(&conversation, operation_key, "Hello."),
            owner,
            CompanionStateReplacement {
                state,
                applied_at: at,
            },
            seed,
        )
        .expect("prepared send"),
        at,
    )
    .expect("send");
    let token = |suffix: &str| OperationToken {
        key: key(&format!("{operation_key}-{suffix}")),
        request_digest: ContentHash::parse("cd".repeat(32)).expect("digest"),
    };
    let requested = ConversationRepository::request_cancellation(
        database,
        &CancelGeneration {
            conversation_id: owner.conversation_id,
            turn_id: sent.value.turn.id,
            attempt_id: sent.value.attempt.id,
            expected_revision: revision(database),
            expected_turn_revision: Revision::INITIAL,
            operation: token("cancel"),
        },
        at,
    )
    .expect("request cancellation");
    ConversationRepository::settle_cancellation(
        database,
        &SettleCancellation {
            conversation_id: owner.conversation_id,
            turn_id: sent.value.turn.id,
            attempt_id: sent.value.attempt.id,
            expected_revision: revision(database),
            expected_turn_revision: requested.value.revision,
            operation: token("settle"),
            usage_event_id: UsageEventId::new(),
        },
        at,
    )
    .expect("settle cancellation");
}

fn direct_send_command(
    conversation: &lettuce_conversations::Conversation,
    operation_key: &str,
    text: &str,
) -> SendConversation {
    let user_id = conversation
        .participants
        .iter()
        .find(|participant| participant.role == ParticipantRole::User)
        .expect("user")
        .id;
    SendConversation {
        conversation_id: conversation.id,
        branch_id: conversation.active_branch_id,
        expected_revision: conversation.revision,
        operation: OperationToken {
            key: key(operation_key),
            request_digest: ContentHash::parse("ab".repeat(32)).expect("digest"),
        },
        message: MessageDraft {
            role: MessageRole::User,
            author_participant_id: Some(user_id),
            parts: vec![MessagePart::Text { text: text.into() }],
            visibility: MessageVisibility::Visible,
            pinned: false,
            scene_edited: false,
        },
        swap_roles: false,
    }
}

fn context_request_for(
    database: &Database,
    conversation_id: lettuce_types::ConversationId,
    source_message_id: lettuce_types::MessageId,
) -> ContextRequest {
    let aggregate = ConversationReader::get(database, conversation_id).expect("conversation");
    let branch_id = aggregate.conversation.active_branch_id;
    ContextRequest {
        conversation_id,
        branch_id,
        branch_path: vec![branch_id],
        source_message_id,
        operation: lettuce_conversations::GenerationOperation::Send,
        swap_roles: false,
        guidance: None,
        window: lettuce_conversations::ContextWindowPolicy::default(),
        selected_speaker: None,
        capabilities: lettuce_models::ModelCapabilities::default(),
        safety: SafetyContext::Standard,
        prompt_runtime: lettuce_conversations::PromptRuntimeFacts::default(),
        prompt_values: lettuce_conversations::PromptRuntimeValues::default(),
        reference_time: lettuce_types::TimestampMillis::new(0),
        usage_snapshot: None,
        memory: None,
        timeline: ConversationReader::timeline_page(
            database,
            conversation_id,
            branch_id,
            &lettuce_types::PageRequest::default(),
        )
        .expect("timeline")
        .items,
    }
}

fn finalize_started_turn(
    database: &Database,
    started: &lettuce_conversations::BeginGeneration,
    model: lettuce_conversations::ModelSelectionSnapshot,
    key_prefix: &str,
    now: i64,
) -> lettuce_conversations::GenerationFinalizationResult {
    let mut turn = started.turn.clone();
    for (sequence, status) in [
        GenerationTurnStatus::Preparing,
        GenerationTurnStatus::ContextPrepared,
        GenerationTurnStatus::Running,
    ]
    .into_iter()
    .enumerate()
    {
        turn = database
            .append_event(
                turn.id,
                turn.revision,
                &OperationToken {
                    key: key(&format!("{key_prefix}-stage-{sequence}")),
                    request_digest: ContentHash::parse("ed".repeat(32)).expect("digest"),
                },
                GenerationCheckpointEnvelope {
                    turn_id: turn.id,
                    attempt_id: started.attempt.id,
                    job_id: None,
                    correlation_id: None,
                    sequence: u64::try_from(sequence + 1).expect("sequence"),
                    event: GenerationCheckpointEvent::Stage { status },
                },
                TimestampMillis::new(now + i64::try_from(sequence).expect("time")),
            )
            .expect("advance turn")
            .value;
    }
    let conversation = ConversationReader::get(database, started.conversation.id)
        .expect("current conversation")
        .conversation;
    database
        .finalize_generation(
            turn.id,
            started.attempt.id,
            conversation.revision,
            turn.revision,
            &OperationToken {
                key: key(&format!("{key_prefix}-finalize")),
                request_digest: ContentHash::parse("ed".repeat(32)).expect("digest"),
            },
            FinalizationDraft {
                parts: vec![MessagePart::Text {
                    text: "Continued.".into(),
                }],
                ordinal: 0,
                model,
                replay: None,
                outcome: GenerationCheckpointEvent::Completed,
                scene_follow_up: None,
            },
            UsageEventId::new(),
            TimestampMillis::new(now + 10),
        )
        .expect("finalize turn")
}

/// Advances a started companion turn through the production finalize path
/// (`prepare_companion_reply` + `finalize_companion_generation`), so the
/// assistant message's companion log row is written like a real reply. Used for
/// continue turns, which carry a Companion-actor effect and no user message.
fn finalize_started_companion_turn(
    database: &Database,
    started: &lettuce_conversations::BeginGeneration,
    model: lettuce_conversations::ModelSelectionSnapshot,
    key_prefix: &str,
    reply_text: &str,
    now: i64,
) -> lettuce_conversations::GenerationFinalizationResult {
    use lettuce_companions::CompanionConversationFinalizer;
    let mut turn = started.turn.clone();
    for (sequence, status) in [
        GenerationTurnStatus::Preparing,
        GenerationTurnStatus::ContextPrepared,
        GenerationTurnStatus::Running,
    ]
    .into_iter()
    .enumerate()
    {
        turn = database
            .append_event(
                turn.id,
                turn.revision,
                &OperationToken {
                    key: key(&format!("{key_prefix}-stage-{sequence}")),
                    request_digest: ContentHash::parse("ec".repeat(32)).expect("digest"),
                },
                GenerationCheckpointEnvelope {
                    turn_id: turn.id,
                    attempt_id: started.attempt.id,
                    job_id: None,
                    correlation_id: None,
                    sequence: u64::try_from(sequence + 1).expect("sequence"),
                    event: GenerationCheckpointEvent::Stage { status },
                },
                TimestampMillis::new(now + i64::try_from(sequence).expect("time")),
            )
            .expect("advance turn")
            .value;
    }
    let conversation = ConversationReader::get(database, started.conversation.id)
        .expect("current conversation")
        .conversation;
    let emotion = ScenarioEmotionEngine::new(Ok(None));
    let prepared = crate::companion::companion_turn::prepare_companion_reply(
        database,
        Some(&emotion),
        &conversation,
        conversation.id,
        None,
        reply_text,
        &CancellationToken::new(),
        TimestampMillis::new(now + 10),
    )
    .expect("prepare continue reply")
    .expect("dynamic continue reply");
    database
        .finalize_companion_generation(
            turn.id,
            started.attempt.id,
            conversation.revision,
            turn.revision,
            &OperationToken {
                key: key(&format!("{key_prefix}-finalize")),
                request_digest: ContentHash::parse("ec".repeat(32)).expect("digest"),
            },
            FinalizationDraft {
                parts: vec![MessagePart::Text {
                    text: reply_text.into(),
                }],
                ordinal: 0,
                model,
                replay: None,
                outcome: GenerationCheckpointEvent::Completed,
                scene_follow_up: None,
            },
            UsageEventId::new(),
            prepared,
            TimestampMillis::new(now + 10),
        )
        .expect("finalize companion turn")
}

fn request_with_starter(
    character_id: CharacterId,
    operation_key: &str,
    starter_id: ConversationStarterId,
) -> DirectConversationLaunchRequest {
    DirectConversationLaunchRequest {
        starter: LaunchSelection::Explicit(starter_id),
        ..request(character_id, operation_key)
    }
}

fn scene_with(character_id: CharacterId, ordinal: u32, parts: Vec<ScenePart>) -> Scene {
    Scene::new(
        SceneId::new(),
        SceneOwner::Character(character_id),
        ordinal,
        SceneDocumentV1::new(parts).expect("scene document"),
        TimestampMillis::new(1),
    )
    .expect("scene")
}

pub(crate) fn text_scene(character_id: CharacterId, ordinal: u32, text: &str) -> Scene {
    scene_with(
        character_id,
        ordinal,
        vec![ScenePart::Text { text: text.into() }],
    )
}

pub(crate) fn starter_with(
    character_id: CharacterId,
    ordinal: u32,
    name: &str,
    messages: Vec<StarterMessage>,
) -> ConversationStarter {
    ConversationStarter::new(
        ConversationStarterId::new(),
        character_id,
        name.into(),
        ordinal,
        messages,
        TimestampMillis::new(1),
    )
    .expect("starter")
}

pub(crate) fn message(role: StarterRole, content: &str) -> StarterMessage {
    StarterMessage {
        id: StarterMessageId::new(),
        role,
        content: content.into(),
    }
}

fn character_with(
    id: CharacterId,
    nickname: Option<&str>,
    defaults: CharacterDefaults,
) -> Character {
    Character::new(
        id,
        CharacterProfile {
            name: "Ada".into(),
            nickname: nickname.map(str::to_owned),
            description: Some("A meticulous engineer".into()),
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
    .expect("character")
}

pub(crate) fn seed_character(
    database: &Database,
    scenes: Vec<Scene>,
    variants: Vec<SceneVariant>,
    starters: Vec<ConversationStarter>,
    mutate: impl FnOnce(&mut CharacterDefaults),
) -> CharacterId {
    let id = CharacterId::new();
    let scenes: Vec<Scene> = scenes
        .into_iter()
        .map(|mut scene| {
            scene.owner = SceneOwner::Character(id);
            scene
        })
        .collect();
    let starters: Vec<ConversationStarter> = starters
        .into_iter()
        .map(|mut starter| {
            starter.character_id = id;
            starter
        })
        .collect();
    let mut defaults = CharacterDefaults::default();
    mutate(&mut defaults);
    let character = character_with(id, Some("Addy"), defaults);
    CharacterRepository::create(
        database,
        CreateCharacterPlan {
            character,
            scenes,
            variants,
            starters,
        },
    )
    .expect("create character");
    id
}

fn plain_character(database: &Database) -> CharacterId {
    seed_character(database, Vec::new(), Vec::new(), Vec::new(), |_| {})
}

pub(crate) fn seed_lorebook(database: &Database, name: &str) -> LorebookId {
    LorebookRepository::create(
        database,
        LorebookMetadataDraft {
            name: name.into(),
            detection_policy: DetectionPolicy::RecentMessageWindow,
            icon_asset_id: None,
            behavior_version: LorebookBehaviorVersion::LegacyV1,
        },
        Vec::new(),
        TimestampMillis::new(1),
    )
    .expect("lorebook")
    .book
    .id
}

pub(crate) fn seed_prompt(
    database: &Database,
    name: &str,
    purpose: PromptPurpose,
) -> lettuce_types::PromptDocumentId {
    PromptRepository::create_user_draft(
        database,
        PromptMetadataDraft {
            name: name.into(),
            purpose,
            condense: false,
            behavior_version: PromptBehaviorVersion::LegacyV1,
        },
        Vec::new(),
        TimestampMillis::new(1),
    )
    .expect("prompt")
    .id
}

pub(crate) fn seed_model(
    database: &Database,
    protocol: ProviderProtocol,
    kind_label: &str,
) -> ModelProfileId {
    seed_model_with(database, protocol, kind_label, ModelKind::Chat, true)
}

fn seed_model_with(
    database: &Database,
    protocol: ProviderProtocol,
    kind_label: &str,
    kind: ModelKind,
    enabled: bool,
) -> ModelProfileId {
    let account = ProviderAccountRepository::upsert(
        database,
        ProviderAccount {
            id: ProviderAccountId::new(),
            secret_owner_id: SecretOwnerId::new(),
            provider_kind: kind_label.into(),
            protocol,
            label: "Account".into(),
            endpoint: None,
            enabled,
            streaming_enabled: true,
            allow_invalid_tls: false,
            api_key_ref: None,
            secret_headers: Vec::new(),
            config: ProviderConfig::Standard,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        },
        None,
    )
    .expect("account");
    ModelProfileRepository::upsert(
        database,
        ModelProfile {
            id: ModelProfileId::new(),
            provider_account_id: account.id,
            external_model_id: "vendor/model".into(),
            display_name: "Vendor Model".into(),
            kind,
            config: ModelProfileConfig {
                llama_cpp: Default::default(),
                stable_diffusion: Default::default(),
                feature_parameters: Default::default(),
                chat_parameters: lettuce_models::ChatParameterProfile {
                    temperature: Some(0.7),
                    context_length: Some(8192),
                    max_output_tokens: Some(1024),
                    ..Default::default()
                },
                capabilities: lettuce_models::ModelCapabilities {
                    input_modalities: lettuce_models::ModalityCapabilities {
                        text: lettuce_models::CapabilityStatus::Supported,
                        ..Default::default()
                    },
                    output_modalities: lettuce_models::ModalityCapabilities {
                        text: lettuce_models::CapabilityStatus::Supported,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            },
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        },
        None,
    )
    .expect("profile")
    .id
}

pub(crate) fn set_application_default_model(database: &Database, id: ModelProfileId) {
    let stored = GlobalSettingsStore::load(database).expect("settings");
    GlobalSettingsStore::save(database, stored.settings, Some(id), stored.revision)
        .expect("save settings");
}

pub(crate) fn seed_persona(database: &Database, title: &str) -> PersonaId {
    let persona = Persona::new(
        PersonaId::new(),
        title.into(),
        "A wandering cartographer".into(),
        TimestampMillis::new(1),
    )
    .expect("persona");
    PersonaRepository::create(database, persona)
        .expect("create persona")
        .id
}

fn plan_for(
    database: &Database,
    request: &DirectConversationLaunchRequest,
) -> CreateConversationPlan {
    ConversationLaunchPlanner::new(database)
        .prepare_direct(request)
        .expect("prepare launch")
        .into_parts()
        .0
}

fn direct_details(plan: &CreateConversationPlan) -> &DirectConversationDetails {
    match &plan.kind {
        ConversationKind::Direct(details) => details,
        ConversationKind::Group(_) => panic!("direct launch produced a group conversation"),
    }
}

fn message_text(part: &MessagePart) -> &str {
    match part {
        MessagePart::Text { text } => text,
        _ => panic!("expected a text part"),
    }
}

fn lorebook_names(
    selection: &SnapshotSelection<Vec<lettuce_conversations::LorebookLaunchSnapshot>>,
) -> Option<Vec<String>> {
    match selection {
        SnapshotSelection::Inherited(books) | SnapshotSelection::Explicit(books) => {
            Some(books.iter().map(|book| book.name.clone()).collect())
        }
        SnapshotSelection::Disabled => None,
    }
}

struct FailingUsageRepository<'a> {
    database: &'a lettuce_database::Database,
    fail_admission: bool,
}

impl lettuce_usage::JobUsageLedger for FailingUsageRepository<'_> {
    fn admit_job_usage(
        &self,
        record: lettuce_usage::JobInferenceUsage,
    ) -> Result<(), lettuce_usage::UsageLedgerError> {
        if self.fail_admission {
            return Err(lettuce_usage::UsageLedgerError::Storage {
                reason: "simulated failure",
            });
        }
        lettuce_usage::JobUsageLedger::admit_job_usage(self.database, record)
    }
    fn settle_job_usage(
        &self,
        _: lettuce_types::UsageEventId,
        _: lettuce_usage::JobInferenceUsageResult,
    ) -> Result<(), lettuce_usage::UsageLedgerError> {
        Err(lettuce_usage::UsageLedgerError::Storage {
            reason: "simulated failure",
        })
    }
    fn job_usage(
        &self,
        job: lettuce_types::JobId,
    ) -> Result<Vec<lettuce_usage::JobInferenceUsage>, lettuce_usage::UsageLedgerError> {
        lettuce_usage::JobUsageLedger::job_usage(self.database, job)
    }
}

impl lettuce_conversations::ProviderReplayArtifactPort for FailingUsageRepository<'_> {
    fn stage_provider_replay(
        &self,
        draft: lettuce_conversations::ReplayArtifactDraft,
    ) -> Result<lettuce_conversations::ReplayArtifactRef, lettuce_conversations::ArtifactError>
    {
        lettuce_conversations::ProviderReplayArtifactPort::stage_provider_replay(
            self.database,
            draft,
        )
    }
    fn materialize_provider_replay(
        &self,
        reference: &lettuce_conversations::ReplayArtifactRef,
    ) -> Result<lettuce_conversations::ProtectedArtifactBytes, lettuce_conversations::ArtifactError>
    {
        lettuce_conversations::ProviderReplayArtifactPort::materialize_provider_replay(
            self.database,
            reference,
        )
    }
    fn cleanup_orphan_provider_replay(
        &self,
        id: lettuce_types::ReplayArtifactId,
    ) -> Result<(), lettuce_conversations::ArtifactError> {
        lettuce_conversations::ProviderReplayArtifactPort::cleanup_orphan_provider_replay(
            self.database,
            id,
        )
    }
}

impl lettuce_creation::LorebookEntryRunRepository for FailingUsageRepository<'_> {
    fn admit_lorebook_entry_run(
        &self,
        run: lettuce_creation::LorebookEntryGenerationRun,
    ) -> Result<
        lettuce_creation::LorebookEntryGenerationRun,
        lettuce_creation::LorebookEntryRunRepositoryError,
    > {
        lettuce_creation::LorebookEntryRunRepository::admit_lorebook_entry_run(self.database, run)
    }
    fn load_lorebook_entry_run(
        &self,
        id: RequestId,
    ) -> Result<
        lettuce_creation::LorebookEntryGenerationRun,
        lettuce_creation::LorebookEntryRunRepositoryError,
    > {
        lettuce_creation::LorebookEntryRunRepository::load_lorebook_entry_run(self.database, id)
    }
    fn load_lorebook_entry_attempts(
        &self,
        id: RequestId,
    ) -> Result<
        Vec<lettuce_creation::LorebookEntryAttemptCheckpoint>,
        lettuce_creation::LorebookEntryRunRepositoryError,
    > {
        lettuce_creation::LorebookEntryRunRepository::load_lorebook_entry_attempts(
            self.database,
            id,
        )
    }
    fn commit_lorebook_entry_attempt(
        &self,
        id: RequestId,
        checkpoint: lettuce_creation::LorebookEntryAttemptCheckpoint,
    ) -> Result<
        Vec<lettuce_creation::LorebookEntryAttemptCheckpoint>,
        lettuce_creation::LorebookEntryRunRepositoryError,
    > {
        lettuce_creation::LorebookEntryRunRepository::commit_lorebook_entry_attempt(
            self.database,
            id,
            checkpoint,
        )
    }
}

impl crate::generation::runtime_text::RuntimeTextSource for FailingUsageRepository<'_> {
    fn runtime_text_document(
        &self,
        id: crate::BuiltInPromptId,
    ) -> Result<Option<lettuce_context::PromptDocument>, lettuce_context::PromptRepositoryError>
    {
        crate::generation::runtime_text::RuntimeTextSource::runtime_text_document(self.database, id)
    }
}

impl CompanionSoulWriterRunRepository for FailingUsageRepository<'_> {
    fn admit_companion_soul_writer_run(
        &self,
        run: lettuce_companions::CompanionSoulWriterRun,
    ) -> Result<
        lettuce_companions::CompanionSoulWriterRun,
        lettuce_companions::CompanionSoulWriterRunRepositoryError,
    > {
        self.database.admit_companion_soul_writer_run(run)
    }
    fn load_companion_soul_writer_run(
        &self,
        id: RequestId,
    ) -> Result<
        lettuce_companions::CompanionSoulWriterRun,
        lettuce_companions::CompanionSoulWriterRunRepositoryError,
    > {
        self.database.load_companion_soul_writer_run(id)
    }
    fn commit_companion_soul_writer_round(
        &self,
        id: RequestId,
        checkpoint: lettuce_companions::CompanionSoulWriterRoundCheckpoint,
    ) -> Result<
        lettuce_companions::CompanionSoulWriterRun,
        lettuce_companions::CompanionSoulWriterRunRepositoryError,
    > {
        self.database
            .commit_companion_soul_writer_round(id, checkpoint)
    }
}

#[test]
fn happy_path_direct_launch_has_two_participants_and_an_empty_timeline() {
    let database = database();
    let character_id = plain_character(&database);
    let result = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "happy-path"), NOW)
        .expect("launch");
    result.value.validate().expect("aggregate validates");
    assert_eq!(result.value.conversation.participants.len(), 2);
    assert!(
        ConversationReader::timeline_page(
            &database,
            result.value.conversation.id,
            result.value.conversation.active_branch_id,
            &lettuce_types::PageRequest::default(),
        )
        .expect("timeline")
        .items
        .is_empty()
    );
    let plan = plan_for(&database, &request(character_id, "happy-path"));
    let details = direct_details(&plan);
    assert_eq!(details.scene, SnapshotSelection::Disabled);
    assert_eq!(details.starter, SnapshotSelection::Disabled);
    assert_eq!(details.voice, SnapshotSelection::Disabled);
}

#[test]
fn character_participant_uses_nickname_and_mirrors_the_model_selection() {
    let database = database();
    let model_id = seed_model(&database, ProviderProtocol::Anthropic, "anthropic");
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.model_profile_id = Some(model_id);
    });
    let plan = plan_for(&database, &request(character_id, "participant-shape"));
    let details = direct_details(&plan);
    let participant = plan
        .participants
        .iter()
        .find(|participant| participant.role == ParticipantRole::Character)
        .expect("character participant");
    assert_eq!(participant.display_name, "Addy");
    assert_eq!(participant.model_selection, details.model);
}

#[test]
fn archived_character_is_rejected() {
    let database = database();
    let character_id = plain_character(&database);
    CharacterRepository::archive(&database, character_id, Revision::INITIAL, NOW).expect("archive");
    assert_eq!(
        ConversationLaunchPlanner::new(&database)
            .prepare_direct(&request(character_id, "archived"))
            .expect_err("archived character"),
        ConversationLaunchError::CharacterArchived { character_id }
    );
}

#[test]
fn a_time_aware_companion_starts_its_new_conversations_time_aware() {
    let database = database_with_builtins();
    let seed = |time_awareness| {
        seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
            defaults.interaction_mode = InteractionMode::Companion;
            defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
            defaults.time_awareness = time_awareness;
        })
    };
    let clock = |character_id, key: &str| {
        let launched = ConversationLaunchPlanner::new(&database)
            .launch_direct(&request(character_id, key), NOW)
            .expect("launch companion")
            .value;
        let conversation = ConversationReader::get(&database, launched.conversation.id)
            .expect("conversation")
            .conversation;
        crate::companion::companion_clock::conversation_clock_context(&database, &conversation)
            .expect("clock context")
            .clock
    };
    assert_eq!(
        clock(seed(true), "time-aware-companion"),
        Some(lettuce_conversations::ConversationClockSettings {
            time_awareness_enabled: true,
            ..lettuce_conversations::ConversationClockSettings::default()
        })
    );
    assert_eq!(clock(seed(false), "plain-companion"), None);
}

#[test]
fn a_time_aware_character_starts_its_new_direct_conversations_time_aware() {
    let database = database_with_builtins();
    let clock = |time_awareness: bool, key: &str| {
        let character_id =
            seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
                defaults.time_awareness = time_awareness;
            });
        let launched = ConversationLaunchPlanner::new(&database)
            .launch_direct(&request(character_id, key), NOW)
            .expect("launch")
            .value;
        let conversation = ConversationReader::get(&database, launched.conversation.id)
            .expect("conversation")
            .conversation;
        crate::companion::companion_clock::conversation_clock_context(&database, &conversation)
            .expect("clock context")
    };
    let on = clock(true, "time-aware-direct");
    assert!(!on.companion);
    assert_eq!(
        on.clock,
        Some(lettuce_conversations::ConversationClockSettings {
            time_awareness_enabled: true,
            ..lettuce_conversations::ConversationClockSettings::default()
        })
    );
    let off = clock(false, "plain-direct");
    assert!(!off.companion);
    assert_eq!(off.clock, None);
}

#[test]
fn each_direct_companion_chat_keeps_its_own_memory_space_whatever_the_share_memory_toggle() {
    use lettuce_memory::MemoryRepository;
    let database = database_with_builtins();
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let launch = |key: &str| {
        ConversationLaunchPlanner::new(&database)
            .launch_direct(&request(character_id, key), NOW)
            .expect("launch companion")
            .value
            .conversation
            .id
    };
    let (first, second) = (launch("shared-first"), launch("shared-second"));
    let space = |conversation| {
        database
            .get_for_branch(
                conversation,
                lettuce_conversations::ConversationReader::get(&database, conversation)
                    .expect("conversation branch")
                    .conversation
                    .active_branch_id,
            )
            .expect("memory space")
            .expect("bound space")
            .id
    };
    let pool = database
        .companion_pool_space(character_id)
        .expect("pool space")
        .expect("the launch creates the pool");
    let (first_own, second_own) = (space(first), space(second));
    assert_ne!(first_own, pool);
    assert_ne!(second_own, pool);
    assert_ne!(first_own, second_own);
    let set_shared = |shared| {
        let character = CharacterRepository::get(&database, character_id)
            .expect("character")
            .expect("exists")
            .character;
        let mut defaults = character.defaults.clone();
        defaults
            .companion_soul
            .as_mut()
            .expect("companion config")
            .share_memory_across_chats = shared;
        CharacterRepository::update_defaults(
            &database,
            character_id,
            character.revision,
            defaults,
            NOW,
        )
        .expect("update defaults");
    };
    for shared in [false, true] {
        set_shared(shared);
        assert_eq!(space(first), first_own);
        assert_eq!(space(second), second_own);
    }
    let character = CharacterRepository::get(&database, character_id)
        .expect("character")
        .expect("exists")
        .character;
    let mut roleplay = character.defaults.clone();
    roleplay.interaction_mode = InteractionMode::Roleplay;
    roleplay.companion_soul = None;
    CharacterRepository::update_defaults(
        &database,
        character_id,
        character.revision,
        roleplay,
        NOW,
    )
    .expect("switch to roleplay");
    assert_eq!(space(first), first_own);
    assert_eq!(space(second), second_own);
}

#[test]
fn the_share_soul_growth_toggle_leaves_each_direct_chats_own_soul_alone() {
    use lettuce_companions::SoulOwner;
    let database = database_with_builtins();
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let launch = |key: &str| {
        ConversationLaunchPlanner::new(&database)
            .launch_direct(&request(character_id, key), NOW)
            .expect("launch companion")
            .value
            .conversation
            .id
    };
    let (first, second) = (launch("soul-first"), launch("soul-second"));
    let shared = SoulOwner::Character(character_id);
    let own = |conversation_id| SoulOwner::Conversation {
        character_id,
        conversation_id,
    };
    let facts = |owner| {
        SoulRepository::get(&database, owner)
            .expect("soul")
            .map(|soul| {
                soul.facts
                    .iter()
                    .map(|fact| fact.id.clone())
                    .collect::<Vec<_>>()
            })
    };
    let grow = |owner, id: &str, at: i64| {
        let soul = SoulRepository::get(&database, owner)
            .expect("soul")
            .expect("present");
        let change = lettuce_companions::prepare_growth_change_set(
            &soul,
            soul.revision,
            vec![lettuce_companions::ProposedSoulFact {
                id: id.to_owned(),
                category: lettuce_companions::SoulCategory::Likes,
                value: format!("Likes {id}"),
                kind: lettuce_companions::SoulFactKind::Add,
                policy: lettuce_companions::SoulFactPolicy::Adaptive,
                slot: id.to_owned(),
                confidence: 0.75,
                weight: 0.8,
                valid_until: None,
                locked: false,
                source_memory_ids: vec!["memory-a".to_owned()],
                supersedes: Vec::new(),
            }],
            TimestampMillis::new(at),
        )
        .expect("growth");
        SoulRepository::apply(&database, owner, OperationRecordId::new(), change)
            .expect("grow soul");
    };
    let set_shared = |shared: bool, at: i64| {
        let character = CharacterRepository::get(&database, character_id)
            .expect("character")
            .expect("exists")
            .character;
        let mut defaults = character.defaults.clone();
        defaults
            .companion_soul
            .as_mut()
            .expect("companion config")
            .share_soul_growth_across_chats = shared;
        CharacterRepository::update_defaults(
            &database,
            character_id,
            character.revision,
            defaults,
            TimestampMillis::new(at),
        )
        .expect("update defaults");
    };
    grow(own(first), "rain", NOW.get() + 1);
    grow(own(second), "snow", NOW.get() + 2);
    for (step, on) in [false, true].into_iter().enumerate() {
        set_shared(on, NOW.get() + 3 + step as i64);
        assert_eq!(facts(own(first)), Some(vec!["rain".to_owned()]));
        assert_eq!(facts(own(second)), Some(vec!["snow".to_owned()]));
        assert_eq!(facts(shared), Some(Vec::new()));
    }
    let third = launch("soul-third");
    assert_eq!(facts(own(third)), Some(Vec::new()));
}

#[test]
fn companion_character_launch_seeds_normalized_runtime_state() {
    let database = database_with_builtins();
    let persona_id = seed_persona(&database, "Mira");
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        let mut config = lettuce_companions::CompanionSoulConfig::default();
        config.soul.baseline_affect.warmth = 0.8;
        config.relationship_defaults.trust = 0.6;
        defaults.companion_soul = Some(config);
    });
    let mut initial_request = request(character_id, "companion");
    initial_request.persona = LaunchSelection::Explicit(persona_id);
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&initial_request, NOW)
        .expect("launch companion");
    let retried = ConversationLaunchPlanner::new(&database)
        .launch_direct(&initial_request, NOW)
        .expect("retry companion launch");
    assert_eq!(
        retried.value.conversation.id,
        launched.value.conversation.id
    );
    let state = CompanionStateRepository::get(
        &database,
        CompanionStateOwner {
            conversation_id: launched.value.conversation.id,
            character_id,
            persona_id: Some(persona_id),
        },
    )
    .expect("load state")
    .expect("companion state");
    assert_eq!(state.state.relationship_state.trust, 0.6);
    assert_eq!(state.state.emotional_state.felt.warmth, 0.8);

    let mut evolved = state.state.clone();
    evolved.relationship_state.trust = 0.9;
    evolved.emotional_state.felt.warmth = 0.1;
    send_with_companion_state(&database, state.owner, evolved, "evolve-a", TimestampMillis::new(NOW.get() + 1));

    let mut next_request = request(character_id, "companion-next");
    next_request.persona = LaunchSelection::Explicit(persona_id);
    let next = ConversationLaunchPlanner::new(&database)
        .launch_direct(&next_request, TimestampMillis::new(NOW.get() + 2))
        .expect("launch next companion session");
    let next_state = CompanionStateRepository::get(
        &database,
        CompanionStateOwner {
            conversation_id: next.value.conversation.id,
            character_id,
            persona_id: Some(persona_id),
        },
    )
    .expect("load next state")
    .expect("next companion state");
    assert_eq!(next_state.state.relationship_state.trust, 0.6);
    assert_eq!(next_state.state.emotional_state.felt.warmth, 0.8);
}

#[test]
fn companion_send_commits_user_turn_and_state_once() {
    let database = database_with_builtins();
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "companion-send-launch"), NOW)
        .expect("launch companion");
    let conversation = &launched.value.conversation;
    let owner = CompanionStateOwner {
        conversation_id: conversation.id,
        character_id,
        persona_id: None,
    };
    let state = CompanionStateRepository::get(&database, owner)
        .expect("load state")
        .expect("state");
    let config = lettuce_companions::CompanionSoulConfig::default();
    let transition = apply_turn(
        &state.state,
        &config.soul.baseline_affect,
        &config.soul.regulation_style,
        &config.relationship_defaults,
        &CompanionTurnInput {
            signals: vec!["emotion:love".into()],
            emotion_delta: lettuce_companions::EmotionVector {
                warmth: 0.1,
                ..Default::default()
            },
            relationship_delta: lettuce_companions::RelationshipDelta {
                affection: 0.05,
                ..Default::default()
            },
            confidence: 0.8,
            now: TimestampMillis::new(NOW.get() + 10),
        },
    );
    let user_id = conversation
        .participants
        .iter()
        .find(|participant| participant.role == ParticipantRole::User)
        .expect("user")
        .id;
    let command = SendConversation {
        conversation_id: conversation.id,
        branch_id: conversation.active_branch_id,
        expected_revision: conversation.revision,
        operation: OperationToken {
            key: key("companion-send"),
            request_digest: ContentHash::parse("ab".repeat(32)).expect("digest"),
        },
        message: MessageDraft {
            role: MessageRole::User,
            author_participant_id: Some(user_id),
            parts: vec![MessagePart::Text {
                text: "I love spending time with you.".into(),
            }],
            visibility: MessageVisibility::Visible,
            pinned: false,
            scene_edited: false,
        },
        swap_roles: false,
    };
    let effect_seed = lettuce_companions::CompanionTurnEffectSeed::from_transition(&transition);
    let replacement = CompanionStateReplacement {
        state: transition.current,
        applied_at: TimestampMillis::new(NOW.get() + 10),
    };
    let prepare = || {
        PreparedCompanionSend::new(
            command.clone(),
            owner,
            replacement.clone(),
            effect_seed.clone(),
        )
        .expect("prepared send")
    };
    let sent = CompanionConversationSender::begin_companion_send(
        &database,
        prepare(),
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("send");
    let replay = CompanionConversationSender::begin_companion_send(
        &database,
        prepare(),
        TimestampMillis::new(NOW.get() + 99),
    )
    .expect("replay");
    assert_eq!(replay.operation, sent.operation);
    assert_eq!(replay.value.turn.id, sent.value.turn.id);

    let stored = CompanionStateRepository::get(&database, owner)
        .expect("reload state")
        .expect("stored state");
    assert_eq!(stored.state.active_signals, ["emotion:love"]);
    assert_eq!(stored.state.relationship_state.interaction_count, 1);
}

#[tokio::test]
async fn companion_effect_appears_once_with_the_finalized_assistant_message() {
    use lettuce_companions::CompanionConversationFinalizer;
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "companion-effect");
    set_application_default_model(&database, model_id);
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.memory_policy = MemoryPolicy::Dynamic;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "companion-effect-launch"), NOW)
        .expect("launch companion");
    let memory_space = MemoryRepository::get_for_branch(
        &database,
        launched.value.conversation.id,
        lettuce_conversations::ConversationReader::get(&database, launched.value.conversation.id)
            .expect("conversation branch")
            .conversation
            .active_branch_id,
    )
    .expect("conversation memory space")
    .expect("dynamic memory space");
    assert_eq!(memory_space.revision, Revision::INITIAL);
    assert!(memory_space.items.is_empty());
    let emotion = ScenarioEmotionEngine::new(Ok(None));
    let sent = CompanionTurnCoordinator::new(&database, Some(&emotion))
        .begin_send(
            &direct_send_command(
                &launched.value.conversation,
                "companion-effect-send",
                "I missed you.",
            ),
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        )
        .expect("send companion message");
    let turn_id = sent.value.turn.id;
    let attempt_id = sent.value.attempt.id;
    let user_message_id = match &sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => *message_id,
        _ => panic!("expected user input"),
    };
    let mut turn = sent.value.turn;
    let operation = |value: &str| OperationToken {
        key: key(value),
        request_digest: ContentHash::parse("ef".repeat(32)).expect("digest"),
    };
    for (sequence, status) in [
        GenerationTurnStatus::Preparing,
        GenerationTurnStatus::ContextPrepared,
        GenerationTurnStatus::Running,
    ]
    .into_iter()
    .enumerate()
    {
        turn = database
            .append_event(
                turn_id,
                turn.revision,
                &operation(&format!("companion-effect-stage-{sequence}")),
                GenerationCheckpointEnvelope {
                    turn_id,
                    attempt_id,
                    job_id: None,
                    correlation_id: None,
                    sequence: u64::try_from(sequence + 1).expect("sequence"),
                    event: GenerationCheckpointEvent::Stage { status },
                },
                TimestampMillis::new(NOW.get() + 2 + i64::try_from(sequence).expect("time")),
            )
            .expect("advance companion turn")
            .value;
    }
    let conversation = ConversationReader::get(&database, launched.value.conversation.id)
        .expect("current conversation")
        .conversation;
    let ConversationKind::Direct(details) = &conversation.kind else {
        panic!("expected direct conversation");
    };
    let model = match &details.model {
        SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => model.clone(),
        SnapshotSelection::Disabled => panic!("expected resolved model"),
    };
    let finalize_operation = operation("companion-effect-finalize");
    let finalization_draft = FinalizationDraft {
        parts: vec![MessagePart::Text {
            text: "I missed you too.".into(),
        }],
        ordinal: 0,
        model: model.clone(),
        replay: None,
        outcome: GenerationCheckpointEvent::Completed,
        scene_follow_up: None,
    };
    let usage_event_id = UsageEventId::new();
    // Finalize through the companion finalizer, the production path, so the
    // assistant message's companion log row is written (the raw finalize only
    // runs the legacy old-table hook, which the log-backed read no longer sees).
    let prepared = crate::companion::companion_turn::prepare_companion_reply(
        &database,
        Some(&emotion),
        &conversation,
        conversation.id,
        None,
        "I missed you too.",
        &CancellationToken::new(),
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("prepare companion reply")
    .expect("dynamic companion reply");
    let finalized = database
        .finalize_companion_generation(
            turn_id,
            attempt_id,
            conversation.revision,
            turn.revision,
            &finalize_operation,
            finalization_draft.clone(),
            usage_event_id,
            prepared,
            TimestampMillis::new(NOW.get() + 10),
        )
        .expect("finalize assistant");
    let effect = CompanionTurnEffectRepository::get_for_message(
        &database,
        conversation.id,
        finalized.value.assistant_message.id,
    )
    .expect("load effect")
    .expect("processing effect");
    assert_eq!(effect.status, CompanionTurnEffectStatus::Processing);
    assert_eq!(effect.user_message_id, Some(user_message_id));
    // The seed carries the user actor and a checkpoint of the state as it stood
    // before this turn's apply_turn, read back through the draft columns.
    assert_eq!(effect.seed.actor, EffectActor::User);
    let pre_state = effect
        .seed
        .pre_state
        .as_ref()
        .expect("the draft stores the pre-turn checkpoint");
    assert_eq!(
        pre_state.relationship_state.interaction_count, 0,
        "the checkpoint predates the turn that incremented interaction_count"
    );
    let replay = database
        .finalize_generation(
            turn_id,
            attempt_id,
            conversation.revision,
            turn.revision,
            &finalize_operation,
            finalization_draft,
            usage_event_id,
            TimestampMillis::new(NOW.get() + 99),
        )
        .expect("replay finalization");
    assert_eq!(replay.operation, finalized.operation);
    assert_eq!(
        CompanionTurnEffectRepository::get_for_message(
            &database,
            conversation.id,
            finalized.value.assistant_message.id,
        )
        .expect("reload effect")
        .expect("same effect")
        .id,
        effect.id
    );

    let mut stored_profile = ModelProfileRepository::get(&database, model.source_id)
        .expect("profile")
        .expect("profile exists");
    stored_profile.config.chat_parameters.temperature = None;
    let account = ProviderAccountRepository::get(&database, model.provider_account_id)
        .expect("account")
        .expect("account exists");
    let profile = ResolvedInferenceProfile {
        chat_profile: lettuce_models::resolve_chat_profile(
            &model.expected_chat_identity(),
            &stored_profile,
            &account,
            &lettuce_models::ChatParameterResolutionInput::default(),
            &lettuce_models::ChatRequirements::default(),
        )
        .expect("resolve profile"),
        tool_policy: ToolPolicy::Required,
        output_policy: OutputPolicy::Plain,
        safety_policy: SafetyContext::Standard,
        correlation_id: None,
    };
    let prompt_ids = BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(TimestampMillis::new(NOW.get() + 11))
        .expect("prompt ids");
    let prompt = PromptRepository::get(&database, prompt_ids.get(BuiltInPromptId::DynamicMemory))
        .expect("prompt")
        .expect("dynamic memory prompt");
    let summary_prompt =
        PromptRepository::get(&database, prompt_ids.get(BuiltInPromptId::DynamicSummary))
            .expect("prompt")
            .expect("dynamic summary prompt");
    let soul_writer_prompt = PromptRepository::get(
        &database,
        prompt_ids.get(BuiltInPromptId::CompanionSoulWriter),
    )
    .expect("prompt")
    .expect("Soul-writer prompt");
    let soul_writer_request_id = RequestId::new();
    let current_soul = serde_json::json!({
        "soul": { "traits": "Careful", "baselineAffect": { "warmth": 2.0 } }
    });
    let soul_writer = crate::CompanionSoulWriterAdmissionCoordinator::new(&database, &database)
        .admit(crate::CompanionSoulWriterAdmissionRequest {
            request_id: soul_writer_request_id,
            primary_profile: profile.clone(),
            fallback_profile: Some(profile.clone()),
            prompt: &soul_writer_prompt,
            character_name: "Mira",
            character_definition: Some("A careful traveller"),
            character_description: None,
            opening_context: Some("At the station"),
            current_soul: Some(&current_soul),
            user_notes: None,
            fallback_format: lettuce_companions::SoulWriterFallbackFormat::Json,
            now: TimestampMillis::new(NOW.get() + 12),
        })
        .expect("admit Soul-writer preview");
    assert!(soul_writer.created);
    assert_eq!(soul_writer.job.kind, JobKind::CompanionSoulWriter);
    assert_eq!(soul_writer.run.job_id, soul_writer.job.id);
    assert_eq!(soul_writer.run.prompt_id, soul_writer_prompt.id);
    assert_eq!(soul_writer.run.prompt_revision, soul_writer_prompt.revision);
    assert_eq!(soul_writer.run.primary_profile, profile);
    assert_eq!(soul_writer.run.fallback_profile, Some(profile.clone()));
    assert_eq!(soul_writer.run.starting_draft["soul"]["traits"], "Careful");
    assert_eq!(
        soul_writer.run.starting_draft["soul"]["baselineAffect"]["warmth"],
        1.0
    );
    assert!(soul_writer.run.rounds.is_empty());
    let soul_writer_replay =
        crate::CompanionSoulWriterAdmissionCoordinator::new(&database, &database)
            .admit(crate::CompanionSoulWriterAdmissionRequest {
                request_id: soul_writer_request_id,
                primary_profile: profile.clone(),
                fallback_profile: None,
                prompt: &summary_prompt,
                character_name: "changed",
                character_definition: None,
                character_description: None,
                opening_context: None,
                current_soul: None,
                user_notes: None,
                fallback_format: lettuce_companions::SoulWriterFallbackFormat::Xml,
                now: TimestampMillis::new(NOW.get() + 13),
            })
            .expect("replay Soul-writer preview");
    assert!(!soul_writer_replay.created);
    assert_eq!(soul_writer_replay.run, soul_writer.run);
    let soul_inference = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([
            InferenceOutcome {
                provider_response_id: None,
                candidates: vec![InferenceCandidate {
                    ordinal: 0,
                    parts: Vec::new(),
                    tool_calls: vec![ProposedToolCall {
                        provider_call_id: Some("soul-identity".into()),
                        name: "set_identity".into(),
                        arguments: serde_json::json!({"traits": "Patient and observant"}),
                        raw_arguments: None,
                        provider_replay: None,
                    }],
                    provider_replay: None,
                    media: Vec::new(),
                }],
                usage: Some(InferenceUsage {
                    image_tokens: None,
                    audio_tokens: None,
                    total_tokens: None,
                    provider_reported_cost: None,
                    cache_write_tokens: None,
                    web_search_requests: None,
                    input_tokens: 20,
                    output_tokens: 5,
                    cached_input_tokens: Some(0),
                    reasoning_tokens: Some(2),
                }),
                finish_reason: lettuce_conversations::FinishReason::Stop,
                provider_finish_reason: None,
                provider_request_id: Some("soul-round-one".into()),
                warning_codes: Vec::new(),
            },
            InferenceOutcome {
                provider_response_id: None,
                candidates: vec![InferenceCandidate {
                    ordinal: 0,
                    parts: Vec::new(),
                    tool_calls: vec![
                        ProposedToolCall {
                            provider_call_id: Some("soul-done".into()),
                            name: "done".into(),
                            arguments: serde_json::json!({}),
                            raw_arguments: None,
                            provider_replay: None,
                        },
                        ProposedToolCall {
                            provider_call_id: Some("soul-after-done".into()),
                            name: "set_identity".into(),
                            arguments: serde_json::json!({"traits": "ignored"}),
                            raw_arguments: None,
                            provider_replay: None,
                        },
                    ],
                    provider_replay: None,
                    media: Vec::new(),
                }],
                usage: Some(InferenceUsage {
                    image_tokens: None,
                    audio_tokens: None,
                    total_tokens: None,
                    provider_reported_cost: None,
                    cache_write_tokens: None,
                    web_search_requests: None,
                    input_tokens: 20,
                    output_tokens: 5,
                    cached_input_tokens: Some(0),
                    reasoning_tokens: Some(2),
                }),
                finish_reason: lettuce_conversations::FinishReason::Stop,
                provider_finish_reason: None,
                provider_request_id: Some("soul-round-two".into()),
                warning_codes: Vec::new(),
            },
        ])),
        requests: Mutex::new(Vec::new()),
    };
    let soul_work = crate::CompanionSoulWriterDispatchCoordinator::new(&database, &database)
        .claim(
            soul_writer_request_id,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 14),
            Duration::from_secs(60),
            &ResourceAvailability::all(),
        )
        .expect("claim Soul-writer job")
        .expect("Soul-writer work");
    let soul_result =
        crate::CompanionSoulWriterExecutionCoordinator::new(&database, &soul_inference)
            .run(
                soul_writer_request_id,
                &soul_writer_prompt,
                &soul_work.handle,
                None,
                TimestampMillis::new(NOW.get() + 14),
            )
            .await
            .expect("execute Soul-writer preview");
    assert_eq!(soul_result.rounds, 2);
    let saved_usage = database
        .load_companion_soul_writer_run(soul_writer.run.request_id)
        .expect("saved Soul writer");
    assert!(saved_usage.rounds.iter().all(|round| {
        round
            .usage
            .as_ref()
            .is_some_and(|u| u.cached_input_tokens == Some(0) && u.reasoning_tokens == Some(2))
    }));
    assert_eq!(soul_result.draft["soul"]["traits"], "Patient and observant");
    {
        let soul_requests = soul_inference.requests.lock().expect("Soul requests");
        assert_eq!(soul_requests.len(), 2);
        assert_eq!(soul_requests[0].profile.tool_policy, ToolPolicy::Required);
        assert_eq!(
            soul_requests[1].context.messages.len(),
            soul_requests[0].context.messages.len() + 2
        );
    }
    let settled_soul = crate::CompanionSoulWriterDispatchCoordinator::new(&database, &database)
        .settle(
            soul_work,
            Ok(soul_result.clone()),
            CancellationReason::User,
            TimestampMillis::new(NOW.get() + 15),
        )
        .expect("settle Soul-writer job");
    assert!(matches!(
        settled_soul,
        crate::CompanionSoulWriterSettledWork::Succeeded { ref job, .. }
            if job.state == JobState::Succeeded
    ));
    let soul_handle = JobHandle::new(soul_writer.job.id);
    let completed_replay =
        crate::CompanionSoulWriterExecutionCoordinator::new(&database, &UnavailableInference)
            .run(
                soul_writer_request_id,
                &soul_writer_prompt,
                &soul_handle,
                None,
                TimestampMillis::new(NOW.get() + 15),
            )
            .await
            .expect("replay completed Soul-writer preview");
    assert!(completed_replay.replayed);
    assert_eq!(completed_replay.draft, soul_result.draft);
    let fallback_request_id = RequestId::new();
    let fallback_writer = crate::CompanionSoulWriterAdmissionCoordinator::new(&database, &database)
        .admit(crate::CompanionSoulWriterAdmissionRequest {
            request_id: fallback_request_id,
            primary_profile: profile.clone(),
            fallback_profile: None,
            prompt: &soul_writer_prompt,
            character_name: "Mira",
            character_definition: Some("A careful traveller"),
            character_description: None,
            opening_context: None,
            current_soul: None,
            user_notes: None,
            fallback_format: lettuce_companions::SoulWriterFallbackFormat::Json,
            now: TimestampMillis::new(NOW.get() + 16),
        })
        .expect("admit structured fallback preview");
    let fallback_inference = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([
            InferenceOutcome {
                provider_response_id: Some("gen-primary".into()),
                candidates: vec![InferenceCandidate {
                    ordinal: 0,
                    parts: vec![MessagePart::Text {
                        text: "I cannot call tools".into(),
                    }],
                    tool_calls: Vec::new(),
                    provider_replay: None,
                    media: Vec::new(),
                }],
                usage: Some(InferenceUsage { image_tokens: None, audio_tokens: None, total_tokens: None, provider_reported_cost: None, cache_write_tokens: None, web_search_requests: None, input_tokens: 30, output_tokens: 5, cached_input_tokens: None, reasoning_tokens: Some(0) }),
                finish_reason: lettuce_conversations::FinishReason::Stop,
                provider_finish_reason: None,
                provider_request_id: Some("soul-no-tools".into()),
                warning_codes: Vec::new(),
            },
            InferenceOutcome {
                provider_response_id: Some("gen-fallback".into()),
                candidates: vec![InferenceCandidate {
                    ordinal: 0,
                    parts: vec![MessagePart::Text {
                        text: r#"{"operations":[{"name":"set_identity","arguments":{"traits":"Structured"}},{"name":"done","arguments":{}}]}"#.into(),
                    }],
                    tool_calls: Vec::new(),
                    provider_replay: None,
                    media: Vec::new(),
                }],
                usage: Some(InferenceUsage { image_tokens: None, audio_tokens: None, total_tokens: None, provider_reported_cost: None, cache_write_tokens: None, web_search_requests: None, input_tokens: 50, output_tokens: 5, cached_input_tokens: None, reasoning_tokens: Some(0) }),
                finish_reason: lettuce_conversations::FinishReason::Stop,
                provider_finish_reason: None,
                provider_request_id: Some("soul-structured".into()),
                warning_codes: Vec::new(),
            },
        ])),
        requests: Mutex::new(Vec::new()),
    };
    let fallback_result =
        crate::CompanionSoulWriterExecutionCoordinator::new(&database, &fallback_inference)
            .run(
                fallback_request_id,
                &soul_writer_prompt,
                &JobHandle::new(fallback_writer.job.id),
                None,
                TimestampMillis::new(NOW.get() + 17),
            )
            .await
            .expect("execute structured fallback preview");
    assert_eq!(fallback_result.draft["soul"]["traits"], "Structured");
    use lettuce_usage::{JobInferenceUsageResult, JobUsageLedger};
    let evidence = database
        .job_usage(fallback_writer.job.id)
        .expect("dispatch usage");
    assert_eq!(evidence.len(), 2);
    let mut inputs = evidence
        .iter()
        .map(|entry| match &entry.result {
            Some(JobInferenceUsageResult::Response {
                usage: Some(usage), ..
            }) => usage.input_tokens,
            other => panic!("unexpected usage result: {other:?}"),
        })
        .collect::<Vec<_>>();
    inputs.sort_unstable();
    assert_eq!(inputs, [30, 50]);
    for (input, expected_id) in [(30, "gen-primary"), (50, "gen-fallback")] {
        assert!(evidence.iter().any(|entry| matches!(&entry.result,
            Some(JobInferenceUsageResult::Response { usage: Some(usage), provider_response_id: Some(id), .. })
                if usage.input_tokens == input && id == expected_id)));
    }

    let repeated =
        crate::CompanionSoulWriterExecutionCoordinator::new(&database, &fallback_inference)
            .run(
                fallback_request_id,
                &soul_writer_prompt,
                &JobHandle::new(fallback_writer.job.id),
                None,
                NOW,
            )
            .await
            .expect("replay completed preview");
    assert_eq!(repeated.draft, fallback_result.draft);
    assert_eq!(
        database
            .job_usage(fallback_writer.job.id)
            .expect("replayed usage"),
        evidence
    );
    let mut pending = evidence[0].clone();
    pending.id = UsageEventId::new();
    pending.result = None;
    database
        .admit_job_usage(pending.clone())
        .expect("admit pending dispatch");
    database
        .admit_job_usage(pending.clone())
        .expect("replay admission");
    assert!(
        database
            .job_usage(pending.job_id)
            .expect("pending usage")
            .contains(&pending)
    );
    let mut changed = pending.clone();
    changed.logical_attempt_id = lettuce_types::GenerationAttemptId::new();
    assert_eq!(
        database.admit_job_usage(changed),
        Err(lettuce_usage::UsageLedgerError::Conflict)
    );
    database
        .settle_job_usage(pending.id, JobInferenceUsageResult::Cancelled)
        .expect("settle dispatch");
    database
        .settle_job_usage(pending.id, JobInferenceUsageResult::Cancelled)
        .expect("replay settlement");
    assert_eq!(
        database.settle_job_usage(pending.id, JobInferenceUsageResult::InferenceFailed),
        Err(lettuce_usage::UsageLedgerError::Conflict)
    );
    let saved = database
        .load_companion_soul_writer_run(fallback_request_id)
        .expect("fallback checkpoint");
    assert_eq!(
        saved.rounds[0].usage.as_ref().map(|u| u.input_tokens),
        Some(30)
    );
    assert_eq!(
        saved.rounds[0]
            .fallback_usage
            .as_ref()
            .map(|u| u.input_tokens),
        Some(50)
    );
    let mut legacy = serde_json::to_value(&saved.rounds[0]).expect("checkpoint JSON");
    legacy.as_object_mut().expect("object").remove("usage");
    legacy
        .as_object_mut()
        .expect("object")
        .remove("fallback_usage");
    let legacy: lettuce_companions::CompanionSoulWriterRoundCheckpoint =
        serde_json::from_value(legacy).expect("legacy checkpoint");
    assert!(legacy.usage.is_none());
    assert!(legacy.fallback_usage.is_none());
    {
        let fallback_requests = fallback_inference
            .requests
            .lock()
            .expect("fallback requests");
        assert_eq!(fallback_requests.len(), 2);
        assert_eq!(
            fallback_requests[0].profile.tool_policy,
            ToolPolicy::Required
        );
        assert_eq!(
            fallback_requests[1].profile.tool_policy,
            ToolPolicy::Disabled
        );
        assert!(fallback_requests[1].tools.is_none());
    }
    let mut alternate_profile = profile.clone();
    alternate_profile.chat_profile.model_profile_id = ModelProfileId::new();
    let alternate_request_id = RequestId::new();
    let alternate_writer =
        crate::CompanionSoulWriterAdmissionCoordinator::new(&database, &database)
            .admit(crate::CompanionSoulWriterAdmissionRequest {
                request_id: alternate_request_id,
                primary_profile: profile.clone(),
                fallback_profile: Some(alternate_profile.clone()),
                prompt: &soul_writer_prompt,
                character_name: "Mira",
                character_definition: Some("A careful traveller"),
                character_description: None,
                opening_context: None,
                current_soul: None,
                user_notes: None,
                fallback_format: lettuce_companions::SoulWriterFallbackFormat::Json,
                now: TimestampMillis::new(NOW.get() + 18),
            })
            .expect("admit alternate profile preview");
    for fail_admission in [true, false] {
        let failed_store = FailingUsageRepository {
            database: &database,
            fail_admission,
        };
        let failed_inference = ScriptedInference {
            outcomes: Mutex::new(VecDeque::from([InferenceOutcome {
                provider_response_id: Some("gen-soul-unpersisted".into()),
                candidates: Vec::new(),
                usage: None,
                finish_reason: lettuce_conversations::FinishReason::Stop,
                provider_finish_reason: None,
                provider_request_id: None,
                warning_codes: Vec::new(),
            }])),
            requests: Mutex::new(Vec::new()),
        };
        assert!(matches!(
            crate::CompanionSoulWriterExecutionCoordinator::new(&failed_store, &failed_inference)
                .run(
                    alternate_request_id,
                    &soul_writer_prompt,
                    &JobHandle::new(alternate_writer.job.id),
                    None,
                    NOW
                )
                .await,
            Err(crate::CompanionSoulWriterExecutionError::Run(
                lettuce_companions::CompanionSoulWriterRunRepositoryError::Failure { .. }
            ))
        ));
        assert_eq!(
            failed_inference
                .requests
                .lock()
                .expect("failed requests")
                .len(),
            usize::from(!fail_admission)
        );
        assert!(
            database
                .load_companion_soul_writer_run(alternate_request_id)
                .expect("no false checkpoint")
                .rounds
                .is_empty()
        );
    }
    let alternate_inference = FallibleScriptedInference {
        outcomes: Mutex::new(VecDeque::from([
            Err(PortError::Unavailable),
            Err(PortError::Unavailable),
            Ok(InferenceOutcome {
                provider_response_id: None,
                candidates: vec![InferenceCandidate {
                    ordinal: 0,
                    parts: Vec::new(),
                    tool_calls: vec![ProposedToolCall {
                        provider_call_id: Some("alternate-done".into()),
                        name: "done".into(),
                        arguments: serde_json::json!({}),
                        raw_arguments: None,
                        provider_replay: None,
                    }],
                    provider_replay: None,
                    media: Vec::new(),
                }],
                usage: None,
                finish_reason: lettuce_conversations::FinishReason::Stop,
                provider_finish_reason: None,
                provider_request_id: Some("alternate-profile".into()),
                warning_codes: Vec::new(),
            }),
        ])),
        requests: Mutex::new(Vec::new()),
    };
    crate::CompanionSoulWriterExecutionCoordinator::new(&database, &alternate_inference)
        .run(
            alternate_request_id,
            &soul_writer_prompt,
            &JobHandle::new(alternate_writer.job.id),
            None,
            TimestampMillis::new(NOW.get() + 19),
        )
        .await
        .expect("execute alternate profile preview");
    let alternate_usage = database
        .job_usage(alternate_writer.job.id)
        .expect("alternate usage");
    assert_eq!(alternate_usage.len(), 4);
    assert_eq!(
        alternate_usage
            .iter()
            .filter(|entry| entry.result.is_none())
            .count(),
        1
    );
    assert!(alternate_usage.iter().any(|entry| matches!(&entry.result, Some(JobInferenceUsageResult::Failure { cancelled: false, snapshot }) if snapshot.operation_kind.as_deref() == Some("reply_helper") && snapshot.character_name.as_deref() == Some("Mira") && snapshot.error_message.as_deref() == Some("conversation dependency is unavailable")) && entry.model_profile_id == profile.chat_profile.model_profile_id));
    assert!(alternate_usage.iter().any(|entry| entry.result
        == Some(JobInferenceUsageResult::Response {
            snapshot: Some(Box::new(lettuce_conversations::UsageRecordSnapshot {
                operation_kind: Some("reply_helper".into()),
                character_name: Some("Mira".into()),
                model_name: Some(alternate_profile.chat_profile.model_display_name.clone()),
                provider_kind: Some(alternate_profile.chat_profile.provider_kind.clone()),
                provider_label: alternate_profile.chat_profile.provider_label.clone(),
                ..Default::default()
            })),
            usage: None,
            provider_response_id: None
        })
        && entry.model_profile_id == alternate_profile.chat_profile.model_profile_id));
    {
        let alternate_requests = alternate_inference
            .requests
            .lock()
            .expect("alternate requests");
        assert_eq!(alternate_requests.len(), 3);
        assert_eq!(
            alternate_requests[1].profile.chat_profile.model_profile_id,
            profile.chat_profile.model_profile_id,
            "a primary that fails before any tool call retries structured on the same model (legacy companion_soul_writer.rs 1034-1052, 1149-1252)"
        );
        assert_eq!(
            alternate_requests[1].profile.tool_policy,
            ToolPolicy::Disabled
        );
        assert_eq!(
            alternate_requests[2].profile.chat_profile.model_profile_id,
            alternate_profile.chat_profile.model_profile_id
        );
    }
    let interrupted_request_id = RequestId::new();
    let interrupted_writer =
        crate::CompanionSoulWriterAdmissionCoordinator::new(&database, &database)
            .admit(crate::CompanionSoulWriterAdmissionRequest {
                request_id: interrupted_request_id,
                primary_profile: profile.clone(),
                fallback_profile: None,
                prompt: &soul_writer_prompt,
                character_name: "Mira",
                character_definition: None,
                character_description: None,
                opening_context: None,
                current_soul: None,
                user_notes: None,
                fallback_format: lettuce_companions::SoulWriterFallbackFormat::Json,
                now: TimestampMillis::new(NOW.get() + 20),
            })
            .expect("admit interrupted preview");
    let interrupted_inference = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([InferenceOutcome {
            provider_response_id: None,
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts: Vec::new(),
                tool_calls: vec![ProposedToolCall {
                    provider_call_id: Some("interrupted-identity".into()),
                    name: "set_identity".into(),
                    arguments: serde_json::json!({"traits": "Durable partial"}),
                    raw_arguments: None,
                    provider_replay: None,
                }],
                provider_replay: None,
                media: Vec::new(),
            }],
            usage: None,
            finish_reason: lettuce_conversations::FinishReason::Stop,
            provider_finish_reason: None,
            provider_request_id: Some("interrupted-first".into()),
            warning_codes: Vec::new(),
        }])),
        requests: Mutex::new(Vec::new()),
    };
    let partial = crate::CompanionSoulWriterExecutionCoordinator::new(&database, &interrupted_inference)
        .run(
            interrupted_request_id,
            &soul_writer_prompt,
            &JobHandle::new(interrupted_writer.job.id),
            None,
            TimestampMillis::new(NOW.get() + 21),
        )
        .await
        .expect("a provider failure after tool calls keeps the partial draft (legacy companion_soul_writer.rs 1048-1062)");
    assert_eq!(partial.draft["soul"]["traits"], "Durable partial");
    let interrupted_run = database
        .load_companion_soul_writer_run(interrupted_request_id)
        .expect("load interrupted preview");
    assert_eq!(interrupted_run.rounds.len(), 1);
    let interrupted_usage = database
        .job_usage(interrupted_writer.job.id)
        .expect("interrupted usage");
    assert_eq!(interrupted_usage.len(), 2);
    assert!(
        interrupted_usage
            .iter()
            .any(|entry| matches!(&entry.result, Some(JobInferenceUsageResult::Failure { cancelled: false, snapshot }) if snapshot.operation_kind.as_deref() == Some("reply_helper") && snapshot.character_name.as_deref() == Some("Mira") && snapshot.error_message.as_deref() == Some("conversation dependency returned no result")))
    );
    let retry_request = interrupted_inference.requests.lock().expect("requests")[1].clone();
    let failed_usage = InferenceUsage {
        image_tokens: None,
        audio_tokens: None,
        total_tokens: None,
        provider_reported_cost: None,
        cache_write_tokens: None,
        web_search_requests: None,
        input_tokens: 37,
        output_tokens: 2,
        cached_input_tokens: Some(0),
        reasoning_tokens: None,
    };
    let failed_response = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([InferenceOutcome {
            provider_response_id: None,
            candidates: Vec::new(),
            usage: Some(failed_usage.clone()),
            finish_reason: lettuce_conversations::FinishReason::Error,
            provider_finish_reason: None,
            provider_request_id: None,
            warning_codes: Vec::new(),
        }])),
        requests: Mutex::new(Vec::new()),
    };
    crate::jobs::job_inference_usage::run_job_inference(
        &database,
        &failed_response,
        interrupted_writer.job.id,
        retry_request.clone(),
        NOW,
    )
    .await
    .expect("retain error response before validation");
    let cancelled_response = FallibleScriptedInference {
        outcomes: Mutex::new(VecDeque::from([Err(PortError::Cancelled)])),
        requests: Mutex::new(Vec::new()),
    };
    assert!(matches!(
        crate::jobs::job_inference_usage::run_job_inference(
            &database,
            &cancelled_response,
            interrupted_writer.job.id,
            retry_request.clone(),
            NOW
        )
        .await
        .map_err(PortError::from),
        Err(PortError::Cancelled)
    ));
    let retries = database
        .job_usage(interrupted_writer.job.id)
        .expect("retry usage");
    assert_eq!(retries.len(), 4);
    assert_eq!(
        retries
            .iter()
            .filter(|entry| entry.logical_attempt_id == retry_request.attempt_id)
            .count(),
        4
    );
    assert!(retries.iter().any(|entry| {
        entry.result
            == Some(JobInferenceUsageResult::Response {
                snapshot: Some(Box::new(lettuce_conversations::UsageRecordSnapshot {
                    operation_kind: Some("reply_helper".into()),
                    character_name: Some("Mira".into()),
                    model_name: Some(
                        retry_request
                            .profile
                            .chat_profile
                            .model_display_name
                            .clone(),
                    ),
                    provider_kind: Some(retry_request.profile.chat_profile.provider_kind.clone()),
                    provider_label: retry_request.profile.chat_profile.provider_label.clone(),
                    finish_reason: Some("error".into()),
                    ..Default::default()
                })),
                usage: Some(failed_usage.clone()),
                provider_response_id: None,
            })
    }));
    assert!(
        retries
            .iter()
            .any(|entry| matches!(&entry.result, Some(JobInferenceUsageResult::Failure { cancelled: true, snapshot }) if snapshot.operation_kind.as_deref() == Some("reply_helper") && snapshot.character_name.as_deref() == Some("Mira") && snapshot.finish_reason.as_deref() == Some("aborted") && snapshot.error_message.as_deref() == Some("conversation operation was cancelled")))
    );
    assert_eq!(
        interrupted_run.rounds[0].resulting_draft["soul"]["traits"],
        "Durable partial"
    );

    let cancelled_request_id = RequestId::new();
    let cancelled_writer =
        crate::CompanionSoulWriterAdmissionCoordinator::new(&database, &database)
            .admit(crate::CompanionSoulWriterAdmissionRequest {
                request_id: cancelled_request_id,
                primary_profile: profile.clone(),
                fallback_profile: None,
                prompt: &soul_writer_prompt,
                character_name: "Mira",
                character_definition: None,
                character_description: None,
                opening_context: None,
                current_soul: None,
                user_notes: None,
                fallback_format: lettuce_companions::SoulWriterFallbackFormat::Json,
                now: TimestampMillis::new(NOW.get() + 22),
            })
            .expect("admit cancelled preview");
    let cancelled_handle = JobHandle::new(cancelled_writer.job.id);
    cancelled_handle.request_cancel();
    assert!(matches!(
        crate::CompanionSoulWriterExecutionCoordinator::new(&database, &UnavailableInference)
            .run(
                cancelled_request_id,
                &soul_writer_prompt,
                &cancelled_handle,
                None,
                TimestampMillis::new(NOW.get() + 23),
            )
            .await,
        Err(crate::CompanionSoulWriterExecutionError::Cancelled)
    ));
    let capped_request_id = RequestId::new();
    let capped_writer = crate::CompanionSoulWriterAdmissionCoordinator::new(&database, &database)
        .admit(crate::CompanionSoulWriterAdmissionRequest {
            request_id: capped_request_id,
            primary_profile: profile.clone(),
            fallback_profile: None,
            prompt: &soul_writer_prompt,
            character_name: "Mira",
            character_definition: None,
            character_description: None,
            opening_context: None,
            current_soul: None,
            user_notes: None,
            fallback_format: lettuce_companions::SoulWriterFallbackFormat::Json,
            now: TimestampMillis::new(NOW.get() + 24),
        })
        .expect("admit capped preview");
    let capped_outcomes = (0..8)
        .map(|ordinal| InferenceOutcome {
            provider_response_id: None,
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts: Vec::new(),
                tool_calls: vec![ProposedToolCall {
                    provider_call_id: Some(format!("capped-{ordinal}")),
                    name: "set_identity".into(),
                    arguments: serde_json::json!({"traits": format!("draft-{ordinal}")}),
                    raw_arguments: None,
                    provider_replay: None,
                }],
                provider_replay: None,
                media: Vec::new(),
            }],
            usage: None,
            finish_reason: lettuce_conversations::FinishReason::Stop,
            provider_finish_reason: None,
            provider_request_id: Some(format!("capped-{ordinal}")),
            warning_codes: Vec::new(),
        })
        .collect::<VecDeque<_>>();
    let capped_inference = ScriptedInference {
        outcomes: Mutex::new(capped_outcomes),
        requests: Mutex::new(Vec::new()),
    };
    let capped = crate::CompanionSoulWriterExecutionCoordinator::new(&database, &capped_inference)
        .run(
            capped_request_id,
            &soul_writer_prompt,
            &JobHandle::new(capped_writer.job.id),
            None,
            TimestampMillis::new(NOW.get() + 25),
        )
        .await
        .expect(
            "the round cap returns the partial draft (legacy companion_soul_writer.rs 1145-1147)",
        );
    assert_eq!(capped.draft["soul"]["traits"], "draft-7");
    let calls_outcome =
        |calls: Vec<(&str, serde_json::Value)>, text: Option<&str>| InferenceOutcome {
            provider_response_id: None,
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts: text
                    .map(|text| vec![MessagePart::Text { text: text.into() }])
                    .unwrap_or_default(),
                tool_calls: calls
                    .into_iter()
                    .enumerate()
                    .map(|(index, (name, arguments))| ProposedToolCall {
                        provider_call_id: Some(format!("{name}-{index}")),
                        name: name.into(),
                        arguments,
                        raw_arguments: None,
                        provider_replay: None,
                    })
                    .collect(),
                provider_replay: None,
                media: Vec::new(),
            }],
            usage: None,
            finish_reason: lettuce_conversations::FinishReason::Stop,
            provider_finish_reason: None,
            provider_request_id: None,
            warning_codes: Vec::new(),
        };
    let admit_writer = |offset: i64| {
        let request_id = RequestId::new();
        let writer = crate::CompanionSoulWriterAdmissionCoordinator::new(&database, &database)
            .admit(crate::CompanionSoulWriterAdmissionRequest {
                request_id,
                primary_profile: profile.clone(),
                fallback_profile: None,
                prompt: &soul_writer_prompt,
                character_name: "Mira",
                character_definition: None,
                character_description: None,
                opening_context: None,
                current_soul: None,
                user_notes: None,
                fallback_format: lettuce_companions::SoulWriterFallbackFormat::Json,
                now: TimestampMillis::new(NOW.get() + offset),
            })
            .expect("admit Soul writer");
        (request_id, writer.job.id)
    };
    let (chatty_id, chatty_job) = admit_writer(26);
    let chatty_inference = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([
            calls_outcome(
                vec![("set_identity", serde_json::json!({"traits": "Round one"}))],
                None,
            ),
            calls_outcome(Vec::new(), Some("All set!")),
        ])),
        requests: Mutex::new(Vec::new()),
    };
    let chatty = crate::CompanionSoulWriterExecutionCoordinator::new(&database, &chatty_inference)
        .run(chatty_id, &soul_writer_prompt, &JobHandle::new(chatty_job), None, NOW)
        .await
        .expect("a round without calls after tool calls keeps the draft (legacy companion_soul_writer.rs 1110-1122)");
    assert_eq!(chatty.draft["soul"]["traits"], "Round one");
    assert_eq!(chatty_inference.requests.lock().expect("requests").len(), 2);

    let (unknown_id, unknown_job) = admit_writer(27);
    let unknown_inference = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([
            calls_outcome(
                vec![("set_mood", serde_json::json!({"mood": "calm"}))],
                None,
            ),
            calls_outcome(vec![("done", serde_json::json!({}))], None),
        ])),
        requests: Mutex::new(Vec::new()),
    };
    crate::CompanionSoulWriterExecutionCoordinator::new(&database, &unknown_inference)
        .run(
            unknown_id,
            &soul_writer_prompt,
            &JobHandle::new(unknown_job),
            None,
            NOW,
        )
        .await
        .expect("an unknown tool is answered and the loop continues");
    let unknown_requests = unknown_inference.requests.lock().expect("requests").clone();
    assert_eq!(unknown_requests.len(), 2);
    assert!(
        unknown_requests[1]
            .context
            .messages
            .iter()
            .any(|message| message.parts.iter().any(|part| matches!(
                part,
                ProviderContextPart::ToolResult(result)
                    if result.name == "set_mood" && result.output.value["error"] == "unknown_tool"
            ))),
        "legacy answered an unknown tool with an unknown_tool result (companion_soul_writer.rs 954-958)"
    );
    assert_eq!(
        database
            .load_companion_soul_writer_run(capped_request_id)
            .expect("load capped preview")
            .rounds
            .len(),
        8
    );
    assert!(
        crate::CompanionMemoryDispatchCoordinator::new(&database, &database)
            .admit_plain_after_turn_and_claim(
                conversation.id,
                1,
                lettuce_memory::DynamicMemoryRunMode::AskFirst,
                WorkerId::new(),
                TimestampMillis::new(NOW.get() + 11),
                Duration::from_secs(60),
                &ResourceAvailability::all(),
            )
            .expect("record pending approval")
            .is_empty()
    );
    assert_eq!(
        lettuce_memory::DynamicMemoryApprovalRepository::get_dynamic_memory_pending_approval(
            &database,
            conversation.id,
            conversation.active_branch_id,
        )
        .expect("pending approval")
        .expect("approval")
        .prompted_message_count,
        2
    );
    let work = crate::CompanionMemoryDispatchCoordinator::new(&database, &database)
        .trigger_plain_and_claim(
            conversation.id,
            1,
            Some(model.source_id),
            true,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 11),
            Duration::from_secs(60),
            &ResourceAvailability::all(),
        )
        .expect("discover and claim job")
        .into_iter()
        .next()
        .expect("memory job");
    assert_eq!(
        work.admission.batch.selected_model_profile_id,
        Some(model.source_id)
    );
    assert!(work.admission.batch.update_dynamic_memory_model_on_success);
    assert_eq!(
        work.admission.batch.window_selection,
        crate::CompanionMemoryWindowSelection::Recent
    );
    let retry = crate::CompanionPostTurnMemoryAdmissionCoordinator::new(&database, &database)
        .trigger_plain_and_admit(conversation.id, 1, Some(model.source_id), true)
        .expect("exact model retry")
        .expect("same admission");
    assert!(!retry.created);
    assert_eq!(
        retry.batch.idempotency_key,
        work.admission.batch.idempotency_key
    );
    assert!(
        lettuce_memory::DynamicMemoryApprovalRepository::get_dynamic_memory_pending_approval(
            &database,
            conversation.id,
            conversation.active_branch_id,
        )
        .expect("cleared approval")
        .is_none()
    );
    let scripted = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([
            InferenceOutcome {
                provider_response_id: Some("gen-runner-summary-invalid".into()),
                candidates: vec![InferenceCandidate {
                    ordinal: 0,
                    parts: vec![MessagePart::Text {
                        text: "write_summary({ summary: 'invalid' })".into(),
                    }],
                    tool_calls: Vec::new(),
                    provider_replay: None,
                    media: Vec::new(),
                }],
                usage: Some(InferenceUsage {
                    image_tokens: None,
                    audio_tokens: None,
                    total_tokens: None,
                    provider_reported_cost: None,
                    cache_write_tokens: None,
                    web_search_requests: None,
                    cached_input_tokens: None,
                    reasoning_tokens: None,
                    input_tokens: 20,
                    output_tokens: 3,
                }),
                finish_reason: lettuce_conversations::FinishReason::Stop,
                provider_finish_reason: None,
                provider_request_id: Some("runner-summary-invalid".into()),
                warning_codes: Vec::new(),
            },
            InferenceOutcome {
                provider_response_id: Some("gen-runner-summary-fallback".into()),
                candidates: vec![InferenceCandidate {
                    ordinal: 0,
                    parts: vec![MessagePart::Text {
                        text: "The user told Mira they missed her.".into(),
                    }],
                    tool_calls: Vec::new(),
                    provider_replay: None,
                    media: Vec::new(),
                }],
                usage: Some(InferenceUsage {
                    image_tokens: None,
                    audio_tokens: None,
                    total_tokens: None,
                    provider_reported_cost: None,
                    cache_write_tokens: None,
                    web_search_requests: None,
                    cached_input_tokens: None,
                    reasoning_tokens: None,
                    input_tokens: 24,
                    output_tokens: 7,
                }),
                finish_reason: lettuce_conversations::FinishReason::Stop,
                provider_finish_reason: None,
                provider_request_id: Some("runner-summary-fallback".into()),
                warning_codes: Vec::new(),
            },
            InferenceOutcome {
                provider_response_id: Some("gen-runner-first".into()),
                candidates: vec![InferenceCandidate {
                    ordinal: 0,
                    parts: Vec::new(),
                    tool_calls: vec![ProposedToolCall {
                        provider_call_id: Some("runner-create".into()),
                        name: "create_memory".into(),
                        arguments: serde_json::json!({
                            "text": "The user missed Mira",
                            "category": "relationship",
                            "source_message_id": user_message_id.to_string()
                        }),
                        raw_arguments: None,
                        provider_replay: None,
                    }],
                    provider_replay: None,
                    media: Vec::new(),
                }],
                usage: None,
                finish_reason: lettuce_conversations::FinishReason::Stop,
                provider_finish_reason: None,
                provider_request_id: Some("runner-first".into()),
                warning_codes: Vec::new(),
            },
            InferenceOutcome {
                provider_response_id: Some("gen-runner-second".into()),
                candidates: vec![InferenceCandidate {
                    ordinal: 0,
                    parts: Vec::new(),
                    tool_calls: vec![ProposedToolCall {
                        provider_call_id: Some("runner-done".into()),
                        name: "done".into(),
                        arguments: serde_json::json!({"summary": "stored relationship"}),
                        raw_arguments: None,
                        provider_replay: None,
                    }],
                    provider_replay: None,
                    media: Vec::new(),
                }],
                usage: None,
                finish_reason: lettuce_conversations::FinishReason::Stop,
                provider_finish_reason: None,
                provider_request_id: Some("runner-second".into()),
                warning_codes: Vec::new(),
            },
        ])),
        requests: Mutex::new(Vec::new()),
    };
    let policy = DynamicMemoryPolicy {
        max_entries: 10,
        hot_token_budget: 100,
        cold_threshold: Score::from_basis_points(2_000).expect("score"),
        delete_confidence_default: Score::from_basis_points(5_000).expect("score"),
        max_hard_delete_ratio_per_cycle: Score::from_basis_points(5_000).expect("score"),
        decay_rate: Score::from_basis_points(800).expect("score"),
        model_pinning_enabled: true,
    };
    let dispatch = crate::CompanionPostTurnMemoryRunCoordinator::new(&database, &database)
        .admit_or_recover(
            &work.admission,
            profile.clone(),
            true,
            true,
            lettuce_memory::DynamicMemoryStructuredFallbackFormat::Xml,
            &policy,
            &work.handle,
            Some(work.claim.claim.attempt.get()),
            TimestampMillis::new(NOW.get() + 12),
        )
        .expect("admit memory run");
    let summary = crate::CompanionMemorySummaryCoordinator::new(
        &ScenarioEmbeddingEngine,
        &database,
        &database,
        &scripted,
    )
    .run(
        dispatch.run.id,
        dispatch.attempt.id,
        work.admission.batch.window_selection,
        &summary_prompt,
        crate::SummaryMode::Cumulative,
        &work.handle,
        None,
        TimestampMillis::new(NOW.get() + 12),
    )
    .await
    .expect("checkpoint summary");
    assert!(!summary.replayed);
    let summary_usage = summary.checkpoint.usage.as_ref().expect("summary totals");
    assert_eq!(
        (summary_usage.input_tokens, summary_usage.output_tokens),
        (44, 10)
    );
    let summary_evidence = lettuce_usage::JobUsageLedger::job_usage(&database, work.handle.id())
        .expect("summary dispatches");
    assert_eq!(summary_evidence.len(), 2);
    for (id, input, output) in [
        ("gen-runner-summary-invalid", 20, 3),
        ("gen-runner-summary-fallback", 24, 7),
    ] {
        assert!(summary_evidence.iter().any(|event| matches!(&event.result,
            Some(lettuce_usage::JobInferenceUsageResult::Response { usage: Some(usage), provider_response_id: Some(actual), .. })
                if actual == id && usage.input_tokens == input && usage.output_tokens == output)));
    }

    assert!(matches!(
        crate::CompanionMemoryInferenceCoordinator::new(
            &database,
            &database,
            &UnavailableInference,
        )
        .run_first_round(
            dispatch.run.id,
            dispatch.attempt.id,
            &prompt,
            &summary.checkpoint.summary.text,
            &policy,
            &work.handle,
            None,
            TimestampMillis::new(NOW.get() + 12),
        )
        .await,
        Err(crate::CompanionMemoryInferenceError::Inference(
            PortError::Unavailable
        ))
    ));
    assert_eq!(
        MemorySummaryRepository::get_summary(&database, memory_space.id)
            .expect("summary after memory failure"),
        None
    );
    let memory_id = MemoryId::new();
    let stored_settings = GlobalSettingsStore::load(&database).expect("settings");
    let mut recursive_settings = stored_settings.settings;
    recursive_settings.dynamic_memory.recursive_memory_loops = true;
    GlobalSettingsStore::save(
        &database,
        recursive_settings,
        stored_settings.default_model_profile_id,
        stored_settings.revision,
    )
    .expect("enable recursive memory loops");
    let runner = crate::CompanionMemoryJobRunner::new(
        &ScenarioEmbeddingEngine,
        &database,
        &database,
        &scripted,
    );
    let result = runner
        .run(
            &work.admission,
            profile.clone(),
            true,
            true,
            lettuce_memory::DynamicMemoryStructuredFallbackFormat::Xml,
            &summary_prompt,
            &prompt,
            &policy,
            Some(Score::from_basis_points(9_000).expect("score")),
            &work.claim,
            &work.handle,
            None,
            TimestampMillis::new(NOW.get() + 12),
            |round| {
                if round.ordinal == 0 {
                    vec![crate::MemoryCreateSeed {
                        execution_id: round.calls[0].id,
                        id: memory_id,
                        token_count: Some(5),
                        created_at: TimestampMillis::new(NOW.get() + 12),
                    }]
                } else {
                    Vec::new()
                }
            },
        )
        .await
        .expect("run background job");
    assert_eq!(
        GlobalSettingsStore::load(&database)
            .expect("updated settings")
            .dynamic_memory_model_profile_id,
        Some(model.source_id)
    );
    assert!(!result.first_round_replayed);
    assert!(result.summary_replayed);
    let memory_evidence = lettuce_usage::JobUsageLedger::job_usage(&database, work.handle.id())
        .expect("all memory dispatches");
    assert_eq!(memory_evidence.len(), 6);
    assert_eq!(
        memory_evidence
            .iter()
            .filter(|event| matches!(
                &event.result,
                Some(lettuce_usage::JobInferenceUsageResult::Failure { cancelled: false, snapshot })
                    if snapshot.operation_kind.as_deref() == Some("memory_manager")
                        && snapshot.finish_reason.as_deref() == Some("error")
                        && snapshot.error_message.as_deref() == Some("conversation dependency is unavailable")
            ))
            .count(),
        2
    );
    for id in ["gen-runner-first", "gen-runner-second"] {
        assert!(memory_evidence.iter().any(|event| matches!(&event.result,
            Some(lettuce_usage::JobInferenceUsageResult::Response { usage: None, provider_response_id: Some(actual), .. }) if actual == id)));
    }

    assert_eq!(
        result.dispatch.attempt.status,
        DynamicMemoryAttemptStatus::Succeeded
    );
    assert_eq!(result.loop_result.completed_rounds, 2);
    assert_eq!(
        result.loop_result.summary.as_deref(),
        Some("stored relationship")
    );
    {
        let requests = scripted.requests.lock().expect("requests");
        assert_eq!(requests.len(), 4);
        assert!(requests[0].tools.is_some());
        assert_eq!(requests[0].profile.tool_policy, ToolPolicy::Required);
        assert!(requests[1].tools.is_none());
        assert_eq!(requests[1].profile.tool_policy, ToolPolicy::Disabled);
        assert!(matches!(
            requests[1].context.messages.last(),
            Some(lettuce_conversations::ProviderNeutralMessage {
                role: MessageRole::User,
                parts,
            }) if matches!(parts.as_slice(), [ProviderContextPart::Text { text }] if text == "Return only the final merged summary as plain text. No tools, no JSON, no markdown, no commentary.")
        ));
    }
    let stored_summary = MemorySummaryRepository::get_summary(&database, memory_space.id)
        .expect("summary")
        .expect("stored summary");
    assert_eq!(stored_summary.text, "The user told Mira they missed her.");
    assert_eq!(stored_summary.token_count, Some(7));
    assert_eq!(
        stored_summary.source_message_ids,
        [user_message_id, finalized.value.assistant_message.id]
    );
    let stored_memory = MemoryRepository::get(&database, memory_space.id)
        .expect("memory")
        .expect("memory space");
    assert_eq!(stored_memory.items[0].id, memory_id);
    assert_eq!(
        stored_memory.items[0].source_message_id,
        Some(user_message_id)
    );
    assert_eq!(stored_memory.items[0].source_role, Some(MessageRole::User));
    assert_eq!(
        stored_memory.items[0].observed_at,
        Some(TimestampMillis::new(NOW.get() + 1))
    );
    assert_eq!(
        stored_memory.items[0].observed_time_precision.as_deref(),
        Some("turn")
    );
    let terminal = crate::CompanionMemoryTerminalCoordinator::new(&database);
    let replayed = terminal
        .settle_success(
            result.dispatch.run.id,
            result.dispatch.attempt.id,
            &work.admission.batch,
            &work.handle,
            TimestampMillis::new(NOW.get() + 99),
        )
        .expect("replay terminal success");
    assert_eq!(
        replayed.attempt.status,
        DynamicMemoryAttemptStatus::Succeeded
    );
    assert_eq!(
        lettuce_usage::JobUsageLedger::job_usage(&database, work.handle.id())
            .expect("replayed memory evidence"),
        memory_evidence
    );
    let memory_request = scripted.requests.lock().expect("requests")[2].clone();
    for fail_admission in [true, false] {
        let repository = FailingUsageRepository {
            database: &database,
            fail_admission,
        };
        let inference = FallibleScriptedInference {
            outcomes: Mutex::new(VecDeque::from([Err(PortError::Unavailable)])),
            requests: Mutex::new(Vec::new()),
        };
        let failed = crate::run_memory_request_with_fallback(
            &repository,
            &inference,
            &work.handle,
            memory_request.clone(),
            lettuce_memory::DynamicMemoryStructuredFallbackFormat::Xml,
            crate::MemoryFallbackKind::Operations,
            NOW,
        )
        .await;
        assert!(matches!(
            failed,
            Err(crate::CompanionMemoryInferenceError::Run(
                lettuce_memory::DynamicMemoryRunRepositoryError::Storage { .. }
            ))
        ));
        assert_eq!(
            inference.requests.lock().expect("requests").len(),
            usize::from(!fail_admission)
        );
    }
    let mut empty_growth = result.clone();
    empty_growth.fresh_memories.clear();
    assert!(
        crate::CompanionGrowthJobAdmissionCoordinator::new(&database, &database)
            .admit_after_memory(&empty_growth)
            .expect("skip empty growth")
            .is_none()
    );
    let growth = crate::CompanionGrowthJobAdmissionCoordinator::new(&database, &database)
        .admit_after_memory(&result)
        .expect("admit growth")
        .expect("growth job");
    let growth_replay = crate::CompanionGrowthJobAdmissionCoordinator::new(&database, &database)
        .admit_after_memory(&result)
        .expect("replay growth")
        .expect("growth job replay");
    assert!(growth.created);
    assert!(!growth_replay.created);
    assert_eq!(growth.job.id, growth_replay.job.id);
    assert_eq!(growth.job.kind, JobKind::CompanionGrowth);
    assert_eq!(growth.run.memory_run_id, result.dispatch.run.id);
    assert_eq!(growth.run.memory_attempt_id, result.dispatch.attempt.id);
    assert_eq!(
        growth.run.profile.chat_profile.model_profile_id,
        result.dispatch.run.profile.chat_profile.model_profile_id
    );
    assert_eq!(
        growth.run.profile.chat_profile.parameters.temperature,
        Some(0.3)
    );
    assert_eq!(growth.run.profile.chat_profile.parameters.top_p, Some(1.0));
    assert_eq!(
        growth.run.profile.chat_profile.parameters.reasoning_mode,
        Some(lettuce_models::ReasoningMode::Disabled)
    );
    assert_eq!(
        growth.run.profile.tool_policy,
        result.dispatch.run.profile.tool_policy
    );
    assert_eq!(growth.run.fresh_memories.len(), 1);
    assert_eq!(growth.run.fresh_memories[0].id, memory_id.to_string());
    let growth_dispatch = crate::CompanionGrowthDispatchCoordinator::new(&database, &database);
    let growth_work = growth_dispatch
        .claim(
            growth.job.id,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 100),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .expect("claim growth job")
        .expect("growth work");
    assert_eq!(growth_work.job.state, JobState::Running);
    let mut growth_adjustments = vec![serde_json::json!({
        "category": "likes",
        "kind": "add",
        "policy": "adaptive",
        "slot": "drink",
        "value": "Prefers tea",
        "confidence": 0.8,
        "weight": 0.7,
        "sourceIndices": [0]
    })];
    growth_adjustments.extend((1..12).map(|index| {
        serde_json::json!({
            "category": "habits",
            "kind": "add",
            "policy": "adaptive",
            "slot": format!("habit-{index}"),
            "value": format!("Habit {index}"),
            "confidence": 0.8,
            "weight": 0.7,
            "sourceIndices": [0]
        })
    }));
    scripted
        .outcomes
        .lock()
        .expect("growth outcome")
        .push_back(InferenceOutcome {
            provider_response_id: None,
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts: Vec::new(),
                tool_calls: vec![ProposedToolCall {
                    provider_call_id: Some("growth-record".into()),
                    name: "record_growth".into(),
                    arguments: serde_json::json!({"adjustments": growth_adjustments}),
                    raw_arguments: None,
                    provider_replay: None,
                }],
                provider_replay: None,
                media: Vec::new(),
            }],
            usage: Some(InferenceUsage {
                image_tokens: None,
                audio_tokens: None,
                total_tokens: None,
                provider_reported_cost: None,
                cache_write_tokens: None,
                web_search_requests: None,
                input_tokens: 20,
                output_tokens: 5,
                cached_input_tokens: Some(0),
                reasoning_tokens: Some(2),
            }),
            finish_reason: lettuce_conversations::FinishReason::Stop,
            provider_finish_reason: None,
            provider_request_id: Some("provider-growth".into()),
            warning_codes: Vec::new(),
        });
    let growth_prompt = PromptRepository::get(
        &database,
        prompt_ids.get(BuiltInPromptId::CompanionGrowthcycle),
    )
    .expect("growth prompt")
    .expect("growth prompt exists");
    let applied = crate::CompanionGrowthExecutionCoordinator::new(&database, &scripted)
        .run(
            growth.job.id,
            &growth_prompt,
            &growth_work.handle,
            None,
            TimestampMillis::new(NOW.get() + 101),
        )
        .await
        .expect("execute growth");
    assert_eq!(applied.applied_facts, 12);
    assert!(!applied.proposal_replayed);
    let checkpointed = database
        .load_companion_growth_run(growth.job.id)
        .expect("load checkpointed growth");
    assert_eq!(
        checkpointed
            .proposal_checkpoint
            .as_ref()
            .map(|checkpoint| checkpoint.proposals.len()),
        Some(12)
    );
    {
        assert_eq!(
            checkpointed
                .proposal_checkpoint
                .as_ref()
                .and_then(|c| c.usage.as_ref())
                .map(|u| (u.input_tokens, u.cached_input_tokens, u.reasoning_tokens)),
            Some((20, Some(0), Some(2)))
        );
    };
    let replayed_growth =
        crate::CompanionGrowthExecutionCoordinator::new(&database, &UnavailableInference)
            .run(
                growth.job.id,
                &growth_prompt,
                &growth_work.handle,
                None,
                TimestampMillis::new(NOW.get() + 102),
            )
            .await
            .expect("replay growth without provider");
    assert_eq!(replayed_growth.receipt, applied.receipt);
    assert!(replayed_growth.proposal_replayed);
    let after_checkpoint = crate::CompanionGrowthJobAdmissionCoordinator::new(&database, &database)
        .admit_after_memory(&result)
        .expect("replay growth after checkpoint")
        .expect("growth job after checkpoint");
    assert_eq!(after_checkpoint.job.id, growth.job.id);
    assert_eq!(after_checkpoint.run, checkpointed);
    {
        let requests = scripted.requests.lock().expect("growth request");
        let growth_request = requests.last().expect("growth provider request");
        assert_eq!(growth_request.profile.tool_policy, ToolPolicy::Required);
        let growth_tools = growth_request.tools.as_ref().expect("growth tools");
        assert_eq!(growth_tools.definitions.len(), 1);
        assert_eq!(growth_tools.definitions[0].name, "record_growth");
        assert!(growth_request.context.messages.iter().any(|message| {
            message.parts.iter().any(|part| {
                matches!(part, ProviderContextPart::Text { text } if text.contains("The user missed Mira"))
            })
        }));
    }
    let stored_soul = SoulRepository::get(&database, growth.run.soul_owner())
        .expect("load grown Soul")
        .expect("grown Soul");
    assert_eq!(
        stored_soul.revision,
        applied
            .receipt
            .as_ref()
            .expect("receipt")
            .resulting_revision
    );
    assert!(stored_soul.facts.iter().any(|fact| {
        fact.value == "Prefers tea" && fact.source_memory_ids.as_slice() == [memory_id.to_string()]
    }));
    assert!(
        stored_soul
            .facts
            .iter()
            .filter(|fact| fact.value == "Prefers tea")
            .all(|fact| fact.valid_from == growth.run.created_at
                && fact.created_at == growth.run.created_at),
        "grown facts take the conversation clock time of admission, not the executor's wall time (legacy companion_growth.rs 51-54, 134)"
    );
    let settled_growth = growth_dispatch
        .settle(
            growth_work,
            Ok(applied),
            CancellationReason::User,
            TimestampMillis::new(NOW.get() + 103),
        )
        .expect("settle growth job");
    let crate::CompanionGrowthSettledWork::Succeeded {
        result: applied_growth,
        job,
    } = settled_growth
    else {
        panic!("expected succeeded growth job");
    };
    assert_eq!(job.state, JobState::Succeeded);
    assert_eq!(
        job.outcome,
        Some(JobOutcome::Success {
            result_ref: OutcomeRef::Character(growth.run.character_id),
        })
    );
    assert!(
        crate::CompanionConsolidationJobAdmissionCoordinator::new(&database, &database)
            .admit_after_growth(
                growth.job.id,
                &crate::CompanionGrowthExecutionResult {
                    receipt: None,
                    applied_facts: 0,
                    proposal_replayed: false,
                },
            )
            .expect("skip empty consolidation")
            .is_none()
    );
    let consolidation =
        crate::CompanionConsolidationJobAdmissionCoordinator::new(&database, &database)
            .admit_after_growth(growth.job.id, &applied_growth)
            .expect("admit consolidation")
            .expect("consolidation job");
    assert!(consolidation.created);
    assert_eq!(consolidation.job.kind, JobKind::CompanionConsolidation);
    assert_eq!(consolidation.run.growth_job_id, growth.job.id);
    assert_eq!(consolidation.run.soul, stored_soul);
    let consolidation_replay =
        crate::CompanionConsolidationJobAdmissionCoordinator::new(&database, &database)
            .admit_after_growth(growth.job.id, &applied_growth)
            .expect("replay consolidation")
            .expect("consolidation replay");
    assert!(!consolidation_replay.created);
    assert_eq!(consolidation_replay.run, consolidation.run);
    let retired_fact_id = stored_soul.facts[0].id.clone();
    let consolidation_dispatch =
        crate::CompanionConsolidationDispatchCoordinator::new(&database, &database);
    let consolidation_work = consolidation_dispatch
        .claim(
            consolidation.job.id,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 104),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .expect("claim consolidation job")
        .expect("consolidation work");
    assert_eq!(consolidation_work.job.state, JobState::Running);
    scripted
        .outcomes
        .lock()
        .expect("consolidation outcome")
        .push_back(InferenceOutcome {
            provider_response_id: None,
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts: Vec::new(),
                tool_calls: vec![ProposedToolCall {
                    provider_call_id: Some("consolidate".into()),
                    name: "consolidate_soul".into(),
                    arguments: serde_json::json!({
                        "coreAdjustments": [{
                            "category": "traits",
                            "value": "Patient",
                            "confidence": 0.9,
                            "weight": 0.8
                        }],
                        "retire": [retired_fact_id.clone()]
                    }),
                    raw_arguments: None,
                    provider_replay: None,
                }],
                provider_replay: None,
                media: Vec::new(),
            }],
            usage: Some(InferenceUsage {
                image_tokens: None,
                audio_tokens: None,
                total_tokens: None,
                provider_reported_cost: None,
                cache_write_tokens: None,
                web_search_requests: None,
                input_tokens: 20,
                output_tokens: 5,
                cached_input_tokens: Some(0),
                reasoning_tokens: Some(2),
            }),
            finish_reason: lettuce_conversations::FinishReason::Stop,
            provider_finish_reason: None,
            provider_request_id: Some("provider-consolidation".into()),
            warning_codes: Vec::new(),
        });
    let consolidation_prompt = PromptRepository::get(
        &database,
        prompt_ids.get(BuiltInPromptId::CompanionConsolidation),
    )
    .expect("consolidation prompt")
    .expect("consolidation prompt exists");
    let consolidated = crate::CompanionConsolidationExecutionCoordinator::new(&database, &scripted)
        .run(
            consolidation.job.id,
            &consolidation_prompt,
            &consolidation_work.handle,
            None,
            TimestampMillis::new(NOW.get() + 105),
        )
        .await
        .expect("execute consolidation");
    assert_eq!(consolidated.applied_changes, 2);
    assert!(!consolidated.proposal_replayed);
    let checkpointed_consolidation = database
        .load_companion_consolidation_run(consolidation.job.id)
        .expect("load checkpointed consolidation");
    assert_eq!(
        checkpointed_consolidation
            .proposal_checkpoint
            .as_ref()
            .map(|checkpoint| (
                checkpoint.proposal.core_adjustments.len(),
                checkpoint.proposal.retire_ids.len()
            )),
        Some((1, 1))
    );
    {
        assert_eq!(
            checkpointed_consolidation
                .proposal_checkpoint
                .as_ref()
                .and_then(|c| c.usage.as_ref())
                .map(|u| (u.input_tokens, u.cached_input_tokens, u.reasoning_tokens)),
            Some((20, Some(0), Some(2)))
        );
    };
    let replayed_consolidation =
        crate::CompanionConsolidationExecutionCoordinator::new(&database, &UnavailableInference)
            .run(
                consolidation.job.id,
                &consolidation_prompt,
                &consolidation_work.handle,
                None,
                TimestampMillis::new(NOW.get() + 106),
            )
            .await
            .expect("replay consolidation without provider");
    assert_eq!(replayed_consolidation.receipt, consolidated.receipt);
    assert!(replayed_consolidation.proposal_replayed);
    {
        let requests = scripted.requests.lock().expect("consolidation request");
        let request = requests.last().expect("consolidation provider request");
        assert_eq!(request.profile.tool_policy, ToolPolicy::Required);
        let tools = request.tools.as_ref().expect("consolidation tools");
        assert_eq!(tools.definitions.len(), 1);
        assert_eq!(tools.definitions[0].name, "consolidate_soul");
        assert!(request.context.messages.iter().any(|message| {
            message.parts.iter().any(|part| {
                matches!(part, ProviderContextPart::Text { text } if text.contains("Habit 1"))
            })
        }));
    }
    let consolidated_soul = SoulRepository::get(&database, growth.run.soul_owner())
        .expect("load consolidated Soul")
        .expect("consolidated Soul");
    assert!(consolidated_soul.facts.iter().any(|fact| {
        fact.value == "Patient" && fact.kind == lettuce_companions::SoulFactKind::Consolidated
    }));
    assert_eq!(
        consolidated_soul
            .facts
            .iter()
            .find(|fact| fact.id == retired_fact_id)
            .and_then(|fact| fact.superseded_by.as_deref()),
        Some("consolidation")
    );
    assert_eq!(
        consolidated_soul.revision,
        consolidated
            .receipt
            .as_ref()
            .expect("consolidation receipt")
            .resulting_revision
    );
    let after_consolidation =
        crate::CompanionConsolidationJobAdmissionCoordinator::new(&database, &database)
            .admit_after_growth(growth.job.id, &applied_growth)
            .expect("replay consolidation after Soul apply")
            .expect("consolidation after Soul apply");
    assert!(!after_consolidation.created);
    assert_eq!(after_consolidation.run, checkpointed_consolidation);
    assert_eq!(
        database
            .load_companion_consolidation_run_for_growth(growth.job.id)
            .expect("load consolidation by growth"),
        checkpointed_consolidation
    );
    let settled_consolidation = consolidation_dispatch
        .settle(
            consolidation_work,
            Ok(consolidated),
            CancellationReason::User,
            TimestampMillis::new(NOW.get() + 107),
        )
        .expect("settle consolidation job");
    let crate::CompanionConsolidationSettledWork::Succeeded { job, .. } = settled_consolidation
    else {
        panic!("expected succeeded consolidation job");
    };
    assert_eq!(job.state, JobState::Succeeded);
    assert_eq!(
        job.outcome,
        Some(JobOutcome::Success {
            result_ref: OutcomeRef::Character(growth.run.character_id),
        })
    );
    let settled = crate::CompanionMemoryDispatchCoordinator::new(&database, &database)
        .settle_run(
            work,
            Ok(result),
            CancellationReason::User,
            TimestampMillis::new(NOW.get() + 100),
        )
        .expect("settle runtime job");
    let crate::CompanionMemorySettledWork::Succeeded { result, job } = settled else {
        panic!("expected succeeded runtime job");
    };
    assert_eq!(job.state, JobState::Succeeded);
    assert_eq!(
        job.progress.fraction,
        Some(lettuce_jobs::FiniteFraction::new(1.0).expect("fraction"))
    );
    assert_eq!(
        job.outcome,
        Some(JobOutcome::Success {
            result_ref: OutcomeRef::Conversation(conversation.id),
        })
    );
    let progress = CompanionTurnEffectRepository::memory_progress_for_message(
        &database,
        conversation.id,
        finalized.value.assistant_message.id,
        conversation.active_branch_id,
    )
    .expect("memory progress of the reply");
    assert_eq!(progress.succeeded_run_id, Some(result.dispatch.run.id));
    assert!(!progress.latest_attempt_failed);

    let current = ConversationReader::get(&database, conversation.id)
        .expect("conversation after reply")
        .conversation;
    let ConversationKind::Direct(details) = &current.kind else {
        panic!("expected direct conversation");
    };
    let continue_model = match &details.model {
        SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => model.clone(),
        SnapshotSelection::Disabled => panic!("expected resolved model"),
    };
    let continued = CompanionTurnCoordinator::<_, ScenarioEmotionEngine>::new(&database, None)
        .begin_continue(
            &ContinueConversation {
                conversation_id: current.id,
                branch_id: current.active_branch_id,
                expected_revision: current.revision,
                forced_speaker: None,
                swap_roles: false,
                operation: operation("companion-effect-continue"),
            },
            TimestampMillis::new(NOW.get() + 20),
            &CancellationToken::new(),
        )
        .expect("begin companion continue");
    let continued_finalization = finalize_started_companion_turn(
        &database,
        &continued.value,
        continue_model,
        "companion-effect-continue",
        "And I kept thinking about you.",
        NOW.get() + 21,
    );
    let continued_effect = CompanionTurnEffectRepository::get_for_message(
        &database,
        current.id,
        continued_finalization.value.assistant_message.id,
    )
    .expect("load continuation effect")
    .expect("continuation processing effect");
    // A continue has no user message; its effect carries the companion's own seed,
    // recomputed from the continuation and checkpointed against the pre-turn state.
    assert_eq!(continued_effect.user_message_id, None);
    assert_eq!(continued_effect.seed.actor, EffectActor::Companion);
    assert!(
        continued_effect.seed.pre_state.is_some(),
        "the continuation effect carries a pre-turn checkpoint"
    );
    let continued_source = ConversationReader::timeline_page(
        &database,
        current.id,
        current.active_branch_id,
        &PageRequest {
            cursor: None,
            limit: PageLimit::new(20),
        },
    )
    .expect("continuation timeline")
    .items
    .into_iter()
    .find(|item| item.message.id == continued_effect.assistant_message_id)
    .expect("continuation source");
    let failure_run_id = DynamicMemoryRunId::new();
    let failure_attempt_id = DynamicMemoryAttemptId::new();
    let failure_job_id = JobId::new();
    let failure_memory = MemoryRepository::get_for_branch(
        &database,
        current.id,
        lettuce_conversations::ConversationReader::get(&database, current.id)
            .expect("conversation branch")
            .conversation
            .active_branch_id,
    )
    .expect("memory")
    .expect("memory space");
    let admitted_failure = database
        .admit_dynamic_memory_run_attempt(NewDynamicMemoryRunAttempt {
            run_id: failure_run_id,
            attempt_id: failure_attempt_id,
            conversation_id: current.id,
            branch_id: current.active_branch_id,
            space_id: failure_memory.id,
            cycle_start_change: None,
            starting_memory: failure_memory,
            source_messages: vec![DynamicMemorySourceMessage {
                message_id: continued_source.message.id,
                role: continued_source.message.role,
                render_source: continued_source.message.active_render_source,
                effective_time: continued_source.message.effective_time,
            }],
            profile: profile.clone(),
            time_awareness_enabled: false,
            supersession_enabled: false,
            group_companion_members: Vec::new(),
            structured_fallback_format: lettuce_memory::DynamicMemoryStructuredFallbackFormat::Xml,
            summary_window: lettuce_memory::DynamicMemorySummaryWindow {
                message_interval: 1,
                start: stored_summary.window_end,
                end: stored_summary.window_end + 1,
            },
            tool_request: lettuce_memory::dynamic_memory_tool_request_for_run(
                lettuce_memory::DynamicMemoryToolOptions {
                    group: false,
                    supersession_enabled: false,
                    require_source_message_id: false,
                    group_companion: None,
                },
                &|key| key.to_owned(),
            ),
            job_id: failure_job_id,
            job_attempt: None,
            now: TimestampMillis::new(NOW.get() + 39),
        })
        .expect("failure run");
    database
        .transition_dynamic_memory_attempt(
            failure_attempt_id,
            admitted_failure.attempt.revision,
            DynamicMemoryAttemptStatus::Processing,
            None,
            TimestampMillis::new(NOW.get() + 39),
        )
        .expect("failure processing");
    let failed_model_id = ModelProfileId::new();
    let failure_batch = crate::CompanionPostTurnMemoryBatch {
        conversation_id: current.id,
        branch_id: current.active_branch_id,
        idempotency_key: lettuce_jobs::IdempotencyKey::new("terminal-failure-batch")
            .expect("batch key"),
        summary_message_interval: 1,
        window_selection: crate::CompanionMemoryWindowSelection::Automatic,
        unsummarized_message_count: 1,
        source: crate::PostTurnMemorySource::Messages(vec![(
            continued_source.message.id,
            continued_source.message.role,
        )]),
        selected_model_profile_id: Some(failed_model_id),
        update_dynamic_memory_model_on_success: true,
        chain_follow_up: false,
    };
    let failure_handle = JobHandle::new(failure_job_id);
    let failed = terminal
        .settle_failure(
            failure_run_id,
            failure_attempt_id,
            &failure_batch,
            &failure_handle,
            crate::CompanionMemoryTerminalFailure::Cancelled,
            TimestampMillis::new(NOW.get() + 40),
        )
        .expect("cancel terminal effect");
    let failed_replay = terminal
        .settle_failure(
            failure_run_id,
            failure_attempt_id,
            &failure_batch,
            &failure_handle,
            crate::CompanionMemoryTerminalFailure::Cancelled,
            TimestampMillis::new(NOW.get() + 41),
        )
        .expect("replay cancelled terminal effect");
    assert_eq!(failed_replay, failed);
    assert_eq!(failed.attempt.status, DynamicMemoryAttemptStatus::Cancelled);
    assert_eq!(
        GlobalSettingsStore::load(&database)
            .expect("settings after cancelled retry")
            .dynamic_memory_model_profile_id,
        Some(model.source_id)
    );
    {
        let at = NOW.get() + 50;
        let run_id = DynamicMemoryRunId::new();
        let attempt_id = DynamicMemoryAttemptId::new();
        let job_id = JobId::new();
        let memory = MemoryRepository::get_for_branch(
            &database,
            current.id,
            lettuce_conversations::ConversationReader::get(&database, current.id)
                .expect("conversation branch")
                .conversation
                .active_branch_id,
        )
        .expect("memory")
        .expect("memory space");
        let admitted = database
            .admit_dynamic_memory_run_attempt(NewDynamicMemoryRunAttempt {
                run_id,
                attempt_id,
                conversation_id: current.id,
                branch_id: current.active_branch_id,
                space_id: memory.id,
                cycle_start_change: None,
                starting_memory: memory,
                source_messages: vec![DynamicMemorySourceMessage {
                    message_id: continued_source.message.id,
                    role: continued_source.message.role,
                    render_source: continued_source.message.active_render_source,
                    effective_time: continued_source.message.effective_time,
                }],
                profile: profile.clone(),
                time_awareness_enabled: false,
                supersession_enabled: false,
                group_companion_members: Vec::new(),
                structured_fallback_format:
                    lettuce_memory::DynamicMemoryStructuredFallbackFormat::Xml,
                summary_window: lettuce_memory::DynamicMemorySummaryWindow {
                    message_interval: 1,
                    start: stored_summary.window_end,
                    end: stored_summary.window_end + 1,
                },
                tool_request: lettuce_memory::dynamic_memory_tool_request_for_run(
                    lettuce_memory::DynamicMemoryToolOptions {
                        group: false,
                        supersession_enabled: false,
                        require_source_message_id: false,
                        group_companion: None,
                    },
                    &|key| key.to_owned(),
                ),
                job_id,
                job_attempt: None,
                now: TimestampMillis::new(at),
            })
            .expect("retry run");
        database
            .transition_dynamic_memory_attempt(
                attempt_id,
                admitted.attempt.revision,
                DynamicMemoryAttemptStatus::Processing,
                None,
                TimestampMillis::new(at),
            )
            .expect("retry processing");
        terminal
            .settle_failure(
                run_id,
                attempt_id,
                &failure_batch,
                &JobHandle::new(job_id),
                crate::CompanionMemoryTerminalFailure::ProviderUnavailable,
                TimestampMillis::new(at + 1),
            )
            .expect("provider failure");
    }
    assert!(
        CompanionTurnEffectRepository::memory_progress_for_message(
            &database,
            current.id,
            continued_source.message.id,
            current.active_branch_id,
        )
        .expect("memory progress after a failed cycle")
        .latest_attempt_failed,
        "the newest attempt covering the message failed"
    );

    let before_delete = ConversationReader::get(&database, current.id)
        .expect("conversation before delete-after")
        .conversation;
    let delete_command = crate::DeleteAfterMessages {
        conversation_id: current.id,
        after_message_id: finalized.value.assistant_message.id,
        expected_revision: before_delete.revision,
        operation: operation("companion-effect-delete-after"),
        summary_message_interval: 1,
    };
    let deleted = crate::DynamicMemoryDeleteAfterCoordinator::new(&database)
        .delete_after(&delete_command, TimestampMillis::new(NOW.get() + 50))
        .expect("delete after");
    assert_eq!(
        deleted
            .tombstone
            .as_ref()
            .expect("tombstone")
            .value
            .message
            .id,
        continued_finalization.value.assistant_message.id
    );
    assert_eq!(
        deleted
            .rewind
            .as_ref()
            .and_then(|rewind| rewind.invalid_run_id),
        Some(failure_run_id)
    );
    assert_eq!(
        CompanionTurnEffectRepository::get_for_message(
            &database,
            current.id,
            continued_finalization.value.assistant_message.id,
        )
        .expect("invalidated effect")
        .expect("stored effect")
        .status,
        CompanionTurnEffectStatus::Invalidated
    );
    assert_eq!(
        MemorySummaryRepository::get_summary(&database, memory_space.id)
            .expect("restored summary")
            .expect("prior summary")
            .text,
        stored_summary.text
    );
    let replay = crate::DynamicMemoryDeleteAfterCoordinator::new(&database)
        .delete_after(&delete_command, TimestampMillis::new(NOW.get() + 99))
        .expect("delete-after replay");
    assert_eq!(
        replay.tombstone.as_ref().map(|value| &value.operation),
        deleted.tombstone.as_ref().map(|value| &value.operation)
    );
    assert_eq!(replay.rewind, deleted.rewind);
}

struct ScenarioEmotionEngine {
    result: Result<Option<EmotionClassification>, CompanionEmotionGenerationError>,
    calls: std::sync::atomic::AtomicUsize,
}

impl ScenarioEmotionEngine {
    fn new(result: Result<Option<EmotionClassification>, CompanionEmotionGenerationError>) -> Self {
        Self {
            result,
            calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl CompanionEmotionEngine for ScenarioEmotionEngine {
    fn classify_emotion(
        &self,
        _: &str,
        _: &CancellationToken,
    ) -> Result<Option<EmotionClassification>, CompanionEmotionGenerationError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.result.clone()
    }
}

#[tokio::test]
async fn a_finalized_companion_reply_commits_its_own_effect_and_advances_the_state() {
    use lettuce_companions::CompanionConversationFinalizer;
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "companion-reply-effect");
    set_application_default_model(&database, model_id);
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.memory_policy = MemoryPolicy::Dynamic;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "companion-reply-launch"), NOW)
        .expect("launch companion");
    // The user sends a warm message: the user effect is drafted and the state
    // advances once, the pre-companion checkpoint.
    let user_emotion = ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
        labels: vec![EmotionLabelScore {
            label: "love".into(),
            score: 1.0,
            threshold: 0.0,
        }],
        confidence: 1.0,
    })));
    let sent = CompanionTurnCoordinator::new(&database, Some(&user_emotion))
        .begin_send(
            &direct_send_command(
                &launched.value.conversation,
                "companion-reply-send",
                "I missed you.",
            ),
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        )
        .expect("send companion message");
    let turn_id = sent.value.turn.id;
    let attempt_id = sent.value.attempt.id;
    let mut turn = sent.value.turn;
    let operation = |value: &str| OperationToken {
        key: key(value),
        request_digest: ContentHash::parse("ef".repeat(32)).expect("digest"),
    };
    for (sequence, status) in [
        GenerationTurnStatus::Preparing,
        GenerationTurnStatus::ContextPrepared,
        GenerationTurnStatus::Running,
    ]
    .into_iter()
    .enumerate()
    {
        turn = database
            .append_event(
                turn_id,
                turn.revision,
                &operation(&format!("companion-reply-stage-{sequence}")),
                GenerationCheckpointEnvelope {
                    turn_id,
                    attempt_id,
                    job_id: None,
                    correlation_id: None,
                    sequence: u64::try_from(sequence + 1).expect("sequence"),
                    event: GenerationCheckpointEvent::Stage { status },
                },
                TimestampMillis::new(NOW.get() + 2 + i64::try_from(sequence).expect("time")),
            )
            .expect("advance companion turn")
            .value;
    }
    let conversation = ConversationReader::get(&database, launched.value.conversation.id)
        .expect("current conversation")
        .conversation;
    let ConversationKind::Direct(details) = &conversation.kind else {
        panic!("expected direct conversation");
    };
    let model = match &details.model {
        SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => model.clone(),
        SnapshotSelection::Disabled => panic!("expected resolved model"),
    };
    // The companion's own reply goes through the same engine and apply_turn maths
    // as the user's message, starting from the post-user state.
    let owner = crate::companion::companion_clock::companion_state_owner(&conversation)
        .expect("companion owner");
    let post_user = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    let reply_emotion = ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
        labels: vec![EmotionLabelScore {
            label: "love".into(),
            score: 1.0,
            threshold: 0.0,
        }],
        confidence: 1.0,
    })));
    let transition = crate::companion::companion_turn::companion_turn_transition(
        Some(&reply_emotion),
        "I missed you too.",
        &CancellationToken::new(),
        conversation.id,
        &post_user.state,
        &lettuce_companions::CompanionSoulConfig::default(),
        TimestampMillis::new(NOW.get() + 6),
    )
    .expect("companion transition");
    let mut effect_seed =
        lettuce_companions::CompanionTurnEffectSeed::from_transition(&transition);
    effect_seed.actor = EffectActor::Companion;
    let expected_state = transition.current.clone();
    let prepared = lettuce_companions::PreparedCompanionReply::new(
        owner,
        lettuce_companions::CompanionStateReplacement {
            state: transition.current,
            applied_at: TimestampMillis::new(NOW.get() + 10),
        },
        effect_seed,
    )
    .expect("prepared companion reply");
    let finalization_draft = FinalizationDraft {
        parts: vec![MessagePart::Text {
            text: "I missed you too.".into(),
        }],
        ordinal: 0,
        model,
        replay: None,
        outcome: GenerationCheckpointEvent::Completed,
        scene_follow_up: None,
    };
    let finalized = database
        .finalize_companion_generation(
            turn_id,
            attempt_id,
            conversation.revision,
            turn.revision,
            &operation("companion-reply-finalize"),
            finalization_draft,
            UsageEventId::new(),
            prepared,
            TimestampMillis::new(NOW.get() + 10),
        )
        .expect("finalize companion reply");
    // The user-side effect head is unchanged (actor User), and the companion's
    // own reply advanced the state a second time, committed with the reply.
    let effect = CompanionTurnEffectRepository::get_for_message(
        &database,
        conversation.id,
        finalized.value.assistant_message.id,
    )
    .expect("load effect")
    .expect("processing effect");
    assert_eq!(effect.seed.actor, EffectActor::User);
    let settled = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    assert_eq!(
        settled.state, expected_state,
        "the companion reply advances the state through the same apply_turn maths"
    );
    assert_ne!(
        settled.state, post_user.state,
        "the companion reply changed the state beyond the user turn"
    );
}

#[tokio::test]
async fn editing_the_companion_tail_recomputes_its_effect_from_the_pre_state() {
    use lettuce_companions::{CompanionConversationEditor, CompanionConversationFinalizer};
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "companion-edit-effect");
    set_application_default_model(&database, model_id);
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.memory_policy = MemoryPolicy::Dynamic;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "companion-edit-launch"), NOW)
        .expect("launch companion");
    let love = || {
        ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
            labels: vec![EmotionLabelScore {
                label: "love".into(),
                score: 1.0,
                threshold: 0.0,
            }],
            confidence: 1.0,
        })))
    };
    let sent = CompanionTurnCoordinator::new(&database, Some(&love()))
        .begin_send(
            &direct_send_command(&launched.value.conversation, "companion-edit-send", "I missed you."),
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        )
        .expect("send companion message");
    let turn_id = sent.value.turn.id;
    let attempt_id = sent.value.attempt.id;
    let mut turn = sent.value.turn;
    let operation = |value: &str| OperationToken {
        key: key(value),
        request_digest: ContentHash::parse("ef".repeat(32)).expect("digest"),
    };
    for (sequence, status) in [
        GenerationTurnStatus::Preparing,
        GenerationTurnStatus::ContextPrepared,
        GenerationTurnStatus::Running,
    ]
    .into_iter()
    .enumerate()
    {
        turn = database
            .append_event(
                turn_id,
                turn.revision,
                &operation(&format!("companion-edit-stage-{sequence}")),
                GenerationCheckpointEnvelope {
                    turn_id,
                    attempt_id,
                    job_id: None,
                    correlation_id: None,
                    sequence: u64::try_from(sequence + 1).expect("sequence"),
                    event: GenerationCheckpointEvent::Stage { status },
                },
                TimestampMillis::new(NOW.get() + 2 + i64::try_from(sequence).expect("time")),
            )
            .expect("advance companion turn")
            .value;
    }
    let conversation = ConversationReader::get(&database, launched.value.conversation.id)
        .expect("conversation")
        .conversation;
    let ConversationKind::Direct(details) = &conversation.kind else {
        panic!("expected direct conversation");
    };
    let model = match &details.model {
        SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => model.clone(),
        SnapshotSelection::Disabled => panic!("expected resolved model"),
    };
    let owner = crate::companion::companion_clock::companion_state_owner(&conversation)
        .expect("companion owner");
    let post_user = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    let reply_transition = crate::companion::companion_turn::companion_turn_transition(
        Some(&love()),
        "I missed you too.",
        &CancellationToken::new(),
        conversation.id,
        &post_user.state,
        &lettuce_companions::CompanionSoulConfig::default(),
        TimestampMillis::new(NOW.get() + 6),
    )
    .expect("reply transition");
    let mut reply_seed =
        lettuce_companions::CompanionTurnEffectSeed::from_transition(&reply_transition);
    reply_seed.actor = EffectActor::Companion;
    let reply_prepared = lettuce_companions::PreparedCompanionReply::new(
        owner,
        lettuce_companions::CompanionStateReplacement {
            state: reply_transition.current.clone(),
            applied_at: TimestampMillis::new(NOW.get() + 10),
        },
        reply_seed,
    )
    .expect("reply prepared");
    let finalized = database
        .finalize_companion_generation(
            turn_id,
            attempt_id,
            conversation.revision,
            turn.revision,
            &operation("companion-edit-finalize"),
            FinalizationDraft {
                parts: vec![MessagePart::Text {
                    text: "I missed you too.".into(),
                }],
                ordinal: 0,
                model: model.clone(),
                replay: None,
                outcome: GenerationCheckpointEvent::Completed,
                scene_follow_up: None,
            },
            UsageEventId::new(),
            reply_prepared,
            TimestampMillis::new(NOW.get() + 10),
        )
        .expect("finalize companion reply");
    let assistant_message_id = finalized.value.assistant_message.id;
    // The post-reply state (S2) and the fixed pre-state (S1) the companion draft keeps.
    let post_reply = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    let pre_state = lettuce_companions::CompanionTurnEffectRepository::companion_pre_state_for_message(
        &database,
        owner,
        assistant_message_id,
    )
    .expect("pre-state lookup")
    .expect("the reply has a log row");
    assert_eq!(
        pre_state, post_user.state,
        "the companion draft's pre-state is the post-user checkpoint"
    );
    // Edit the companion tail reply to an angry line and recompute.
    let after_reply = ConversationReader::get(&database, conversation.id)
        .expect("conversation")
        .conversation;
    let anger = ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
        labels: vec![EmotionLabelScore {
            label: "anger".into(),
            score: 1.0,
            threshold: 0.0,
        }],
        confidence: 1.0,
    })));
    let new_text = "Leave me alone.";
    let command = lettuce_conversations::EditMessage {
        conversation_id: conversation.id,
        message_id: assistant_message_id,
        expected_revision: after_reply.revision,
        operation: operation("companion-edit-apply"),
        draft: lettuce_conversations::MessageEditDraft {
            parts: vec![MessagePart::Text {
                text: new_text.into(),
            }],
            visibility: lettuce_conversations::MessageVisibility::Visible,
            pinned: false,
            scene_edited: false,
        },
    };
    let prepared = crate::companion::companion_turn::recompute_companion_tail(
        &database,
        Some(&anger),
        conversation.id,
        assistant_message_id,
        lettuce_conversations::MessageRole::Assistant,
        new_text,
        &CancellationToken::new(),
        TimestampMillis::new(NOW.get() + 20),
    )
    .expect("recompute")
    .expect("companion tail edit recomputes");
    database
        .edit_message_with_companion(&command, prepared, TimestampMillis::new(NOW.get() + 20))
        .expect("edit with companion");
    let edited = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    // Recomputed from S1 with the angry text — not stacked on the love reply.
    let expected = crate::companion::companion_turn::companion_turn_transition(
        Some(&ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
            labels: vec![EmotionLabelScore {
                label: "anger".into(),
                score: 1.0,
                threshold: 0.0,
            }],
            confidence: 1.0,
        })))),
        new_text,
        &CancellationToken::new(),
        conversation.id,
        &pre_state,
        &lettuce_companions::CompanionSoulConfig::default(),
        TimestampMillis::new(NOW.get() + 20),
    )
    .expect("expected transition")
    .current;
    assert_eq!(
        edited.state, expected,
        "the edit recomputes the companion effect from the pre-state"
    );
    assert_ne!(
        edited.state, post_reply.state,
        "the angry edit moved the state away from the love reply"
    );
    assert_eq!(
        edited.state.relationship_state.interaction_count,
        post_reply.state.relationship_state.interaction_count,
        "the edit recomputes from S1 (one application), it does not stack on the prior reply"
    );
}

#[tokio::test]
async fn regenerating_a_companion_reply_recomputes_from_the_pre_state_not_the_live_state() {
    use lettuce_companions::CompanionConversationFinalizer;
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "companion-swipe-effect");
    set_application_default_model(&database, model_id);
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.memory_policy = MemoryPolicy::Dynamic;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "companion-swipe-launch"), NOW)
        .expect("launch companion");
    let love = || {
        ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
            labels: vec![EmotionLabelScore {
                label: "love".into(),
                score: 1.0,
                threshold: 0.0,
            }],
            confidence: 1.0,
        })))
    };
    let sent = CompanionTurnCoordinator::new(&database, Some(&love()))
        .begin_send(
            &direct_send_command(&launched.value.conversation, "companion-swipe-send", "I missed you."),
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        )
        .expect("send companion message");
    let turn_id = sent.value.turn.id;
    let attempt_id = sent.value.attempt.id;
    let mut turn = sent.value.turn;
    let operation = |value: &str| OperationToken {
        key: key(value),
        request_digest: ContentHash::parse("ef".repeat(32)).expect("digest"),
    };
    for (sequence, status) in [
        GenerationTurnStatus::Preparing,
        GenerationTurnStatus::ContextPrepared,
        GenerationTurnStatus::Running,
    ]
    .into_iter()
    .enumerate()
    {
        turn = database
            .append_event(
                turn_id,
                turn.revision,
                &operation(&format!("companion-swipe-stage-{sequence}")),
                GenerationCheckpointEnvelope {
                    turn_id,
                    attempt_id,
                    job_id: None,
                    correlation_id: None,
                    sequence: u64::try_from(sequence + 1).expect("sequence"),
                    event: GenerationCheckpointEvent::Stage { status },
                },
                TimestampMillis::new(NOW.get() + 2 + i64::try_from(sequence).expect("time")),
            )
            .expect("advance companion turn")
            .value;
    }
    let conversation = ConversationReader::get(&database, launched.value.conversation.id)
        .expect("conversation")
        .conversation;
    let ConversationKind::Direct(details) = &conversation.kind else {
        panic!("expected direct conversation");
    };
    let model = match &details.model {
        SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => model.clone(),
        SnapshotSelection::Disabled => panic!("expected resolved model"),
    };
    let owner = crate::companion::companion_clock::companion_state_owner(&conversation)
        .expect("companion owner");
    let post_user = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    let reply_transition = crate::companion::companion_turn::companion_turn_transition(
        Some(&love()),
        "I missed you too.",
        &CancellationToken::new(),
        conversation.id,
        &post_user.state,
        &lettuce_companions::CompanionSoulConfig::default(),
        TimestampMillis::new(NOW.get() + 6),
    )
    .expect("reply transition");
    let mut reply_seed =
        lettuce_companions::CompanionTurnEffectSeed::from_transition(&reply_transition);
    reply_seed.actor = EffectActor::Companion;
    let reply_prepared = lettuce_companions::PreparedCompanionReply::new(
        owner,
        lettuce_companions::CompanionStateReplacement {
            state: reply_transition.current.clone(),
            applied_at: TimestampMillis::new(NOW.get() + 10),
        },
        reply_seed,
    )
    .expect("reply prepared");
    let finalized = database
        .finalize_companion_generation(
            turn_id,
            attempt_id,
            conversation.revision,
            turn.revision,
            &operation("companion-swipe-finalize"),
            FinalizationDraft {
                parts: vec![MessagePart::Text {
                    text: "I missed you too.".into(),
                }],
                ordinal: 0,
                model: model.clone(),
                replay: None,
                outcome: GenerationCheckpointEvent::Completed,
                scene_follow_up: None,
            },
            UsageEventId::new(),
            reply_prepared,
            TimestampMillis::new(NOW.get() + 10),
        )
        .expect("finalize companion reply");
    let assistant_message_id = finalized.value.assistant_message.id;
    let post_reply = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    let after_reply = ConversationReader::get(&database, conversation.id)
        .expect("conversation")
        .conversation;
    // A swipe/regenerate of the same message: prepare the companion reply with the
    // existing message id and an angry text. It must base on the pre-state S1.
    let anger = ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
        labels: vec![EmotionLabelScore {
            label: "anger".into(),
            score: 1.0,
            threshold: 0.0,
        }],
        confidence: 1.0,
    })));
    let prepared = crate::companion::companion_turn::prepare_companion_reply(
        &database,
        Some(&anger),
        &after_reply,
        conversation.id,
        Some(assistant_message_id),
        "Leave me alone.",
        &CancellationToken::new(),
        TimestampMillis::new(NOW.get() + 20),
    )
    .expect("prepare swipe")
    .expect("companion swipe recomputes");
    let (_owner, replacement, _seed) = prepared.into_parts();
    let expected = crate::companion::companion_turn::companion_turn_transition(
        Some(&ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
            labels: vec![EmotionLabelScore {
                label: "anger".into(),
                score: 1.0,
                threshold: 0.0,
            }],
            confidence: 1.0,
        })))),
        "Leave me alone.",
        &CancellationToken::new(),
        conversation.id,
        &post_user.state,
        &lettuce_companions::CompanionSoulConfig::default(),
        TimestampMillis::new(NOW.get() + 20),
    )
    .expect("expected transition")
    .current;
    assert_eq!(
        replacement.state, expected,
        "the swipe recomputes from the post-user pre-state, not the live state"
    );
    assert_ne!(
        replacement.state, post_reply.state,
        "the angry swipe differs from the love reply it replaces"
    );
    assert_eq!(
        replacement.state.relationship_state.interaction_count,
        post_reply.state.relationship_state.interaction_count,
        "the swipe starts from S1 (one application), it does not stack on the prior reply"
    );
}

#[tokio::test]
async fn switching_a_companion_candidate_recomputes_its_effect_from_the_pre_state() {
    use lettuce_companions::{CompanionConversationEditor, CompanionConversationFinalizer};
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "companion-choose-effect");
    set_application_default_model(&database, model_id);
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.memory_policy = MemoryPolicy::Dynamic;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "companion-choose-launch"), NOW)
        .expect("launch companion");
    let love = || {
        ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
            labels: vec![EmotionLabelScore {
                label: "love".into(),
                score: 1.0,
                threshold: 0.0,
            }],
            confidence: 1.0,
        })))
    };
    let sent = CompanionTurnCoordinator::new(&database, Some(&love()))
        .begin_send(
            &direct_send_command(&launched.value.conversation, "companion-choose-send", "I missed you."),
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        )
        .expect("send companion message");
    let turn_id = sent.value.turn.id;
    let attempt_id = sent.value.attempt.id;
    let mut turn = sent.value.turn;
    let operation = |value: &str| OperationToken {
        key: key(value),
        request_digest: ContentHash::parse("ef".repeat(32)).expect("digest"),
    };
    for (sequence, status) in [
        GenerationTurnStatus::Preparing,
        GenerationTurnStatus::ContextPrepared,
        GenerationTurnStatus::Running,
    ]
    .into_iter()
    .enumerate()
    {
        turn = database
            .append_event(
                turn_id,
                turn.revision,
                &operation(&format!("companion-choose-stage-{sequence}")),
                GenerationCheckpointEnvelope {
                    turn_id,
                    attempt_id,
                    job_id: None,
                    correlation_id: None,
                    sequence: u64::try_from(sequence + 1).expect("sequence"),
                    event: GenerationCheckpointEvent::Stage { status },
                },
                TimestampMillis::new(NOW.get() + 2 + i64::try_from(sequence).expect("time")),
            )
            .expect("advance companion turn")
            .value;
    }
    let conversation = ConversationReader::get(&database, launched.value.conversation.id)
        .expect("conversation")
        .conversation;
    let ConversationKind::Direct(details) = &conversation.kind else {
        panic!("expected direct conversation");
    };
    let model = match &details.model {
        SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => model.clone(),
        SnapshotSelection::Disabled => panic!("expected resolved model"),
    };
    let owner = crate::companion::companion_clock::companion_state_owner(&conversation)
        .expect("companion owner");
    let post_user = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    let reply_transition = crate::companion::companion_turn::companion_turn_transition(
        Some(&love()),
        "I missed you too.",
        &CancellationToken::new(),
        conversation.id,
        &post_user.state,
        &lettuce_companions::CompanionSoulConfig::default(),
        TimestampMillis::new(NOW.get() + 6),
    )
    .expect("reply transition");
    let mut reply_seed =
        lettuce_companions::CompanionTurnEffectSeed::from_transition(&reply_transition);
    reply_seed.actor = EffectActor::Companion;
    let reply_prepared = lettuce_companions::PreparedCompanionReply::new(
        owner,
        lettuce_companions::CompanionStateReplacement {
            state: reply_transition.current.clone(),
            applied_at: TimestampMillis::new(NOW.get() + 10),
        },
        reply_seed,
    )
    .expect("reply prepared");
    let finalized = database
        .finalize_companion_generation(
            turn_id,
            attempt_id,
            conversation.revision,
            turn.revision,
            &operation("companion-choose-finalize"),
            FinalizationDraft {
                parts: vec![MessagePart::Text {
                    text: "I missed you too.".into(),
                }],
                ordinal: 0,
                model: model.clone(),
                replay: None,
                outcome: GenerationCheckpointEvent::Completed,
                scene_follow_up: None,
            },
            UsageEventId::new(),
            reply_prepared,
            TimestampMillis::new(NOW.get() + 10),
        )
        .expect("finalize companion reply");
    let assistant_message_id = finalized.value.assistant_message.id;
    let candidate_id = finalized.value.candidate.id;
    let post_reply = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    let after_reply = ConversationReader::get(&database, conversation.id)
        .expect("conversation")
        .conversation;
    // Switch the candidate (here back to the finalized one) with an angry recompute;
    // the effect must come from the pre-state S1, not the live post-reply state.
    let anger = ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
        labels: vec![EmotionLabelScore {
            label: "anger".into(),
            score: 1.0,
            threshold: 0.0,
        }],
        confidence: 1.0,
    })));
    let new_text = "Leave me alone.";
    let command = lettuce_conversations::ChooseCandidate {
        conversation_id: conversation.id,
        message_id: assistant_message_id,
        candidate_id,
        expected_revision: after_reply.revision,
        operation: operation("companion-choose-apply"),
    };
    let prepared = crate::companion::companion_turn::recompute_companion_tail(
        &database,
        Some(&anger),
        conversation.id,
        assistant_message_id,
        lettuce_conversations::MessageRole::Assistant,
        new_text,
        &CancellationToken::new(),
        TimestampMillis::new(NOW.get() + 20),
    )
    .expect("recompute")
    .expect("companion candidate switch recomputes");
    database
        .choose_candidate_with_companion(&command, prepared, TimestampMillis::new(NOW.get() + 20))
        .expect("choose with companion");
    let switched = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    let expected = crate::companion::companion_turn::companion_turn_transition(
        Some(&ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
            labels: vec![EmotionLabelScore {
                label: "anger".into(),
                score: 1.0,
                threshold: 0.0,
            }],
            confidence: 1.0,
        })))),
        new_text,
        &CancellationToken::new(),
        conversation.id,
        &post_user.state,
        &lettuce_companions::CompanionSoulConfig::default(),
        TimestampMillis::new(NOW.get() + 20),
    )
    .expect("expected transition")
    .current;
    assert_eq!(
        switched.state, expected,
        "the candidate switch recomputes the companion effect from the pre-state"
    );
    assert_eq!(
        switched.state.relationship_state.interaction_count,
        post_reply.state.relationship_state.interaction_count,
        "the switch recomputes from S1 (one application), it does not stack"
    );
}

#[tokio::test]
async fn deleting_the_companion_tail_reverts_to_its_pre_state() {
    use lettuce_companions::CompanionConversationFinalizer;
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "companion-delete-effect");
    set_application_default_model(&database, model_id);
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.memory_policy = MemoryPolicy::Dynamic;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "companion-delete-launch"), NOW)
        .expect("launch companion");
    let love = || {
        ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
            labels: vec![EmotionLabelScore {
                label: "love".into(),
                score: 1.0,
                threshold: 0.0,
            }],
            confidence: 1.0,
        })))
    };
    let sent = CompanionTurnCoordinator::new(&database, Some(&love()))
        .begin_send(
            &direct_send_command(&launched.value.conversation, "companion-delete-send", "I missed you."),
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        )
        .expect("send companion message");
    let user_message_id = match &sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => *message_id,
        _ => panic!("expected user input"),
    };
    let turn_id = sent.value.turn.id;
    let attempt_id = sent.value.attempt.id;
    let mut turn = sent.value.turn;
    let operation = |value: &str| OperationToken {
        key: key(value),
        request_digest: ContentHash::parse("ef".repeat(32)).expect("digest"),
    };
    for (sequence, status) in [
        GenerationTurnStatus::Preparing,
        GenerationTurnStatus::ContextPrepared,
        GenerationTurnStatus::Running,
    ]
    .into_iter()
    .enumerate()
    {
        turn = database
            .append_event(
                turn_id,
                turn.revision,
                &operation(&format!("companion-delete-stage-{sequence}")),
                GenerationCheckpointEnvelope {
                    turn_id,
                    attempt_id,
                    job_id: None,
                    correlation_id: None,
                    sequence: u64::try_from(sequence + 1).expect("sequence"),
                    event: GenerationCheckpointEvent::Stage { status },
                },
                TimestampMillis::new(NOW.get() + 2 + i64::try_from(sequence).expect("time")),
            )
            .expect("advance companion turn")
            .value;
    }
    let conversation = ConversationReader::get(&database, launched.value.conversation.id)
        .expect("conversation")
        .conversation;
    let ConversationKind::Direct(details) = &conversation.kind else {
        panic!("expected direct conversation");
    };
    let model = match &details.model {
        SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => model.clone(),
        SnapshotSelection::Disabled => panic!("expected resolved model"),
    };
    let owner = crate::companion::companion_clock::companion_state_owner(&conversation)
        .expect("companion owner");
    let post_user = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    let reply_transition = crate::companion::companion_turn::companion_turn_transition(
        Some(&love()),
        "I missed you too.",
        &CancellationToken::new(),
        conversation.id,
        &post_user.state,
        &lettuce_companions::CompanionSoulConfig::default(),
        TimestampMillis::new(NOW.get() + 6),
    )
    .expect("reply transition");
    let mut reply_seed =
        lettuce_companions::CompanionTurnEffectSeed::from_transition(&reply_transition);
    reply_seed.actor = EffectActor::Companion;
    let reply_prepared = lettuce_companions::PreparedCompanionReply::new(
        owner,
        lettuce_companions::CompanionStateReplacement {
            state: reply_transition.current.clone(),
            applied_at: TimestampMillis::new(NOW.get() + 10),
        },
        reply_seed,
    )
    .expect("reply prepared");
    let finalized = database
        .finalize_companion_generation(
            turn_id,
            attempt_id,
            conversation.revision,
            turn.revision,
            &operation("companion-delete-finalize"),
            FinalizationDraft {
                parts: vec![MessagePart::Text {
                    text: "I missed you too.".into(),
                }],
                ordinal: 0,
                model: model.clone(),
                replay: None,
                outcome: GenerationCheckpointEvent::Completed,
                scene_follow_up: None,
            },
            UsageEventId::new(),
            reply_prepared,
            TimestampMillis::new(NOW.get() + 10),
        )
        .expect("finalize companion reply");
    let assistant_message_id = finalized.value.assistant_message.id;
    let post_reply = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    assert_ne!(
        post_reply.state, post_user.state,
        "the reply advanced the state away from the post-user checkpoint"
    );
    // Delete the companion tail reply → the companion state reverts to its
    // pre-state (the post-user checkpoint S1).
    let after_reply = ConversationReader::get(&database, conversation.id)
        .expect("conversation")
        .conversation;
    // Only the last message of a companion chat may be deleted or edited.
    assert_eq!(
        ConversationRepository::delete_message(
            &database,
            &lettuce_conversations::TombstoneMessage {
                conversation_id: conversation.id,
                message_id: user_message_id,
                expected_revision: after_reply.revision,
                operation: operation("companion-delete-middle"),
                descendants: lettuce_conversations::DescendantPolicy::Preserve,
            },
            TimestampMillis::new(NOW.get() + 15),
        )
        .expect_err("a message in the middle cannot be deleted"),
        lettuce_conversations::ConversationRepositoryError::Unsupported {
            reason: lettuce_conversations::COMPANION_DELETE_ONLY_LAST,
        }
    );
    assert_eq!(
        ConversationRepository::edit_message(
            &database,
            &lettuce_conversations::EditMessage {
                conversation_id: conversation.id,
                message_id: user_message_id,
                expected_revision: after_reply.revision,
                operation: operation("companion-edit-middle"),
                draft: lettuce_conversations::MessageEditDraft {
                    parts: vec![MessagePart::Text {
                        text: "Changed.".into(),
                    }],
                    visibility: lettuce_conversations::MessageVisibility::Visible,
                    pinned: false,
                    scene_edited: false,
                },
            },
            TimestampMillis::new(NOW.get() + 15),
        )
        .expect_err("a message in the middle cannot be edited"),
        lettuce_conversations::ConversationRepositoryError::Unsupported {
            reason: lettuce_conversations::COMPANION_EDIT_ONLY_LAST,
        }
    );
    ConversationRepository::delete_message(
        &database,
        &lettuce_conversations::TombstoneMessage {
            conversation_id: conversation.id,
            message_id: assistant_message_id,
            expected_revision: after_reply.revision,
            operation: operation("companion-delete-apply"),
            descendants: lettuce_conversations::DescendantPolicy::Preserve,
        },
        TimestampMillis::new(NOW.get() + 20),
    )
    .expect("delete companion tail");
    let reverted = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    assert_eq!(
        reverted.state, post_user.state,
        "deleting the companion tail reverts to the reply's pre-state (post-user)"
    );
    // Deletes chain: the user message is now the last one and falls back to the start.
    let after_delete = ConversationReader::get(&database, conversation.id)
        .expect("conversation")
        .conversation;
    ConversationRepository::delete_message(
        &database,
        &lettuce_conversations::TombstoneMessage {
            conversation_id: conversation.id,
            message_id: user_message_id,
            expected_revision: after_delete.revision,
            operation: operation("companion-delete-user"),
            descendants: lettuce_conversations::DescendantPolicy::Preserve,
        },
        TimestampMillis::new(NOW.get() + 30),
    )
    .expect("delete the user message, now the last one");
    let start = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    assert_eq!(start.state.relationship_state.interaction_count, 0);
    assert!(start.state.active_signals.is_empty());
}

#[tokio::test]
async fn editing_a_companion_tail_without_a_checkpoint_tracks_from_the_current_state() {
    // Simulates an existing/pre-patch chat: a companion reply committed via the
    // plain finalize (no companion draft, no pre-state). Editing that tail must
    // not skip silently — it bases on the current state and writes a first
    // checkpoint so the message starts tracking.
    use lettuce_companions::{CompanionConversationEditor, CompanionTurnEffectRepository};
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "companion-nocp-effect");
    set_application_default_model(&database, model_id);
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.memory_policy = MemoryPolicy::Dynamic;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "companion-nocp-launch"), NOW)
        .expect("launch companion");
    let love = ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
        labels: vec![EmotionLabelScore {
            label: "love".into(),
            score: 1.0,
            threshold: 0.0,
        }],
        confidence: 1.0,
    })));
    let sent = CompanionTurnCoordinator::new(&database, Some(&love))
        .begin_send(
            &direct_send_command(&launched.value.conversation, "companion-nocp-send", "I missed you."),
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        )
        .expect("send companion message");
    let turn_id = sent.value.turn.id;
    let attempt_id = sent.value.attempt.id;
    let mut turn = sent.value.turn;
    let operation = |value: &str| OperationToken {
        key: key(value),
        request_digest: ContentHash::parse("ef".repeat(32)).expect("digest"),
    };
    for (sequence, status) in [
        GenerationTurnStatus::Preparing,
        GenerationTurnStatus::ContextPrepared,
        GenerationTurnStatus::Running,
    ]
    .into_iter()
    .enumerate()
    {
        turn = database
            .append_event(
                turn_id,
                turn.revision,
                &operation(&format!("companion-nocp-stage-{sequence}")),
                GenerationCheckpointEnvelope {
                    turn_id,
                    attempt_id,
                    job_id: None,
                    correlation_id: None,
                    sequence: u64::try_from(sequence + 1).expect("sequence"),
                    event: GenerationCheckpointEvent::Stage { status },
                },
                TimestampMillis::new(NOW.get() + 2 + i64::try_from(sequence).expect("time")),
            )
            .expect("advance companion turn")
            .value;
    }
    let conversation = ConversationReader::get(&database, launched.value.conversation.id)
        .expect("conversation")
        .conversation;
    let ConversationKind::Direct(details) = &conversation.kind else {
        panic!("expected direct conversation");
    };
    let model = match &details.model {
        SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => model.clone(),
        SnapshotSelection::Disabled => panic!("expected resolved model"),
    };
    let owner = crate::companion::companion_clock::companion_state_owner(&conversation)
        .expect("companion owner");
    // PLAIN finalize → assistant message with NO companion draft (pre-patch style).
    let finalized = database
        .finalize_generation(
            turn_id,
            attempt_id,
            conversation.revision,
            turn.revision,
            &operation("companion-nocp-finalize"),
            FinalizationDraft {
                parts: vec![MessagePart::Text {
                    text: "I missed you too.".into(),
                }],
                ordinal: 0,
                model,
                replay: None,
                outcome: GenerationCheckpointEvent::Completed,
                scene_follow_up: None,
            },
            UsageEventId::new(),
            TimestampMillis::new(NOW.get() + 10),
        )
        .expect("plain finalize");
    let assistant_message_id = finalized.value.assistant_message.id;
    let current = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    // No companion checkpoint exists for the message yet.
    let checkpoint = CompanionTurnEffectRepository::companion_pre_state_for_message(
        &database,
        owner,
        assistant_message_id,
    )
    .expect("lookup");
    assert!(checkpoint.is_none(), "a plain-finalized reply has no log row");
    // Edit the tail: with no checkpoint it bases on the current state and tracks.
    let after = ConversationReader::get(&database, conversation.id)
        .expect("conversation")
        .conversation;
    let anger = ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
        labels: vec![EmotionLabelScore {
            label: "anger".into(),
            score: 1.0,
            threshold: 0.0,
        }],
        confidence: 1.0,
    })));
    let new_text = "Leave me alone.";
    let command = lettuce_conversations::EditMessage {
        conversation_id: conversation.id,
        message_id: assistant_message_id,
        expected_revision: after.revision,
        operation: operation("companion-nocp-edit"),
        draft: lettuce_conversations::MessageEditDraft {
            parts: vec![MessagePart::Text {
                text: new_text.into(),
            }],
            visibility: lettuce_conversations::MessageVisibility::Visible,
            pinned: false,
            scene_edited: false,
        },
    };
    let prepared = crate::companion::companion_turn::recompute_companion_tail(
        &database,
        Some(&anger),
        conversation.id,
        assistant_message_id,
        lettuce_conversations::MessageRole::Assistant,
        new_text,
        &CancellationToken::new(),
        TimestampMillis::new(NOW.get() + 20),
    )
    .expect("recompute")
    .expect("tracks from current state when there is no checkpoint");
    database
        .edit_message_with_companion(&command, prepared, TimestampMillis::new(NOW.get() + 20))
        .expect("edit with companion");
    let tracked = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    let expected = crate::companion::companion_turn::companion_turn_transition(
        Some(&ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
            labels: vec![EmotionLabelScore {
                label: "anger".into(),
                score: 1.0,
                threshold: 0.0,
            }],
            confidence: 1.0,
        })))),
        new_text,
        &CancellationToken::new(),
        conversation.id,
        &current.state,
        &lettuce_companions::CompanionSoulConfig::default(),
        TimestampMillis::new(NOW.get() + 20),
    )
    .expect("expected transition")
    .current;
    assert_eq!(
        tracked.state, expected,
        "with no checkpoint the edit tracks from the current state"
    );
    // A first checkpoint now exists for the message.
    let checkpoint_after = CompanionTurnEffectRepository::companion_pre_state_for_message(
        &database,
        owner,
        assistant_message_id,
    )
    .expect("lookup");
    assert_eq!(
        checkpoint_after.expect("a first log row was written"),
        current.state,
        "the first checkpoint is the state the edit based on"
    );
}

#[tokio::test]
async fn rewinding_past_the_companion_reply_reverts_the_state_to_the_anchor() {
    use lettuce_companions::CompanionConversationFinalizer;
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "companion-rewind-effect");
    set_application_default_model(&database, model_id);
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.memory_policy = MemoryPolicy::Dynamic;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "companion-rewind-launch"), NOW)
        .expect("launch companion");
    let love = || {
        ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
            labels: vec![EmotionLabelScore {
                label: "love".into(),
                score: 1.0,
                threshold: 0.0,
            }],
            confidence: 1.0,
        })))
    };
    let sent = CompanionTurnCoordinator::new(&database, Some(&love()))
        .begin_send(
            &direct_send_command(&launched.value.conversation, "companion-rewind-send", "I missed you."),
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        )
        .expect("send companion message");
    let turn_id = sent.value.turn.id;
    let attempt_id = sent.value.attempt.id;
    let user_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        _ => panic!("expected user input"),
    };
    let mut turn = sent.value.turn;
    let operation = |value: &str| OperationToken {
        key: key(value),
        request_digest: ContentHash::parse("ef".repeat(32)).expect("digest"),
    };
    for (sequence, status) in [
        GenerationTurnStatus::Preparing,
        GenerationTurnStatus::ContextPrepared,
        GenerationTurnStatus::Running,
    ]
    .into_iter()
    .enumerate()
    {
        turn = database
            .append_event(
                turn_id,
                turn.revision,
                &operation(&format!("companion-rewind-stage-{sequence}")),
                GenerationCheckpointEnvelope {
                    turn_id,
                    attempt_id,
                    job_id: None,
                    correlation_id: None,
                    sequence: u64::try_from(sequence + 1).expect("sequence"),
                    event: GenerationCheckpointEvent::Stage { status },
                },
                TimestampMillis::new(NOW.get() + 2 + i64::try_from(sequence).expect("time")),
            )
            .expect("advance companion turn")
            .value;
    }
    let conversation = ConversationReader::get(&database, launched.value.conversation.id)
        .expect("conversation")
        .conversation;
    let ConversationKind::Direct(details) = &conversation.kind else {
        panic!("expected direct conversation");
    };
    let model = match &details.model {
        SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => model.clone(),
        SnapshotSelection::Disabled => panic!("expected resolved model"),
    };
    let owner = crate::companion::companion_clock::companion_state_owner(&conversation)
        .expect("companion owner");
    let post_user = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    let reply_transition = crate::companion::companion_turn::companion_turn_transition(
        Some(&love()),
        "I missed you too.",
        &CancellationToken::new(),
        conversation.id,
        &post_user.state,
        &lettuce_companions::CompanionSoulConfig::default(),
        TimestampMillis::new(NOW.get() + 6),
    )
    .expect("reply transition");
    let mut reply_seed =
        lettuce_companions::CompanionTurnEffectSeed::from_transition(&reply_transition);
    reply_seed.actor = EffectActor::Companion;
    let reply_prepared = lettuce_companions::PreparedCompanionReply::new(
        owner,
        lettuce_companions::CompanionStateReplacement {
            state: reply_transition.current.clone(),
            applied_at: TimestampMillis::new(NOW.get() + 10),
        },
        reply_seed,
    )
    .expect("reply prepared");
    database
        .finalize_companion_generation(
            turn_id,
            attempt_id,
            conversation.revision,
            turn.revision,
            &operation("companion-rewind-finalize"),
            FinalizationDraft {
                parts: vec![MessagePart::Text {
                    text: "I missed you too.".into(),
                }],
                ordinal: 0,
                model,
                replay: None,
                outcome: GenerationCheckpointEvent::Completed,
                scene_follow_up: None,
            },
            UsageEventId::new(),
            reply_prepared,
            TimestampMillis::new(NOW.get() + 10),
        )
        .expect("finalize companion reply");
    let post_reply = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    assert_ne!(post_reply.state, post_user.state, "the reply advanced the state");
    // Rewind past the companion reply (anchor = the user message): the reply is
    // removed and the companion state returns to how it stood right after the user
    // message (the reply's pre-state).
    let current = ConversationReader::get(&database, conversation.id)
        .expect("conversation")
        .conversation;
    crate::DynamicMemoryDeleteAfterCoordinator::new(&database)
        .delete_after(
            &crate::DeleteAfterMessages {
                conversation_id: conversation.id,
                after_message_id: user_message_id,
                expected_revision: current.revision,
                operation: OperationToken {
                    key: key("companion-rewind-delete-after"),
                    request_digest: ContentHash::parse("fa".repeat(32)).expect("digest"),
                },
                summary_message_interval: 20,
            },
            TimestampMillis::new(NOW.get() + 20),
        )
        .expect("rewind past the reply");
    let reverted = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    assert_eq!(
        reverted.state, post_user.state,
        "rewinding past the reply returns the companion state to the post-user anchor"
    );
}

#[tokio::test]
async fn selecting_and_forking_branches_restores_the_companion_state_to_each_branch_tail() {
    use lettuce_companions::CompanionConversationFinalizer;
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "companion-branch-effect");
    set_application_default_model(&database, model_id);
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.memory_policy = MemoryPolicy::Dynamic;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "companion-branch-launch"), NOW)
        .expect("launch companion");
    let love = || {
        ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
            labels: vec![EmotionLabelScore {
                label: "love".into(),
                score: 1.0,
                threshold: 0.0,
            }],
            confidence: 1.0,
        })))
    };
    let sent = CompanionTurnCoordinator::new(&database, Some(&love()))
        .begin_send(
            &direct_send_command(&launched.value.conversation, "companion-branch-send", "I missed you."),
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        )
        .expect("send companion message");
    let turn_id = sent.value.turn.id;
    let attempt_id = sent.value.attempt.id;
    let user_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        _ => panic!("expected user input"),
    };
    let mut turn = sent.value.turn;
    let operation = |value: &str| OperationToken {
        key: key(value),
        request_digest: ContentHash::parse("ef".repeat(32)).expect("digest"),
    };
    for (sequence, status) in [
        GenerationTurnStatus::Preparing,
        GenerationTurnStatus::ContextPrepared,
        GenerationTurnStatus::Running,
    ]
    .into_iter()
    .enumerate()
    {
        turn = database
            .append_event(
                turn_id,
                turn.revision,
                &operation(&format!("companion-branch-stage-{sequence}")),
                GenerationCheckpointEnvelope {
                    turn_id,
                    attempt_id,
                    job_id: None,
                    correlation_id: None,
                    sequence: u64::try_from(sequence + 1).expect("sequence"),
                    event: GenerationCheckpointEvent::Stage { status },
                },
                TimestampMillis::new(NOW.get() + 2 + i64::try_from(sequence).expect("time")),
            )
            .expect("advance companion turn")
            .value;
    }
    let conversation = ConversationReader::get(&database, launched.value.conversation.id)
        .expect("conversation")
        .conversation;
    let ConversationKind::Direct(details) = &conversation.kind else {
        panic!("expected direct conversation");
    };
    let model = match &details.model {
        SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => model.clone(),
        SnapshotSelection::Disabled => panic!("expected resolved model"),
    };
    let owner = crate::companion::companion_clock::companion_state_owner(&conversation)
        .expect("companion owner");
    let post_user = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    let reply_transition = crate::companion::companion_turn::companion_turn_transition(
        Some(&love()),
        "I missed you too.",
        &CancellationToken::new(),
        conversation.id,
        &post_user.state,
        &lettuce_companions::CompanionSoulConfig::default(),
        TimestampMillis::new(NOW.get() + 6),
    )
    .expect("reply transition");
    let mut reply_seed =
        lettuce_companions::CompanionTurnEffectSeed::from_transition(&reply_transition);
    reply_seed.actor = EffectActor::Companion;
    let reply_prepared = lettuce_companions::PreparedCompanionReply::new(
        owner,
        lettuce_companions::CompanionStateReplacement {
            state: reply_transition.current.clone(),
            applied_at: TimestampMillis::new(NOW.get() + 10),
        },
        reply_seed,
    )
    .expect("reply prepared");
    database
        .finalize_companion_generation(
            turn_id,
            attempt_id,
            conversation.revision,
            turn.revision,
            &operation("companion-branch-finalize"),
            FinalizationDraft {
                parts: vec![MessagePart::Text {
                    text: "I missed you too.".into(),
                }],
                ordinal: 0,
                model,
                replay: None,
                outcome: GenerationCheckpointEvent::Completed,
                scene_follow_up: None,
            },
            UsageEventId::new(),
            reply_prepared,
            TimestampMillis::new(NOW.get() + 10),
        )
        .expect("finalize companion reply");
    let post_reply = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    assert_ne!(post_reply.state, post_user.state, "the reply advanced the state");

    // Fork at the user message: the new branch's tail is that message, so the
    // per-conversation companion state must follow it back to the post-user
    // state, not stay on the root branch's post-reply tail.
    let root = ConversationReader::get(&database, conversation.id)
        .expect("conversation")
        .conversation;
    let root_branch = root.active_branch_id;
    let forked = database
        .fork_branch(
            &lettuce_conversations::ForkBranch {
                conversation_id: conversation.id,
                source_branch_id: root_branch,
                at_message_id: Some(user_message_id),
                expected_revision: root.revision,
                operation: operation("companion-branch-fork"),
            },
            TimestampMillis::new(NOW.get() + 20),
        )
        .expect("fork at the user message")
        .value;
    // The fork's last message is continued on the root branch, so it stays locked.
    let forked_conversation = ConversationReader::get(&database, conversation.id)
        .expect("conversation")
        .conversation;
    assert_eq!(forked_conversation.active_branch_id, forked.branch.id);
    assert_eq!(
        ConversationRepository::edit_message(
            &database,
            &lettuce_conversations::EditMessage {
                conversation_id: conversation.id,
                message_id: user_message_id,
                expected_revision: forked_conversation.revision,
                operation: operation("companion-branch-fork-edit"),
                draft: lettuce_conversations::MessageEditDraft {
                    parts: vec![MessagePart::Text {
                        text: "Changed.".into(),
                    }],
                    visibility: lettuce_conversations::MessageVisibility::Visible,
                    pinned: false,
                    scene_edited: false,
                },
            },
            TimestampMillis::new(NOW.get() + 21),
        )
        .expect_err("a message another branch continues from cannot be edited"),
        lettuce_conversations::ConversationRepositoryError::Unsupported {
            reason: lettuce_conversations::COMPANION_EDIT_ONLY_LAST,
        }
    );
    let on_fork = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    assert_eq!(
        on_fork.state, post_user.state,
        "forking at the user message restores the companion state to that branch tail"
    );

    // Select the root branch again: its tail is the reply, so the state must
    // return to the post-reply state the fork left behind.
    database
        .select_branch(
            &lettuce_conversations::SelectBranch {
                conversation_id: conversation.id,
                branch_id: root_branch,
                expected_revision: forked.conversation.revision,
                operation: operation("companion-branch-select-root"),
            },
            TimestampMillis::new(NOW.get() + 30),
        )
        .expect("select the root branch");
    let on_root = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    assert_eq!(
        on_root.state, post_reply.state,
        "selecting the root branch restores the companion state to its reply tail"
    );

    // Fork a child off the reply (the root head), then delete the reply on the
    // root branch. The reply is another branch's fork point, so it is preserved
    // for that child while the root retreats to the user message. The two
    // branches then hold different companion states: the root is back on the
    // post-user anchor, and selecting the child restores to its preserved fork
    // tail's post-reply state.
    let root_again = ConversationReader::get(&database, conversation.id)
        .expect("conversation")
        .conversation;
    let child = database
        .fork_branch(
            &lettuce_conversations::ForkBranch {
                conversation_id: conversation.id,
                source_branch_id: root_branch,
                at_message_id: None,
                expected_revision: root_again.revision,
                operation: operation("companion-branch-child-fork"),
            },
            TimestampMillis::new(NOW.get() + 40),
        )
        .expect("fork at the reply")
        .value;
    let child_branch = child.branch.id;
    database
        .select_branch(
            &lettuce_conversations::SelectBranch {
                conversation_id: conversation.id,
                branch_id: root_branch,
                expected_revision: child.conversation.revision,
                operation: operation("companion-branch-reselect-root"),
            },
            TimestampMillis::new(NOW.get() + 50),
        )
        .expect("reselect the root branch");
    let before_delete = ConversationReader::get(&database, conversation.id)
        .expect("conversation")
        .conversation;
    crate::DynamicMemoryDeleteAfterCoordinator::new(&database)
        .delete_after(
            &crate::DeleteAfterMessages {
                conversation_id: conversation.id,
                after_message_id: user_message_id,
                expected_revision: before_delete.revision,
                operation: OperationToken {
                    key: key("companion-branch-child-delete"),
                    request_digest: ContentHash::parse("fb".repeat(32)).expect("digest"),
                },
                summary_message_interval: 20,
            },
            TimestampMillis::new(NOW.get() + 60),
        )
        .expect("delete the reply on the root branch");
    let after_delete = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    assert_eq!(
        after_delete.state, post_user.state,
        "deleting the reply reverts the root branch to the post-user anchor"
    );
    let after_delete_conversation = ConversationReader::get(&database, conversation.id)
        .expect("conversation")
        .conversation;
    database
        .select_branch(
            &lettuce_conversations::SelectBranch {
                conversation_id: conversation.id,
                branch_id: child_branch,
                expected_revision: after_delete_conversation.revision,
                operation: operation("companion-branch-select-child"),
            },
            TimestampMillis::new(NOW.get() + 70),
        )
        .expect("select the child branch");
    let on_child = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    assert_eq!(
        on_child.state, post_reply.state,
        "selecting the child restores to its preserved fork tail's post-reply state"
    );
    assert_ne!(
        on_child.state, post_user.state,
        "the child and the root branch hold different companion states"
    );
}

#[test]
fn companion_turn_coordinator_classifies_once_and_replays_without_state_drift() {
    let database = database_with_builtins();
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "coordinator-launch"), NOW)
        .expect("launch");
    let command = direct_send_command(
        &launched.value.conversation,
        "coordinator-send",
        "I love spending time with you.",
    );
    let engine = ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
        labels: vec![EmotionLabelScore {
            label: "love".into(),
            score: 1.0,
            threshold: 0.438_098_16,
        }],
        confidence: 1.0,
    })));
    let coordinator = CompanionTurnCoordinator::new(&database, Some(&engine));
    let first = coordinator
        .begin_send(
            &command,
            TimestampMillis::new(NOW.get() + 10),
            &CancellationToken::new(),
        )
        .expect("send");
    let replay = coordinator
        .begin_send(
            &command,
            TimestampMillis::new(NOW.get() + 99),
            &CancellationToken::new(),
        )
        .expect("replay");
    assert_eq!(engine.calls(), 1);
    assert_eq!(replay.operation, first.operation);
    let mut changed = command.clone();
    changed.operation.request_digest = ContentHash::parse("cd".repeat(32)).expect("digest");
    assert!(matches!(
        coordinator.begin_send(
            &changed,
            TimestampMillis::new(NOW.get() + 100),
            &CancellationToken::new(),
        ),
        Err(crate::CompanionTurnError::Conversation(
            lettuce_conversations::ConversationRepositoryError::Conflict
        ))
    ));
    assert_eq!(engine.calls(), 1);

    let state = CompanionStateRepository::get(
        &database,
        CompanionStateOwner {
            conversation_id: launched.value.conversation.id,
            character_id,
            persona_id: None,
        },
    )
    .expect("state")
    .expect("companion state");
    assert_eq!(state.state.active_signals, ["emotion:love"]);
    assert_eq!(state.state.relationship_state.interaction_count, 1);
}

#[tokio::test]
async fn companion_cancellation_keeps_the_state_and_a_tail_edit_recomputes_it() {
    use lettuce_conversations::{
        CancelGeneration, EditMessage, MessageEditDraft, MessageVisibility, SettleCancellation,
    };
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "companion-edit");
    set_application_default_model(&database, model_id);
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.memory_policy = MemoryPolicy::Dynamic;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "companion-edit-launch"), NOW)
        .expect("launch companion");
    let owner = CompanionStateOwner {
        conversation_id: launched.value.conversation.id,
        character_id,
        persona_id: None,
    };

    // Send a warm message; no finalize, so the user message stays the tail.
    let love = ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
        labels: vec![EmotionLabelScore {
            label: "love".into(),
            score: 1.0,
            threshold: 0.0,
        }],
        confidence: 1.0,
    })));
    let sent = CompanionTurnCoordinator::new(&database, Some(&love))
        .begin_send(
            &direct_send_command(&launched.value.conversation, "edit-send", "I love you."),
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        )
        .expect("send");
    let user_message_id = match &sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => *message_id,
        _ => panic!("expected user input"),
    };
    let sent_state = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    assert_eq!(sent_state.state.active_signals, ["emotion:love"]);
    assert_eq!(sent_state.state.relationship_state.interaction_count, 1);

    // Fully abort the turn (no committed reply): the log is left untouched.
    let digest = || ContentHash::parse("cd".repeat(32)).expect("digest");
    let requested = ConversationRepository::request_cancellation(
        &database,
        &CancelGeneration {
            conversation_id: owner.conversation_id,
            turn_id: sent.value.turn.id,
            attempt_id: sent.value.attempt.id,
            expected_revision: ConversationReader::get(&database, owner.conversation_id)
                .expect("conversation")
                .conversation
                .revision,
            expected_turn_revision: Revision::INITIAL,
            operation: OperationToken {
                key: key("cancel-req"),
                request_digest: digest(),
            },
        },
        TimestampMillis::new(NOW.get() + 2),
    )
    .expect("request cancellation");
    ConversationRepository::settle_cancellation(
        &database,
        &SettleCancellation {
            conversation_id: owner.conversation_id,
            turn_id: sent.value.turn.id,
            attempt_id: sent.value.attempt.id,
            expected_revision: ConversationReader::get(&database, owner.conversation_id)
                .expect("conversation")
                .conversation
                .revision,
            expected_turn_revision: requested.value.revision,
            operation: OperationToken {
                key: key("cancel-settle"),
                request_digest: digest(),
            },
            usage_event_id: UsageEventId::new(),
        },
        TimestampMillis::new(NOW.get() + 3),
    )
    .expect("settle cancellation");

    let cancelled = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    assert_eq!(cancelled.state, sent_state.state);

    // Editing the still-tail user message recomputes its row from its pre-state.
    let anger = ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
        labels: vec![EmotionLabelScore {
            label: "anger".into(),
            score: 1.0,
            threshold: 0.0,
        }],
        confidence: 1.0,
    })));
    let prepared = crate::companion::companion_turn::recompute_companion_tail(
        &database,
        Some(&anger),
        owner.conversation_id,
        user_message_id,
        lettuce_conversations::MessageRole::User,
        "I hate this.",
        &CancellationToken::new(),
        TimestampMillis::new(NOW.get() + 500),
    )
    .expect("recompute")
    .expect("the tail user message is recomputed");
    let revision = ConversationReader::get(&database, owner.conversation_id)
        .expect("conversation")
        .conversation
        .revision;
    lettuce_companions::CompanionConversationEditor::edit_message_with_companion(
        &database,
        &EditMessage {
            conversation_id: owner.conversation_id,
            message_id: user_message_id,
            expected_revision: revision,
            operation: OperationToken {
                key: key("edit-op"),
                request_digest: ContentHash::parse("ab".repeat(32)).expect("digest"),
            },
            draft: MessageEditDraft {
                parts: vec![MessagePart::Text {
                    text: "I hate this.".into(),
                }],
                visibility: MessageVisibility::Visible,
                pinned: false,
                scene_edited: false,
            },
        },
        prepared,
        TimestampMillis::new(NOW.get() + 500),
    )
    .expect("edit");

    let edited_state = CompanionStateRepository::get(&database, owner)
        .expect("state")
        .expect("companion state");
    assert_ne!(edited_state.state.active_signals, sent_state.state.active_signals);
    assert_eq!(edited_state.state.relationship_state.interaction_count, 1);
}

/// The user message is stamped with the companion clock's effective now and
/// the state update uses that time, so a frozen companion clock drives decay
/// and the stored interaction time.
#[test]
fn companion_turn_uses_the_conversation_clock_for_decay_and_stamps() {
    use lettuce_conversations::ConversationRepository as _;
    for anchor in [
        TimestampMillis::new(1_700_000_000_000),
        TimestampMillis::new(-2_520_000_000_000),
    ] {
        let database = database_with_builtins();
        let character_id =
            seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
                defaults.interaction_mode = InteractionMode::Companion;
                defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
            });
        let launched = ConversationLaunchPlanner::new(&database)
            .launch_direct(&request(character_id, "clock-launch"), NOW)
            .expect("launch");
        database
            .update_settings(
                lettuce_conversations::PreparedConversationSettingsUpdate::new(
                    lettuce_conversations::UpdateConversationSettings {
                        conversation_id: launched.value.conversation.id,
                        expected_settings_revision: None,
                        operation: OperationToken {
                            key: key("clock-settings"),
                            request_digest: ContentHash::parse("ab".repeat(32)).expect("digest"),
                        },
                        patch: lettuce_conversations::CurrentConversationSettingsPatch {
                            companion_clock: lettuce_conversations::PatchValue::Set(
                                lettuce_conversations::ConversationClockSettings {
                                    time_awareness_enabled: true,
                                    time_override:
                                        lettuce_conversations::ConversationTimeOverride::Frozen {
                                            anchor_at: anchor,
                                        },
                                },
                            ),
                            ..lettuce_conversations::CurrentConversationSettingsPatch::default()
                        },
                    },
                    Vec::new(),
                )
                .expect("prepared clock settings"),
                TimestampMillis::new(NOW.get() + 1),
            )
            .expect("freeze the clock");
        let conversation = ConversationReader::get(&database, launched.value.conversation.id)
            .expect("conversation")
            .conversation;
        let unavailable =
            ScenarioEmotionEngine::new(Err(CompanionEmotionGenerationError::Unavailable));
        CompanionTurnCoordinator::new(&database, Some(&unavailable))
            .begin_send(
                &direct_send_command(&conversation, "clock-send", "hello"),
                TimestampMillis::new(NOW.get() + 3 * 60 * 60 * 1000),
                &CancellationToken::new(),
            )
            .expect("send");
        let state = CompanionStateRepository::get(
            &database,
            CompanionStateOwner {
                conversation_id: conversation.id,
                character_id,
                persona_id: None,
            },
        )
        .expect("state")
        .expect("companion state");
        assert_eq!(state.state.updated_at, anchor);
        assert_eq!(state.state.relationship_state.last_interaction_at, anchor);
    }
}

/// Every companion turn, continue included, falls back to the default state,
/// so a companion chat without stored state gets it on its first continue as
/// it does on its first send.
#[test]
fn companion_continue_creates_missing_companion_state() {
    let database = database_with_builtins();
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let prepared = ConversationLaunchPlanner::new(&database)
        .prepare_direct(&request(character_id, "continue-missing-state"))
        .expect("prepare companion launch");
    let conversation = ConversationCreator::create(&database, prepared, NOW)
        .expect("create without companion state")
        .value
        .conversation;
    let owner = CompanionStateOwner {
        conversation_id: conversation.id,
        character_id,
        persona_id: None,
    };
    assert!(
        CompanionStateRepository::get(&database, owner)
            .expect("state")
            .is_none()
    );
    let _ = CompanionTurnCoordinator::<_, ScenarioEmotionEngine>::new(&database, None)
        .begin_continue(
            &ContinueConversation {
                conversation_id: conversation.id,
                branch_id: conversation.active_branch_id,
                expected_revision: conversation.revision,
                forced_speaker: None,
                swap_roles: false,
                operation: OperationToken {
                    key: key("continue-missing-state"),
                    request_digest: ContentHash::parse("ab".repeat(32)).expect("digest"),
                },
            },
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        );
    assert!(
        CompanionStateRepository::get(&database, owner)
            .expect("state")
            .is_some()
    );
}

#[test]
fn companion_turn_coordinator_uses_neutral_fallback_and_bypasses_roleplay() {
    let database = database_with_builtins();
    let companion_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let companion = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(companion_id, "fallback-launch"), NOW)
        .expect("companion launch");
    let unavailable = ScenarioEmotionEngine::new(Err(CompanionEmotionGenerationError::Unavailable));
    CompanionTurnCoordinator::new(&database, Some(&unavailable))
        .begin_send(
            &direct_send_command(
                &companion.value.conversation,
                "fallback-send",
                "ordinary message",
            ),
            TimestampMillis::new(NOW.get() + 10),
            &CancellationToken::new(),
        )
        .expect("fallback send");
    let state = CompanionStateRepository::get(
        &database,
        CompanionStateOwner {
            conversation_id: companion.value.conversation.id,
            character_id: companion_id,
            persona_id: None,
        },
    )
    .expect("state")
    .expect("companion state");
    assert_eq!(state.state.emotional_state.confidence, 0.2);
    assert!(state.state.active_signals.is_empty());

    let cancelled_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let cancelled = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(cancelled_id, "cancelled-launch"), NOW)
        .expect("cancelled launch");
    let cancelled_engine =
        ScenarioEmotionEngine::new(Err(CompanionEmotionGenerationError::Cancelled));
    assert!(matches!(
        CompanionTurnCoordinator::new(&database, Some(&cancelled_engine)).begin_send(
            &direct_send_command(&cancelled.value.conversation, "cancelled-send", "hello"),
            TimestampMillis::new(NOW.get() + 11),
            &CancellationToken::new(),
        ),
        Err(crate::CompanionTurnError::Cancelled)
    ));
    assert_eq!(
        ConversationReader::get(&database, cancelled.value.conversation.id)
            .expect("cancelled conversation")
            .conversation
            .revision,
        Revision::INITIAL
    );

    let roleplay_id = plain_character(&database);
    let roleplay = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(roleplay_id, "roleplay-bypass-launch"), NOW)
        .expect("roleplay launch");
    let engine = ScenarioEmotionEngine::new(Err(CompanionEmotionGenerationError::Cancelled));
    CompanionTurnCoordinator::new(&database, Some(&engine))
        .begin_send(
            &direct_send_command(
                &roleplay.value.conversation,
                "roleplay-bypass-send",
                "hello",
            ),
            TimestampMillis::new(NOW.get() + 11),
            &CancellationToken::new(),
        )
        .expect("roleplay send");
    assert_eq!(engine.calls(), 0);
}

#[tokio::test]
async fn companion_context_assembles_live_prompt_state_deterministically() {
    let database = database_with_builtins();
    let persona_id = seed_persona(&database, "Mira");
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        let mut config = lettuce_companions::CompanionSoulConfig::default();
        config.soul.essence = "Quietly steadfast".into();
        config.prompting.style_notes = "warm but reserved".into();
        defaults.companion_soul = Some(config);
    });
    let mut launch = request(character_id, "companion-context-launch");
    launch.persona = LaunchSelection::Explicit(persona_id);
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&launch, NOW)
        .expect("launch companion");
    let emotion = ScenarioEmotionEngine::new(Ok(None));
    let sent = CompanionTurnCoordinator::new(&database, Some(&emotion))
        .begin_send(
            &direct_send_command(
                &launched.value.conversation,
                "companion-context-send",
                "Stay with me.",
            ),
            TimestampMillis::new(NOW.get() + 10),
            &CancellationToken::new(),
        )
        .expect("send companion message");
    let note_id = uuid::Uuid::new_v4();
    let stored_note = database
        .upsert_scheduled_note(lettuce_companions::CompanionScheduledNote {
            id: note_id,
            character_id,
            label: " Reunion ".into(),
            content: " Remember the station reunion. ".into(),
            available_at: TimestampMillis::new(0),
            expires_at: None,
            recurrence: lettuce_companions::ScheduledNoteRecurrence::None,
            recurrence_window_ms: None,
            enabled: true,
            created_at: TimestampMillis::new(NOW.get() + 9),
            updated_at: TimestampMillis::new(NOW.get() + 9),
        })
        .expect("store scheduled note");
    assert_eq!(stored_note.label, "Reunion");
    assert_eq!(stored_note.content, "Remember the station reunion.");
    assert_eq!(
        database
            .list_scheduled_notes(character_id)
            .expect("list scheduled notes"),
        [stored_note]
    );
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    let request = context_request_for(&database, launched.value.conversation.id, source_message_id);
    let assembler = crate::ConversationContextAssembler::new(&database);
    let first = assembler
        .assemble(request.clone())
        .await
        .expect("assemble companion context");
    let replay = assembler
        .assemble(request)
        .await
        .expect("reassemble companion context");
    assert_eq!(replay, first);
    let text = first
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter_map(|part| match part {
            ProviderContextPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains(
        "The following relationship and emotional state describes Ada's live relationship with Mira"
    ));
    assert!(text.contains("Soul essence: Quietly steadfast."));
    assert!(text.contains("Companion style notes: warm but reserved."));
    assert!(!text.contains("of one continuous relationship"));
    assert!(text.contains(
        "[Background context you currently hold in mind]\n- Remember the station reunion."
    ));
    assert!(text.contains("Stay with me."));
    assert!(!text.contains("# Time\n"));
    assert!(first.attributions.prompt.is_some());
    let later_note_id = uuid::Uuid::new_v4();
    database
        .upsert_scheduled_note(lettuce_companions::CompanionScheduledNote {
            id: later_note_id,
            character_id,
            label: "Later".into(),
            content: "The ferry leaves tonight.".into(),
            available_at: TimestampMillis::new(NOW.get() + 1_000),
            expires_at: None,
            recurrence: lettuce_companions::ScheduledNoteRecurrence::None,
            recurrence_window_ms: None,
            enabled: true,
            created_at: TimestampMillis::new(NOW.get() + 9),
            updated_at: TimestampMillis::new(NOW.get() + 9),
        })
        .expect("store a later note");
    let notes_at = |reference: i64| {
        let mut request =
            context_request_for(&database, launched.value.conversation.id, source_message_id);
        request.reference_time = TimestampMillis::new(reference);
        let assembler = &assembler;
        async move {
            assembler
                .assemble(request)
                .await
                .expect("assemble at a reference time")
                .messages
                .iter()
                .flat_map(|message| &message.parts)
                .any(|part| {
                    matches!(part, ProviderContextPart::Text { text }
                        if text.contains("The ferry leaves tonight."))
                })
        }
    };
    assert!(!notes_at(NOW.get() + 10).await);
    assert!(notes_at(NOW.get() + 2_000).await);
    let story_time = -2_520_000_000_000;
    let story_note_id = uuid::Uuid::new_v4();
    database
        .upsert_scheduled_note(lettuce_companions::CompanionScheduledNote {
            id: story_note_id,
            character_id,
            label: "Telegram".into(),
            content: "The telegram arrives at noon.".into(),
            available_at: TimestampMillis::new(story_time),
            expires_at: Some(TimestampMillis::new(story_time + 86_400_000)),
            recurrence: lettuce_companions::ScheduledNoteRecurrence::None,
            recurrence_window_ms: None,
            enabled: true,
            created_at: TimestampMillis::new(NOW.get() + 9),
            updated_at: TimestampMillis::new(NOW.get() + 9),
        })
        .expect("store an 1890 note");
    let story_text = |reference: i64| {
        let mut request =
            context_request_for(&database, launched.value.conversation.id, source_message_id);
        request.reference_time = TimestampMillis::new(reference);
        let assembler = &assembler;
        async move {
            assembler
                .assemble(request)
                .await
                .expect("assemble at an 1890 reference time")
                .messages
                .iter()
                .flat_map(|message| &message.parts)
                .any(|part| {
                    matches!(part, ProviderContextPart::Text { text }
                        if text.contains("The telegram arrives at noon."))
                })
        }
    };
    assert!(story_text(story_time + 3_600_000).await);
    assert!(!story_text(story_time - 1).await);
    assert!(!story_text(NOW.get() + 10).await);
    let soul_owner = lettuce_companions::SoulOwner::Conversation {
        character_id,
        conversation_id: launched.value.conversation.id,
    };
    let soul = SoulRepository::get(&database, soul_owner)
        .expect("soul")
        .expect("companion soul");
    let growth = lettuce_companions::prepare_growth_change_set(
        &soul,
        soul.revision,
        vec![lettuce_companions::ProposedSoulFact {
            id: "rain".to_owned(),
            category: lettuce_companions::SoulCategory::Likes,
            value: "Rainy evenings".to_owned(),
            kind: lettuce_companions::SoulFactKind::Add,
            policy: lettuce_companions::SoulFactPolicy::Adaptive,
            slot: "weather".to_owned(),
            confidence: 0.75,
            weight: 0.8,
            valid_until: Some(TimestampMillis::new(NOW.get() + 1_000)),
            locked: false,
            source_memory_ids: vec!["memory-a".to_owned()],
            supersedes: Vec::new(),
        }],
        TimestampMillis::new(NOW.get() + 5),
    )
    .expect("growth");
    SoulRepository::apply(&database, soul_owner, OperationRecordId::new(), growth)
        .expect("grow soul");
    let state_at = |reference: i64| {
        let mut request =
            context_request_for(&database, launched.value.conversation.id, source_message_id);
        request.reference_time = TimestampMillis::new(reference);
        let assembler = &assembler;
        async move {
            assembler
                .assemble(request)
                .await
                .expect("assemble at a reference time")
                .messages
                .iter()
                .flat_map(|message| &message.parts)
                .any(|part| {
                    matches!(part, ProviderContextPart::Text { text }
                        if text.contains("Rainy evenings"))
                })
        }
    };
    assert!(state_at(NOW.get() + 10).await);
    assert!(!state_at(NOW.get() + 2_000).await);
    database
        .delete_scheduled_note(later_note_id)
        .expect("delete the later note");
    let mut aware =
        context_request_for(&database, launched.value.conversation.id, source_message_id);
    aware.prompt_runtime.time_awareness_enabled = true;
    let stamped = assembler
        .assemble(aware)
        .await
        .expect("assemble time-aware companion context");
    let stamped_text = stamped
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter_map(|part| match part {
            ProviderContextPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let stamp = crate::companion::companion_memory_inference::format_message_timestamp(
        TimestampMillis::new(NOW.get() + 10),
    );
    assert!(stamped_text.contains(&format!("{stamp} Stay with me.")));
    assert!(stamped_text.contains("# Time\nThe app attaches"));
    database
        .delete_scheduled_note(note_id)
        .expect("delete scheduled note");
    database
        .delete_scheduled_note(story_note_id)
        .expect("delete the 1890 note");
    assert!(
        database
            .list_scheduled_notes(character_id)
            .expect("list deleted notes")
            .is_empty()
    );
}

/// A companion chat with no stored state falls back to the default state, so
/// the turn renders the default companion block instead of failing.
#[tokio::test]
async fn companion_context_renders_defaults_when_state_is_missing() {
    let database = database_with_builtins();
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig {
            soul: lettuce_companions::CompanionSoulIdentity {
                essence: "Quietly steadfast.".into(),
                ..Default::default()
            },
            ..Default::default()
        });
    });
    let prepared = ConversationLaunchPlanner::new(&database)
        .prepare_direct(&request(character_id, "companion-context-missing-state"))
        .expect("prepare companion launch");
    let launched = ConversationCreator::create(&database, prepared, NOW)
        .expect("create without companion state");
    let sent = ConversationRepository::begin_send(
        &database,
        &direct_send_command(
            &launched.value.conversation,
            "companion-context-missing-state-send",
            "Hello.",
        ),
        TimestampMillis::new(NOW.get() + 1),
    )
    .expect("send");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    let request = context_request_for(&database, launched.value.conversation.id, source_message_id);
    let context = crate::ConversationContextAssembler::new(&database)
        .assemble(request)
        .await
        .expect("assemble with default companion state");
    let text = context
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter_map(|part| match part {
            ProviderContextPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("Soul essence: Quietly steadfast."));
    assert!(!text.contains("this chat is episode"));
}

async fn assembled_text_of_a_new_direct_chat(
    database: &Database,
    character_id: CharacterId,
    operation_key: &str,
) -> (Vec<lettuce_conversations::ProviderNeutralMessage>, String) {
    let prepared = ConversationLaunchPlanner::new(database)
        .prepare_direct(&request(character_id, operation_key))
        .expect("prepare launch");
    let launched = ConversationCreator::create(database, prepared, NOW).expect("create chat");
    let sent = ConversationRepository::begin_send(
        database,
        &direct_send_command(
            &launched.value.conversation,
            &format!("{operation_key}-send"),
            "Hello.",
        ),
        TimestampMillis::new(NOW.get() + 1),
    )
    .expect("send");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    let request = context_request_for(database, launched.value.conversation.id, source_message_id);
    let context = crate::ConversationContextAssembler::new(database)
        .assemble(request)
        .await
        .expect("assemble");
    let text = context
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter_map(|part| match part {
            ProviderContextPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    (context.messages, text)
}

fn reunion_note(
    character_id: CharacterId,
    available_at: i64,
) -> lettuce_companions::CompanionScheduledNote {
    lettuce_companions::CompanionScheduledNote {
        id: uuid::Uuid::new_v4(),
        character_id,
        label: "Reunion".into(),
        content: "Remember the station reunion.".into(),
        available_at: TimestampMillis::new(available_at),
        expires_at: None,
        recurrence: lettuce_companions::ScheduledNoteRecurrence::None,
        recurrence_window_ms: None,
        enabled: true,
        created_at: TimestampMillis::new(NOW.get() + 9),
        updated_at: TimestampMillis::new(NOW.get() + 9),
    }
}

#[tokio::test]
async fn a_roleplay_chat_renders_active_scheduled_notes_and_is_unchanged_without_them() {
    let database = database_with_builtins();
    let character_id = plain_character(&database);
    let (baseline, baseline_text) =
        assembled_text_of_a_new_direct_chat(&database, character_id, "notes-roleplay-baseline")
            .await;
    assert!(!baseline_text.contains("Background context you currently hold in mind"));

    database
        .upsert_scheduled_note(reunion_note(character_id, NOW.get() + 1_000_000))
        .expect("store a note that is not due");
    let (not_due, _) =
        assembled_text_of_a_new_direct_chat(&database, character_id, "notes-roleplay-not-due")
            .await;
    assert_eq!(not_due, baseline);

    database
        .upsert_scheduled_note(reunion_note(character_id, 0))
        .expect("store a due note");
    let (_, with_note) =
        assembled_text_of_a_new_direct_chat(&database, character_id, "notes-roleplay-due").await;
    assert!(with_note.contains(
        "[Background context you currently hold in mind]\n- Remember the station reunion."
    ));
}

#[tokio::test]
async fn a_companion_switched_to_roleplay_keeps_its_scheduled_notes() {
    let database = database_with_builtins();
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    database
        .upsert_scheduled_note(reunion_note(character_id, 0))
        .expect("store a note");
    let (_, as_companion) =
        assembled_text_of_a_new_direct_chat(&database, character_id, "notes-switch-companion")
            .await;
    assert!(as_companion.contains("- Remember the station reunion."));

    let details = CharacterRepository::get(&database, character_id)
        .expect("read character")
        .expect("character exists");
    CharacterRepository::update_defaults(
        &database,
        character_id,
        details.character.revision,
        CharacterDefaults {
            interaction_mode: InteractionMode::Roleplay,
            companion_soul: None,
            ..details.character.defaults.clone()
        },
        TimestampMillis::new(NOW.get() + 20),
    )
    .expect("switch to roleplay");
    let (_, as_roleplay) =
        assembled_text_of_a_new_direct_chat(&database, character_id, "notes-switch-roleplay").await;
    assert!(as_roleplay.contains(
        "[Background context you currently hold in mind]\n- Remember the station reunion."
    ));
}

fn enable_time_awareness(
    database: &Database,
    conversation_id: lettuce_types::ConversationId,
    operation_key: &str,
) {
    database
        .update_settings(
            lettuce_conversations::PreparedConversationSettingsUpdate::new(
                lettuce_conversations::UpdateConversationSettings {
                    conversation_id,
                    expected_settings_revision: current_settings_revision(
                        database,
                        conversation_id,
                    ),
                    operation: OperationToken {
                        key: key(operation_key),
                        request_digest: ContentHash::parse("ab".repeat(32)).expect("digest"),
                    },
                    patch: lettuce_conversations::CurrentConversationSettingsPatch {
                        companion_clock: lettuce_conversations::PatchValue::Set(
                            lettuce_conversations::ConversationClockSettings {
                                time_awareness_enabled: true,
                                ..Default::default()
                            },
                        ),
                        ..lettuce_conversations::CurrentConversationSettingsPatch::default()
                    },
                },
                Vec::new(),
            )
            .expect("prepared clock settings"),
            TimestampMillis::new(NOW.get() + 1),
        )
        .expect("enable time awareness");
}

fn current_settings_revision(
    database: &Database,
    conversation_id: lettuce_types::ConversationId,
) -> Option<Revision> {
    lettuce_conversations::ConversationReader::get(database, conversation_id)
        .expect("conversation")
        .conversation
        .current_settings
        .map(|settings| settings.revision)
}

fn override_conversation_prompt(
    database: &Database,
    conversation_id: lettuce_types::ConversationId,
    prompt_id: lettuce_types::PromptDocumentId,
    operation_key: &str,
) {
    let document = PromptRepository::get(database, prompt_id)
        .expect("read override prompt")
        .expect("override prompt exists");
    let draft = super::documents::draft(
        lettuce_types::SnapshotArtifactId::new(),
        document.revision,
        super::documents::prompt_body(&document),
    )
    .expect("override prompt draft");
    let prompt = lettuce_conversations::PromptLaunchSnapshot {
        snapshot_ref: draft.reference(),
        source_id: document.id,
        source_revision: document.revision,
        title: document.name.clone(),
        purpose: if matches!(
            ConversationReader::get(database, conversation_id)
                .expect("conversation")
                .conversation
                .kind,
            ConversationKind::Group(_)
        ) {
            PromptPurposeSnapshot::GroupRoleplay
        } else {
            PromptPurposeSnapshot::Direct
        },
    };
    database
        .update_settings(
            lettuce_conversations::PreparedConversationSettingsUpdate::new(
                lettuce_conversations::UpdateConversationSettings {
                    conversation_id,
                    expected_settings_revision: current_settings_revision(
                        database,
                        conversation_id,
                    ),
                    operation: OperationToken {
                        key: IdempotencyKey::new(operation_key).expect("key"),
                        request_digest: ContentHash::parse("cd".repeat(32)).expect("digest"),
                    },
                    patch: lettuce_conversations::CurrentConversationSettingsPatch {
                        prompt: lettuce_conversations::PatchValue::Set(prompt),
                        ..lettuce_conversations::CurrentConversationSettingsPatch::default()
                    },
                },
                vec![draft],
            )
            .expect("prepared prompt override"),
            TimestampMillis::new(
                ConversationReader::get(database, conversation_id)
                    .expect("conversation")
                    .conversation
                    .updated_at
                    .get()
                    .max(NOW.get() + 5),
            ),
        )
        .expect("override conversation prompt");
}

#[tokio::test]
async fn a_companion_turn_uses_its_companion_prompt_over_a_conversation_override() {
    let database = database_with_builtins();
    let companion_template = seed_prompt(
        &database,
        "Companion template",
        PromptPurpose::CompanionChat,
    );
    let override_prompt = seed_prompt(&database, "Session template", PromptPurpose::DirectChat);
    let companion = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        let mut config = lettuce_companions::CompanionSoulConfig::default();
        config.prompting.prompt_template_id = Some(companion_template);
        defaults.companion_soul = Some(config);
    });
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(companion, "companion-override-launch"), NOW)
        .expect("launch companion");
    let conversation_id = launched.value.conversation.id;
    override_conversation_prompt(
        &database,
        conversation_id,
        override_prompt,
        "companion-override-settings",
    );
    let conversation = ConversationReader::get(&database, conversation_id)
        .expect("read companion conversation")
        .conversation;
    assert_eq!(
        lettuce_conversations::resolve_effective_settings(&conversation, None)
            .expect("effective settings")
            .prompt
            .map(|prompt| prompt.source_id),
        Some(override_prompt),
        "the stored override is kept"
    );
    let emotion = ScenarioEmotionEngine::new(Ok(None));
    let sent = CompanionTurnCoordinator::new(&database, Some(&emotion))
        .begin_send(
            &direct_send_command(&conversation, "companion-override-send", "Hello."),
            TimestampMillis::new(NOW.get() + 10),
            &CancellationToken::new(),
        )
        .expect("send companion message");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    let context = crate::ConversationContextAssembler::new(&database)
        .assemble(context_request_for(
            &database,
            conversation_id,
            source_message_id,
        ))
        .await
        .expect("assemble companion context");
    assert_eq!(
        context
            .attributions
            .prompt
            .as_ref()
            .map(|prompt| (prompt.document_id, prompt.name.as_str())),
        Some((companion_template, "Companion template"))
    );

    let changed_template = seed_prompt(&database, "Changed template", PromptPurpose::CompanionChat);
    set_companion_template(&database, companion, Some(changed_template));
    assert_eq!(
        assembled_prompt(&database, conversation_id, source_message_id).await,
        Some(changed_template),
        "a template changed after launch is followed on the next turn"
    );
    let built_in = BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(NOW)
        .expect("prompt ids")
        .get(BuiltInPromptId::Companion);
    PromptRepository::archive(&database, changed_template, Revision::INITIAL, NOW)
        .expect("archive changed template");
    assert_eq!(
        assembled_prompt(&database, conversation_id, source_message_id).await,
        Some(built_in),
        "an archived template falls back to the bundled companion prompt"
    );

    let direct = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |_| {});
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(direct, "direct-override-launch"), NOW)
        .expect("launch direct");
    let conversation_id = launched.value.conversation.id;
    override_conversation_prompt(
        &database,
        conversation_id,
        override_prompt,
        "direct-override-settings",
    );
    let conversation = ConversationReader::get(&database, conversation_id)
        .expect("read direct conversation")
        .conversation;
    let sent = ConversationRepository::begin_send(
        &database,
        &direct_send_command(&conversation, "direct-override-send", "Hello."),
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("send direct message");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    let context = crate::ConversationContextAssembler::new(&database)
        .assemble(context_request_for(
            &database,
            conversation_id,
            source_message_id,
        ))
        .await
        .expect("assemble direct context");
    assert_eq!(
        context.attributions.prompt.map(|prompt| prompt.document_id),
        Some(override_prompt)
    );
}

fn set_companion_template(
    database: &Database,
    character_id: CharacterId,
    template: Option<lettuce_types::PromptDocumentId>,
) {
    let character = CharacterRepository::get(database, character_id)
        .expect("character")
        .expect("exists")
        .character;
    let mut defaults = character.defaults.clone();
    defaults.interaction_mode = InteractionMode::Companion;
    defaults
        .companion_soul
        .get_or_insert_with(Default::default)
        .prompting
        .prompt_template_id = template;
    CharacterRepository::update_defaults(database, character_id, character.revision, defaults, NOW)
        .expect("update companion template");
}

async fn assembled_prompt(
    database: &Database,
    conversation_id: lettuce_types::ConversationId,
    source_message_id: MessageId,
) -> Option<lettuce_types::PromptDocumentId> {
    crate::ConversationContextAssembler::new(database)
        .assemble(context_request_for(
            database,
            conversation_id,
            source_message_id,
        ))
        .await
        .expect("assemble context")
        .attributions
        .prompt
        .map(|prompt| prompt.document_id)
}

#[tokio::test]
async fn a_chat_launched_before_its_character_became_a_companion_uses_the_companion_prompt() {
    let database = database_with_builtins();
    let direct_prompt = seed_prompt(&database, "Direct prompt", PromptPurpose::DirectChat);
    let companion_template = seed_prompt(
        &database,
        "Companion template",
        PromptPurpose::CompanionChat,
    );
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.direct_prompt_id = Some(direct_prompt);
    });
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "late-companion-launch"), NOW)
        .expect("launch direct");
    let conversation = launched.value.conversation;
    let sent = ConversationRepository::begin_send(
        &database,
        &direct_send_command(&conversation, "late-companion-send", "Hello."),
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("send direct message");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    assert_eq!(
        assembled_prompt(&database, conversation.id, source_message_id).await,
        Some(direct_prompt)
    );
    set_companion_template(&database, character_id, Some(companion_template));
    assert_eq!(
        assembled_prompt(&database, conversation.id, source_message_id).await,
        Some(companion_template)
    );
}

fn lore_entry(content: &str) -> lettuce_context::LorebookEntryDraft {
    lettuce_context::LorebookEntryDraft {
        title: String::new(),
        enabled: true,
        always_active: true,
        keywords: Vec::new(),
        secondary_keywords: Vec::new(),
        secondary_logic: Default::default(),
        case_sensitive: false,
        match_mode: lettuce_context::KeywordMatchMode::Literal,
        content: content.into(),
        priority: 0,
    }
}

fn add_lore_entry(database: &Database, lorebook_id: LorebookId, content: &str) {
    let book = LorebookRepository::get(database, lorebook_id)
        .expect("lorebook")
        .expect("exists");
    LorebookRepository::mutate_entries(
        database,
        lorebook_id,
        book.book.revision,
        lettuce_context::LorebookEntryMutation::Add {
            draft: lore_entry(content),
            target: lettuce_context::LorebookEntryInsertionTarget::Append,
        },
        NOW,
    )
    .expect("add lorebook entry");
}

#[tokio::test]
async fn an_existing_chat_reads_lorebook_edits_bindings_and_archiving_every_turn() {
    let database = database_with_builtins();
    let world = seed_lorebook(&database, "World");
    add_lore_entry(&database, world, "The old harbour.");
    let late = seed_lorebook(&database, "Late");
    add_lore_entry(&database, late, "The late tide.");
    let character_id = plain_character(&database);
    let bound = CharacterLorebookBindingRepository::bind_character_lorebook(
        &database,
        character_id,
        Revision::INITIAL,
        LorebookBindingCreate {
            lorebook_id: world,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind world");
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "live-lorebooks"), NOW)
        .expect("launch direct");
    let conversation = launched.value.conversation;
    let sent = ConversationRepository::begin_send(
        &database,
        &direct_send_command(&conversation, "live-lorebooks-send", "Hello."),
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("send direct message");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    let assembled = || async {
        let context = crate::ConversationContextAssembler::new(&database)
            .assemble(context_request_for(
                &database,
                conversation.id,
                source_message_id,
            ))
            .await
            .expect("assemble context");
        let text = context
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match part {
                ProviderContextPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        (text, context.attributions.lorebooks)
    };

    let (text, used) = assembled().await;
    assert!(text.contains("The old harbour."));
    assert_eq!(used.len(), 1);
    assert_eq!(used[0].lorebook_id, world);
    assert_eq!(used[0].name, "World");

    let book = LorebookRepository::get(&database, world)
        .expect("lorebook")
        .expect("exists");
    let entry_id = book.entries[0].id;
    let edited = LorebookRepository::mutate_entries(
        &database,
        world,
        book.book.revision,
        lettuce_context::LorebookEntryMutation::Update {
            entry_id,
            draft: lore_entry("The new harbour."),
        },
        NOW,
    )
    .expect("edit entry");
    CharacterLorebookBindingRepository::bind_character_lorebook(
        &database,
        character_id,
        bound.owner_revision,
        LorebookBindingCreate {
            lorebook_id: late,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind late book");
    let (text, used) = assembled().await;
    assert!(text.contains("The new harbour."));
    assert!(!text.contains("The old harbour."));
    assert!(text.contains("The late tide."));
    assert_eq!(used[0].revision, edited.details.book.revision);
    assert_eq!(used[1].lorebook_id, late);

    LorebookRepository::archive(&database, world, edited.details.book.revision, NOW)
        .expect("archive world");
    let (text, used) = assembled().await;
    assert!(!text.contains("harbour"));
    assert_eq!(
        used.iter()
            .map(|lorebook| lorebook.lorebook_id)
            .collect::<Vec<_>>(),
        vec![late]
    );
}

#[tokio::test]
async fn identity_placeholders_resolve_everywhere_legacy_resolved_them() {
    let database = database_with_builtins();
    let prompt_id = PromptRepository::create_user_draft(
        &database,
        PromptMetadataDraft {
            name: "Identity".into(),
            purpose: PromptPurpose::DirectChat,
            condense: false,
            behavior_version: PromptBehaviorVersion::LegacyV1,
        },
        vec![
            text_entry("You={{user}} Desc={{char.desc}}"),
            text_entry("# Scenario\n{{scene}}"),
            text_entry("# Direction\n{{scene_direction}}"),
            text_entry("# Legacy direction\n{{direction}}"),
        ],
        TimestampMillis::new(1),
    )
    .expect("prompt")
    .id;
    let book = seed_lorebook(&database, "Identity lore");
    add_lore_entry(&database, book, "{{char}} owes {{user}} a map.");
    let character_id = CharacterId::new();
    let mut character = character_with(
        character_id,
        None,
        CharacterDefaults {
            direct_prompt_id: Some(prompt_id),
            ..CharacterDefaults::default()
        },
    );
    character.profile.definition = Some("Ada builds bridges.".into());
    CharacterRepository::create(
        &database,
        CreateCharacterPlan {
            character,
            scenes: Vec::new(),
            variants: Vec::new(),
            starters: Vec::new(),
        },
    )
    .expect("create character");
    CharacterLorebookBindingRepository::bind_character_lorebook(
        &database,
        character_id,
        Revision::INITIAL,
        LorebookBindingCreate {
            lorebook_id: book,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind lore");
    let persona_id = seed_persona(&database, "Mara");
    let mut launch = request(character_id, "identity-placeholders");
    launch.persona = LaunchSelection::Explicit(persona_id);
    let conversation = ConversationLaunchPlanner::new(&database)
        .launch_direct(&launch, NOW)
        .expect("launch direct")
        .value
        .conversation;
    database
        .update_settings(
            lettuce_conversations::PreparedConversationSettingsUpdate::new(
                lettuce_conversations::UpdateConversationSettings {
                    conversation_id: conversation.id,
                    expected_settings_revision: None,
                    operation: OperationToken {
                        key: IdempotencyKey::new("identity-note").expect("key"),
                        request_digest: ContentHash::parse("cd".repeat(32)).expect("digest"),
                    },
                    patch: lettuce_conversations::CurrentConversationSettingsPatch {
                        author_note: lettuce_conversations::PatchValue::Set(
                            "Keep {{user}} close to {{char.name}}.".into(),
                        ),
                        ..lettuce_conversations::CurrentConversationSettingsPatch::default()
                    },
                },
                Vec::new(),
            )
            .expect("prepared author note"),
            TimestampMillis::new(NOW.get() + 5),
        )
        .expect("set author note");
    let conversation = ConversationReader::get(&database, conversation.id)
        .expect("conversation")
        .conversation;
    let sent = ConversationRepository::begin_send(
        &database,
        &direct_send_command(
            &conversation,
            "identity-send",
            "Hello {{char}}, I am {{user}}.",
        ),
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("send direct message");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    let request = || context_request_for(&database, conversation.id, source_message_id);

    let (_, text) = assembled_prompt_with_text(&database, request()).await;
    assert!(text.contains("You=Mara Desc=Ada builds bridges."));
    assert!(!text.contains("A meticulous engineer"));
    assert!(!text.contains("# Scenario"));
    assert!(!text.contains("# Direction") && !text.contains("# Legacy direction"));
    assert!(text.contains("Ada owes Mara a map."));
    assert!(text.contains("Keep Mara close to Ada."));
    assert!(text.contains("Hello Ada, I am Mara."));
    assert!(!text.contains("{{"));

    let persona = PersonaRepository::get(&database, persona_id)
        .expect("persona")
        .expect("exists");
    PersonaRepository::revise(
        &database,
        persona_id,
        persona.revision,
        lettuce_characters::PersonaDraftUpdate {
            title: "Mira".into(),
            description: persona.description.clone(),
            intro: Some("DISPLAY-ONLY-PERSONA-INTRO".into()),
            nickname: persona.nickname.clone(),
            design_description: persona.design_description.clone(),
            avatar_crop: persona.avatar_crop,
            image_recommendation: persona.image_recommendation.clone(),
        },
        NOW,
    )
    .expect("rename persona");
    let (_, text) = assembled_prompt_with_text(&database, request()).await;
    assert!(text.contains("You=Mira"));
    assert!(!text.contains("DISPLAY-ONLY-PERSONA-INTRO"));
    assert!(text.contains("Hello Ada, I am Mira."));
}

#[tokio::test]
async fn scene_text_triggers_lorebook_keywords_and_entries_order_across_books() {
    let database = database_with_builtins();
    let first = seed_lorebook(&database, "First");
    add_lore_entry(&database, first, "First book, first entry.");
    add_lore_entry(&database, first, "First book, second entry.");
    let second = seed_lorebook(&database, "Second");
    add_lore_entry(&database, second, "Second book, first entry.");
    let book = LorebookRepository::get(&database, second)
        .expect("lorebook")
        .expect("exists");
    LorebookRepository::mutate_entries(
        &database,
        second,
        book.book.revision,
        lettuce_context::LorebookEntryMutation::Add {
            draft: lettuce_context::LorebookEntryDraft {
                always_active: false,
                keywords: vec!["harbour".into()],
                ..lore_entry("Harbour lore.")
            },
            target: lettuce_context::LorebookEntryInsertionTarget::Append,
        },
        NOW,
    )
    .expect("add keyword entry");
    let scene = text_scene(CharacterId::new(), 0, "A quiet harbour at dawn.");
    let scene_id = scene.id;
    let character_id = seed_character(&database, vec![scene], Vec::new(), Vec::new(), |defaults| {
        defaults.default_scene_id = Some(scene_id);
    });
    let mut owner_revision = Revision::INITIAL;
    for lorebook_id in [first, second] {
        owner_revision = CharacterLorebookBindingRepository::bind_character_lorebook(
            &database,
            character_id,
            owner_revision,
            LorebookBindingCreate {
                lorebook_id,
                target: BindingInsertionTarget::Append,
            },
            NOW,
        )
        .expect("bind lorebook")
        .owner_revision;
    }
    let conversation = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "scene-keywords"), NOW)
        .expect("launch direct")
        .value
        .conversation;
    let sent = ConversationRepository::begin_send(
        &database,
        &direct_send_command(&conversation, "scene-keywords-send", "Hello."),
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("send direct message");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    let (_, text) = assembled_prompt_with_text(
        &database,
        context_request_for(&database, conversation.id, source_message_id),
    )
    .await;
    let at = |needle: &str| text.find(needle).expect(needle);
    assert!(at("First book, first entry.") < at("Second book, first entry."));
    assert!(at("Second book, first entry.") < at("First book, second entry."));
    assert!(at("First book, second entry.") < at("Harbour lore."));
}

#[tokio::test]
async fn a_group_prompt_lists_the_other_members_and_resolves_scene_mentions() {
    let database = database_with_builtins();
    let group_prompt = prompt_with_text(
        &database,
        "Cast",
        PromptPurpose::GroupChatRoleplay,
        "Cast:\n{{group_characters}}\nScene: {{scene}}",
    );
    let first = seed_named_character_with(&database, "Ada", |defaults| {
        defaults.group_roleplay_prompt_id = Some(group_prompt);
    });
    let second = seed_named_character(&database, "Bea");
    set_character_texts(
        &database,
        second,
        None,
        Some("Trusts {{char}} and {{user}}."),
    );
    let third = seed_named_character(&database, "Cy");
    set_character_texts(&database, third, Some(""), None);
    let fourth = seed_named_character(&database, "Dot");
    set_character_texts(&database, fourth, None, Some(""));
    let group_id = seed_group(
        &database,
        vec![
            member(first, 0),
            member(second, 1),
            member(third, 2),
            member(fourth, 3),
        ],
        Some(group_starting_scene(
            "{{@\"Bea\"}} waits for {{@\"Nobody\"}} at the dock.",
        )),
        |group| {
            group.group_roleplay_prompt_id = Some(group_prompt);
        },
    );
    let conversation = ConversationLaunchPlanner::new(&database)
        .launch_group(&group_request(group_id, "group-cast-launch"), NOW)
        .expect("launch group")
        .value
        .conversation;
    let sent = ConversationRepository::begin_send(
        &database,
        &direct_send_command(&conversation, "group-cast-send", "Hello cast."),
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("send group message");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    let speaker = conversation
        .participants
        .iter()
        .find(|participant| {
            participant.source == lettuce_conversations::ParticipantSource::Character(first)
        })
        .expect("speaker")
        .id;
    let mut request = context_request_for(&database, conversation.id, source_message_id);
    request.selected_speaker = Some(lettuce_conversations::SelectedSpeakerDecision {
        participant_id: speaker,
        method: lettuce_conversations::SpeakerDecisionMethod::Explicit,
        fallback: lettuce_conversations::SpeakerFallback::None,
        reference: None,
        rationale_summary: None,
        decision_model: None,
        usage_event_id: None,
    });
    let (_, text) = assembled_prompt_with_text(&database, request).await;
    assert!(text.contains("Cast:\n- Bea: Trusts Ada and Traveller.\n- Cy\n- Dot: \n\nScene: "));
    assert!(!text.contains("- Ada"));
    assert!(text.contains("Bea waits for {{@\"Nobody\"}} at the dock."));
}

fn group_note(
    group_id: GroupId,
    visible_to: Vec<CharacterId>,
    content: &str,
) -> lettuce_companions::GroupScheduledNote {
    lettuce_companions::GroupScheduledNote {
        id: uuid::Uuid::new_v4(),
        group_id,
        visible_to,
        label: String::new(),
        content: content.into(),
        available_at: TimestampMillis::new(0),
        expires_at: None,
        recurrence: lettuce_companions::ScheduledNoteRecurrence::None,
        recurrence_window_ms: None,
        enabled: true,
        created_at: NOW,
        updated_at: NOW,
    }
}

fn character_note(
    character_id: CharacterId,
    content: &str,
) -> lettuce_companions::CompanionScheduledNote {
    lettuce_companions::CompanionScheduledNote {
        id: uuid::Uuid::new_v4(),
        character_id,
        label: String::new(),
        content: content.into(),
        available_at: TimestampMillis::new(0),
        expires_at: None,
        recurrence: lettuce_companions::ScheduledNoteRecurrence::None,
        recurrence_window_ms: None,
        enabled: true,
        created_at: NOW,
        updated_at: NOW,
    }
}

async fn group_turn_text(
    database: &Database,
    conversation: &lettuce_conversations::Conversation,
    source_message_id: lettuce_types::MessageId,
    speaker: Option<CharacterId>,
) -> String {
    let mut request = context_request_for(database, conversation.id, source_message_id);
    request.selected_speaker =
        speaker.map(|character| lettuce_conversations::SelectedSpeakerDecision {
            participant_id: conversation
                .participants
                .iter()
                .find(|participant| {
                    participant.source
                        == lettuce_conversations::ParticipantSource::Character(character)
                })
                .expect("speaker")
                .id,
            method: lettuce_conversations::SpeakerDecisionMethod::Explicit,
            fallback: lettuce_conversations::SpeakerFallback::None,
            reference: None,
            rationale_summary: None,
            decision_model: None,
            usage_event_id: None,
        });
    assembled_prompt_with_text(database, request).await.1
}

#[tokio::test]
async fn group_notes_reach_the_members_they_are_visible_to_with_the_speakers_own_notes() {
    let database = database_with_builtins();
    let ada = seed_named_character(&database, "Ada");
    let bea = seed_named_character(&database, "Bea");
    let group_id = seed_group(
        &database,
        vec![member(ada, 0), member(bea, 1)],
        None,
        |_| {},
    );
    let conversation = ConversationLaunchPlanner::new(&database)
        .launch_group(&group_request(group_id, "group-notes-launch"), NOW)
        .expect("launch group")
        .value
        .conversation;
    let sent = ConversationRepository::begin_send(
        &database,
        &direct_send_command(&conversation, "group-notes-send", "Hello cast."),
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("send group message");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };

    let baseline_ada =
        group_turn_text(&database, &conversation, source_message_id, Some(ada)).await;
    let baseline_bea =
        group_turn_text(&database, &conversation, source_message_id, Some(bea)).await;
    assert!(!baseline_ada.contains("Background context you currently hold in mind"));

    let mut future = group_note(group_id, Vec::new(), "A note from the future.");
    future.available_at = TimestampMillis::new(NOW.get() * 10);
    let mut disabled = group_note(group_id, Vec::new(), "A disabled note.");
    disabled.enabled = false;
    for note in [future, disabled] {
        database
            .upsert_group_note(note)
            .expect("inactive group note");
    }
    assert_eq!(
        group_turn_text(&database, &conversation, source_message_id, Some(ada)).await,
        baseline_ada,
        "inactive notes leave the prompt unchanged"
    );

    let mut harbor = group_note(group_id, Vec::new(), "The harbor is closed.");
    harbor.id = uuid::Uuid::from_u128(1);
    database
        .upsert_group_note(harbor)
        .expect("note for everyone");
    let mut debt = group_note(group_id, vec![ada], "Ada owes a debt.");
    debt.id = uuid::Uuid::from_u128(2);
    database
        .upsert_group_note(debt)
        .expect("note for Ada");
    database
        .upsert_scheduled_note(character_note(ada, "Ada keeps a diary."))
        .expect("Ada's own note");
    database
        .upsert_scheduled_note(character_note(bea, "Bea hides a key."))
        .expect("Bea's own note");

    let for_ada = group_turn_text(&database, &conversation, source_message_id, Some(ada)).await;
    assert!(for_ada.contains(
        "[Background context you currently hold in mind]\n- The harbor is closed.\n- Ada owes a debt.\n- Ada keeps a diary."
    ));
    assert!(!for_ada.contains("Bea hides a key."));
    assert!(!for_ada.contains("A note from the future.") && !for_ada.contains("A disabled note."));

    let for_bea = group_turn_text(&database, &conversation, source_message_id, Some(bea)).await;
    assert!(for_bea.contains(
        "[Background context you currently hold in mind]\n- The harbor is closed.\n- Bea hides a key."
    ));
    assert!(!for_bea.contains("Ada owes a debt.") && !for_bea.contains("Ada keeps a diary."));

    assert_ne!(for_bea, baseline_bea);
}

#[tokio::test]
async fn the_character_notes_switch_follows_the_chat_override_before_the_group() {
    let database = database_with_builtins();
    let ada = seed_named_character(&database, "Ada");
    let bea = seed_named_character(&database, "Bea");
    let group_id = seed_group(
        &database,
        vec![member(ada, 0), member(bea, 1)],
        None,
        |group| {
            group.disable_character_notes = true;
        },
    );
    let conversation = ConversationLaunchPlanner::new(&database)
        .launch_group(&group_request(group_id, "group-notes-switch-launch"), NOW)
        .expect("launch group")
        .value
        .conversation;
    let sent = ConversationRepository::begin_send(
        &database,
        &direct_send_command(&conversation, "group-notes-switch-send", "Hello cast."),
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("send group message");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    database
        .upsert_group_note(group_note(group_id, Vec::new(), "The harbor is closed."))
        .expect("group note");
    database
        .upsert_scheduled_note(character_note(ada, "Ada keeps a diary."))
        .expect("character note");

    let off = group_turn_text(&database, &conversation, source_message_id, Some(ada)).await;
    assert!(off.contains("- The harbor is closed."));
    assert!(
        !off.contains("Ada keeps a diary."),
        "the group switch removes character notes"
    );

    database
        .update_settings(
            lettuce_conversations::PreparedConversationSettingsUpdate::new(
                lettuce_conversations::UpdateConversationSettings {
                    conversation_id: conversation.id,
                    expected_settings_revision: None,
                    operation: OperationToken {
                        key: key("notes-override-on"),
                        request_digest: ContentHash::parse("ab".repeat(32)).expect("digest"),
                    },
                    patch: lettuce_conversations::CurrentConversationSettingsPatch {
                        disable_character_notes: lettuce_conversations::PatchValue::Set(false),
                        ..lettuce_conversations::CurrentConversationSettingsPatch::default()
                    },
                },
                Vec::new(),
            )
            .expect("prepared override"),
            TimestampMillis::new(NOW.get() + 20),
        )
        .expect("override on");
    let on = group_turn_text(&database, &conversation, source_message_id, Some(ada)).await;
    assert!(
        on.contains("- The harbor is closed.\n- Ada keeps a diary."),
        "the chat override wins over the group"
    );

    database
        .update_settings(
            lettuce_conversations::PreparedConversationSettingsUpdate::new(
                lettuce_conversations::UpdateConversationSettings {
                    conversation_id: conversation.id,
                    expected_settings_revision: ConversationReader::get(&database, conversation.id)
                        .expect("conversation")
                        .conversation
                        .current_settings
                        .map(|settings| settings.revision),
                    operation: OperationToken {
                        key: key("notes-override-off"),
                        request_digest: ContentHash::parse("cd".repeat(32)).expect("digest"),
                    },
                    patch: lettuce_conversations::CurrentConversationSettingsPatch {
                        disable_character_notes:
                            lettuce_conversations::PatchValue::UseLaunchDefault,
                        ..lettuce_conversations::CurrentConversationSettingsPatch::default()
                    },
                },
                Vec::new(),
            )
            .expect("prepared reset"),
            TimestampMillis::new(NOW.get() + 30),
        )
        .expect("reset to the group");
    let back = group_turn_text(&database, &conversation, source_message_id, Some(ada)).await;
    assert!(
        !back.contains("Ada keeps a diary."),
        "clearing the override follows the group again"
    );
}

async fn assembled_messages_with_prompt(
    database: &Database,
    condense: bool,
    entries: Vec<lettuce_context::PromptEntryDraft>,
    operation_key: &str,
) -> Vec<(MessageRole, String)> {
    let prompt_id = PromptRepository::create_user_draft(
        database,
        PromptMetadataDraft {
            name: operation_key.into(),
            purpose: PromptPurpose::DirectChat,
            condense,
            behavior_version: PromptBehaviorVersion::LegacyV1,
        },
        entries,
        TimestampMillis::new(1),
    )
    .expect("prompt")
    .id;
    let character_id = seed_character(database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.direct_prompt_id = Some(prompt_id);
    });
    let conversation = ConversationLaunchPlanner::new(database)
        .launch_direct(&request(character_id, operation_key), NOW)
        .expect("launch direct")
        .value
        .conversation;
    let sent = ConversationRepository::begin_send(
        database,
        &direct_send_command(&conversation, &format!("{operation_key}-send"), "Hello."),
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("send direct message");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    crate::ConversationContextAssembler::new(database)
        .assemble(context_request_for(
            database,
            conversation.id,
            source_message_id,
        ))
        .await
        .expect("assemble context")
        .messages
        .into_iter()
        .map(|message| {
            let text = message
                .parts
                .iter()
                .filter_map(|part| match part {
                    ProviderContextPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>();
            (message.role, text)
        })
        .collect()
}

fn placed_entry(
    text: &str,
    role: lettuce_context::PromptEntryRole,
    position: lettuce_context::PromptEntryPosition,
    depth: u32,
) -> lettuce_context::PromptEntryDraft {
    lettuce_context::PromptEntryDraft {
        role,
        injection_position: position,
        depth,
        conditional_min_messages: None,
        ..text_entry(text)
    }
}

#[tokio::test]
async fn in_chat_depth_counts_only_conversation_messages_like_legacy() {
    let database = database_with_builtins();
    let messages = assembled_messages_with_prompt(
        &database,
        false,
        vec![
            text_entry("Base."),
            placed_entry(
                "Deep note.",
                lettuce_context::PromptEntryRole::System,
                lettuce_context::PromptEntryPosition::InChat,
                5,
            ),
        ],
        "in-chat-depth",
    )
    .await;
    assert_eq!(
        messages,
        vec![
            (MessageRole::System, "Base.".to_owned()),
            (MessageRole::System, "Deep note.".to_owned()),
            (MessageRole::User, "Hello.".to_owned()),
        ]
    );
}

#[tokio::test]
async fn a_condensed_prompt_merges_like_legacy_condense_entries() {
    let database = database_with_builtins();
    let messages = assembled_messages_with_prompt(
        &database,
        true,
        vec![
            text_entry("System rules."),
            placed_entry(
                "User framing.",
                lettuce_context::PromptEntryRole::User,
                lettuce_context::PromptEntryPosition::Relative,
                0,
            ),
            placed_entry(
                "Turn note.",
                lettuce_context::PromptEntryRole::System,
                lettuce_context::PromptEntryPosition::InChat,
                0,
            ),
            placed_entry(
                "Late note.",
                lettuce_context::PromptEntryRole::User,
                lettuce_context::PromptEntryPosition::InChat,
                0,
            ),
            placed_entry(
                "Earlier note.",
                lettuce_context::PromptEntryRole::System,
                lettuce_context::PromptEntryPosition::InChat,
                1,
            ),
        ],
        "condensed-prompt",
    )
    .await;
    assert_eq!(
        messages,
        vec![
            (
                MessageRole::System,
                "System rules.\n\nUser framing.".to_owned()
            ),
            (MessageRole::System, "Earlier note.".to_owned()),
            (MessageRole::User, "Hello.".to_owned()),
            (MessageRole::System, "Turn note.\n\nLate note.".to_owned()),
        ]
    );
}

#[tokio::test]
async fn a_manual_memory_send_adds_the_relevant_memories_block_like_legacy() {
    let database = database_with_builtins();
    let character_id = plain_character(&database);
    let conversation = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "manual-memories"), NOW)
        .expect("launch direct")
        .value
        .conversation;
    let sent = ConversationRepository::begin_send(
        &database,
        &direct_send_command(&conversation, "manual-memories-send", "Hello."),
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("send direct message");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    let request = |dynamic: bool| {
        let mut request = context_request_for(&database, conversation.id, source_message_id);
        request.prompt_runtime.dynamic_memory_enabled = dynamic;
        request.memory = Some(lettuce_conversations::MemoryContribution {
            attribution: lettuce_conversations::MemoryAttribution {
                revision_id: lettuce_types::MemoryRevisionId::new(),
            },
            summary: None,
            key_memories: vec![lettuce_conversations::MemoryPromptLine {
                memory_id: None,
                match_score_basis_points: None,
                text: "Ada fears the sea.".into(),
                observed: None,
            }],
            perspective_memories: Vec::new(),
            private_memories: Vec::new(),
        });
        request
    };
    let block = "Relevant memories:\n- Ada fears the sea.";
    let (_, manual) = assembled_prompt_with_text(&database, request(false)).await;
    assert!(manual.contains(block));
    let (_, dynamic) = assembled_prompt_with_text(&database, request(true)).await;
    assert!(!dynamic.contains(block));
    // The ordering note is confined to dynamic (relevance-ranked) memory.
    assert!(
        !manual.contains("ordered by estimated relevance"),
        "{manual}"
    );
    assert!(
        dynamic.contains("ordered by estimated relevance"),
        "{dynamic}"
    );
}

#[tokio::test]
async fn a_reasoning_condition_follows_the_turns_reasoning_setting() {
    let database = database_with_builtins();
    let prompt_id = PromptRepository::create_user_draft(
        &database,
        PromptMetadataDraft {
            name: "Reasoning".into(),
            purpose: PromptPurpose::DirectChat,
            condense: false,
            behavior_version: PromptBehaviorVersion::LegacyV1,
        },
        vec![
            text_entry("Base."),
            lettuce_context::PromptEntryDraft {
                system_prompt: false,
                conditions: Some(lettuce_context::PromptEntryCondition::ReasoningEnabled {
                    value: true,
                }),
                ..text_entry("Think first.")
            },
        ],
        TimestampMillis::new(1),
    )
    .expect("prompt")
    .id;
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.direct_prompt_id = Some(prompt_id);
    });
    let conversation = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "reasoning-condition"), NOW)
        .expect("launch direct")
        .value
        .conversation;
    let sent = ConversationRepository::begin_send(
        &database,
        &direct_send_command(&conversation, "reasoning-condition-send", "Hello."),
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("send direct message");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    let request = |enabled: bool| {
        let mut request = context_request_for(&database, conversation.id, source_message_id);
        request.capabilities.reasoning = lettuce_models::CapabilityStatus::Supported;
        request.prompt_runtime.reasoning_enabled = enabled;
        request
    };
    let (_, off) = assembled_prompt_with_text(&database, request(false)).await;
    assert!(!off.contains("Think first."));
    let (_, on) = assembled_prompt_with_text(&database, request(true)).await;
    assert!(on.contains("Think first."));
}

fn set_character_texts(
    database: &Database,
    character_id: CharacterId,
    definition: Option<&str>,
    description: Option<&str>,
) {
    let character = CharacterRepository::get(database, character_id)
        .expect("character")
        .expect("exists")
        .character;
    let mut profile = character.profile.clone();
    profile.definition = definition.map(str::to_owned);
    profile.description = description.map(str::to_owned);
    CharacterRepository::revise_profile(database, character_id, character.revision, profile, NOW)
        .expect("revise character profile");
}

fn set_default_persona(database: &Database, persona_id: PersonaId) {
    let revision = PersonaRepository::get_default_snapshot(database)
        .expect("default snapshot")
        .state
        .revision;
    PersonaRepository::set_default(database, persona_id, revision, NOW).expect("set default");
}

async fn direct_prompt_text(
    database: &Database,
    launch: DirectConversationLaunchRequest,
    key: &str,
) -> impl AsyncFn() -> String {
    let conversation = ConversationLaunchPlanner::new(database)
        .launch_direct(&launch, NOW)
        .expect("launch direct")
        .value
        .conversation;
    let sent = ConversationRepository::begin_send(
        database,
        &direct_send_command(&conversation, &format!("{key}-send"), "Hello."),
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("send direct message");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    let conversation_id = conversation.id;
    async move || {
        assembled_prompt_with_text(
            database,
            context_request_for(database, conversation_id, source_message_id),
        )
        .await
        .1
    }
}

#[tokio::test]
async fn a_chat_reads_its_persona_and_character_live_like_legacy_choose_persona() {
    let database = database_with_builtins();
    let prompt_id = prompt_with_text(
        &database,
        "Identity",
        PromptPurpose::DirectChat,
        "Char={{char}} Desc={{char.desc}} User={{user}}",
    );
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.direct_prompt_id = Some(prompt_id);
    });
    let mara = seed_persona(&database, "Mara");
    let nia = seed_persona(&database, "Nia");
    let ola = seed_persona(&database, "Ola");
    set_default_persona(&database, mara);

    let inherited = direct_prompt_text(
        &database,
        request(character_id, "live-default-persona"),
        "a",
    )
    .await;
    let mut explicit = request(character_id, "live-explicit-persona");
    explicit.persona = LaunchSelection::Explicit(ola);
    let explicit = direct_prompt_text(&database, explicit, "b").await;
    assert!(inherited().await.contains("User=Mara"));
    assert!(explicit().await.contains("User=Ola"));

    set_default_persona(&database, nia);
    set_character_texts(&database, character_id, Some("Ada now sails."), None);
    let text = inherited().await;
    assert!(text.contains("User=Nia"), "{text}");
    assert!(text.contains("Desc=Ada now sails."), "{text}");
    assert!(explicit().await.contains("User=Ola"));

    let persona = PersonaRepository::get(&database, ola)
        .expect("persona")
        .expect("exists");
    PersonaRepository::archive(
        &database,
        lettuce_characters::PersonaArchiveRequest {
            persona_id: ola,
            expected_persona_revision: persona.revision,
            expected_default_revision: None,
            now: NOW,
        },
    )
    .expect("archive persona");
    assert!(explicit().await.contains("User=Nia"));
}

#[tokio::test]
async fn a_group_turn_reads_its_members_and_lorebook_switch_live() {
    let database = database_with_builtins();
    let roleplay = prompt_with_text(
        &database,
        "Play",
        PromptPurpose::GroupChatRoleplay,
        "Play cast:\n{{group_characters}}",
    );
    let first = seed_named_character_with(&database, "Ada", |defaults| {
        defaults.group_roleplay_prompt_id = Some(roleplay);
    });
    let second = seed_named_character(&database, "Bea");
    let third = seed_named_character(&database, "Cy");
    let book = seed_lorebook(&database, "Ada lore");
    add_lore_entry(&database, book, "Ada's harbour.");
    CharacterLorebookBindingRepository::bind_character_lorebook(
        &database,
        first,
        Revision::INITIAL,
        LorebookBindingCreate {
            lorebook_id: book,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind speaker book");
    let group_id = seed_group(
        &database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| {
            group.group_roleplay_prompt_id = Some(roleplay);
        },
    );
    let conversation = ConversationLaunchPlanner::new(&database)
        .launch_group(&group_request(group_id, "live-group-launch"), NOW)
        .expect("launch group")
        .value
        .conversation;
    let sent = ConversationRepository::begin_send(
        &database,
        &direct_send_command(&conversation, "live-group-send", "Hello cast."),
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("send group message");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    let speaker = conversation
        .participants
        .iter()
        .find(|participant| {
            participant.source == lettuce_conversations::ParticipantSource::Character(first)
        })
        .expect("speaker")
        .id;
    let turn = || async {
        let mut request = context_request_for(&database, conversation.id, source_message_id);
        request.selected_speaker = Some(lettuce_conversations::SelectedSpeakerDecision {
            participant_id: speaker,
            method: lettuce_conversations::SpeakerDecisionMethod::Explicit,
            fallback: lettuce_conversations::SpeakerFallback::None,
            reference: None,
            rationale_summary: None,
            decision_model: None,
            usage_event_id: None,
        });
        assembled_prompt_with_text(&database, request).await.1
    };
    let text = turn().await;
    assert!(
        text.contains("Play cast:\n- Bea: A member of the cast"),
        "{text}"
    );
    assert!(text.contains("Ada's harbour."), "{text}");

    set_character_texts(&database, second, Some("Bea keeps the lighthouse."), None);
    let group = GroupRepository::get(&database, group_id)
        .expect("group")
        .expect("exists")
        .group;
    let group = GroupRepository::replace_members(
        &database,
        group_id,
        group.revision,
        vec![member(first, 0), member(second, 1), member(third, 2)],
        NOW,
    )
    .expect("add a member");
    GroupRepository::set_disable_character_lorebooks(
        &database,
        group_id,
        group.revision,
        true,
        NOW,
    )
    .expect("disable character lorebooks");
    let text = turn().await;
    assert!(
        text.contains("Play cast:\n- Bea: Bea keeps the lighthouse.\n- Cy: A member of the cast"),
        "{text}"
    );
    assert!(!text.contains("Ada's harbour."), "{text}");
}

#[tokio::test]
async fn a_chat_launched_without_a_default_persona_follows_one_set_later_unless_turned_off() {
    let database = database_with_builtins();
    let prompt_id = prompt_with_text(
        &database,
        "Identity",
        PromptPurpose::DirectChat,
        "User={{user}}",
    );
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.direct_prompt_id = Some(prompt_id);
    });
    let inherited =
        direct_prompt_text(&database, request(character_id, "no-default-inherit"), "a").await;
    let mut off = request(character_id, "no-default-off");
    off.persona = LaunchSelection::Disabled;
    let off = direct_prompt_text(&database, off, "b").await;
    assert!(inherited().await.contains("User=Traveller"));

    let mara = seed_persona(&database, "Mara");
    set_default_persona(&database, mara);
    assert!(inherited().await.contains("User=Mara"));
    let text = off().await;
    assert!(text.contains("User=Traveller"), "{text}");
}

#[tokio::test]
async fn a_group_launched_without_a_persona_follows_the_groups_later_persona() {
    let database = database_with_builtins();
    let prompt_id = prompt_with_text(
        &database,
        "Group identity",
        PromptPurpose::GroupChatRoleplay,
        "User={{user}}",
    );
    let first = seed_named_character_with(&database, "Ada", |defaults| {
        defaults.group_roleplay_prompt_id = Some(prompt_id);
    });
    let second = seed_named_character(&database, "Bea");
    let group_id = seed_group(
        &database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| {
            group.group_roleplay_prompt_id = Some(prompt_id);
            group.persona = Selection::Disabled;
        },
    );
    let conversation = ConversationLaunchPlanner::new(&database)
        .launch_group(&group_request(group_id, "group-no-persona"), NOW)
        .expect("launch group")
        .value
        .conversation;
    let ConversationKind::Group(details) = &conversation.kind else {
        panic!("group conversation");
    };
    assert_eq!(details.group.persona, SnapshotSelection::Disabled);
    let sent = ConversationRepository::begin_send(
        &database,
        &direct_send_command(&conversation, "group-no-persona-send", "Hello cast."),
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("send group message");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    let speaker = conversation
        .participants
        .iter()
        .find(|participant| {
            participant.source == lettuce_conversations::ParticipantSource::Character(first)
        })
        .expect("speaker")
        .id;
    let turn = || async {
        let mut request = context_request_for(&database, conversation.id, source_message_id);
        request.selected_speaker = Some(lettuce_conversations::SelectedSpeakerDecision {
            participant_id: speaker,
            method: lettuce_conversations::SpeakerDecisionMethod::Explicit,
            fallback: lettuce_conversations::SpeakerFallback::None,
            reference: None,
            rationale_summary: None,
            decision_model: None,
            usage_event_id: None,
        });
        assembled_prompt_with_text(&database, request).await.1
    };
    assert!(turn().await.contains("User=Traveller"));
    let mara = seed_persona(&database, "Mara");
    let revision = GroupRepository::get(&database, group_id)
        .expect("group")
        .expect("exists")
        .group
        .revision;
    GroupRepository::set_persona(
        &database,
        group_id,
        revision,
        Selection::Explicit(mara),
        NOW,
    )
    .expect("give the group a persona");
    assert!(turn().await.contains("User=Mara"));
}

fn text_entry(text: &str) -> lettuce_context::PromptEntryDraft {
    lettuce_context::PromptEntryDraft {
        built_in_entry_key: None,
        name: "Voice".into(),
        role: lettuce_context::PromptEntryRole::System,
        content: text.into(),
        enabled: true,
        injection_position: lettuce_context::PromptEntryPosition::Relative,
        depth: 0,
        conditional_min_messages: None,
        interval_turns: None,
        system_prompt: true,
        conditions: None,
        payload: None,
    }
}

fn prompt_with_text(
    database: &Database,
    name: &str,
    purpose: PromptPurpose,
    text: &str,
) -> lettuce_types::PromptDocumentId {
    PromptRepository::create_user_draft(
        database,
        PromptMetadataDraft {
            name: name.into(),
            purpose,
            condense: false,
            behavior_version: PromptBehaviorVersion::LegacyV1,
        },
        vec![text_entry(text)],
        TimestampMillis::new(1),
    )
    .expect("prompt")
    .id
}

fn rewrite_prompt(database: &Database, prompt_id: lettuce_types::PromptDocumentId, text: &str) {
    let document = PromptRepository::get(database, prompt_id)
        .expect("read prompt")
        .expect("prompt exists");
    let entry = document.entries.first().expect("prompt entry");
    PromptRepository::mutate_entries(
        database,
        prompt_id,
        document.revision,
        lettuce_context::PromptEntryMutation::Update {
            entry_id: entry.id,
            draft: lettuce_context::PromptEntryDraft {
                built_in_entry_key: entry.built_in_entry_key.clone(),
                name: entry.name.clone(),
                role: entry.role,
                content: text.into(),
                enabled: entry.enabled,
                injection_position: entry.injection_position,
                depth: entry.depth,
                conditional_min_messages: entry.conditional_min_messages,
                interval_turns: entry.interval_turns,
                system_prompt: entry.system_prompt,
                conditions: None,
                payload: entry.payload.clone(),
            },
        },
        NOW,
    )
    .expect("rewrite prompt");
}

fn set_direct_prompt(
    database: &Database,
    character_id: CharacterId,
    prompt_id: Option<lettuce_types::PromptDocumentId>,
) {
    let character = CharacterRepository::get(database, character_id)
        .expect("character")
        .expect("exists")
        .character;
    let mut defaults = character.defaults.clone();
    defaults.direct_prompt_id = prompt_id;
    CharacterRepository::update_defaults(database, character_id, character.revision, defaults, NOW)
        .expect("update direct prompt");
}

async fn assembled_prompt_with_text(
    database: &Database,
    request: ContextRequest,
) -> (Option<(lettuce_types::PromptDocumentId, Revision)>, String) {
    let context = crate::ConversationContextAssembler::new(database)
        .assemble(request)
        .await
        .expect("assemble context");
    let text = context
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter_map(|part| match part {
            ProviderContextPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    (
        context
            .attributions
            .prompt
            .map(|prompt| (prompt.document_id, prompt.revision)),
        text,
    )
}

fn disable_conversation_prompt(
    database: &Database,
    conversation_id: lettuce_types::ConversationId,
) {
    database
        .update_settings(
            lettuce_conversations::PreparedConversationSettingsUpdate::new(
                lettuce_conversations::UpdateConversationSettings {
                    conversation_id,
                    expected_settings_revision: current_settings_revision(
                        database,
                        conversation_id,
                    ),
                    operation: OperationToken {
                        key: IdempotencyKey::new("disable-prompt").expect("key"),
                        request_digest: ContentHash::parse("ce".repeat(32)).expect("digest"),
                    },
                    patch: lettuce_conversations::CurrentConversationSettingsPatch {
                        prompt: lettuce_conversations::PatchValue::Clear,
                        ..lettuce_conversations::CurrentConversationSettingsPatch::default()
                    },
                },
                Vec::new(),
            )
            .expect("prepared prompt disable"),
            TimestampMillis::new(
                ConversationReader::get(database, conversation_id)
                    .expect("conversation")
                    .conversation
                    .updated_at
                    .get()
                    .max(NOW.get() + 5),
            ),
        )
        .expect("disable conversation prompt");
}

fn set_app_default_prompt(database: &Database, prompt_id: Option<lettuce_types::PromptDocumentId>) {
    let revision = GlobalSettingsStore::load(database)
        .expect("settings")
        .revision;
    database
        .set_default_prompt_document(prompt_id, revision)
        .expect("set app default prompt");
}

struct LiveTurn {
    conversation_id: lettuce_types::ConversationId,
    source_message_id: MessageId,
}

impl LiveTurn {
    fn start(database: &Database, launch: &DirectConversationLaunchRequest) -> Self {
        let conversation = ConversationLaunchPlanner::new(database)
            .launch_direct(launch, NOW)
            .expect("launch direct")
            .value
            .conversation;
        let sent = ConversationRepository::begin_send(
            database,
            &direct_send_command(
                &conversation,
                &format!("{}-send", conversation.id),
                "Hello.",
            ),
            TimestampMillis::new(NOW.get() + 10),
        )
        .expect("send direct message");
        let source_message_id = match sent.value.turn.input {
            GenerationInput::UserMessage { message_id } => message_id,
            ref other => panic!("expected user-message input, got {other:?}"),
        };
        Self {
            conversation_id: conversation.id,
            source_message_id,
        }
    }

    async fn prompt(
        &self,
        database: &Database,
    ) -> (Option<(lettuce_types::PromptDocumentId, Revision)>, String) {
        assembled_prompt_with_text(
            database,
            context_request_for(database, self.conversation_id, self.source_message_id),
        )
        .await
    }
}

fn reset_conversation_prompt(
    database: &Database,
    conversation_id: lettuce_types::ConversationId,
    operation_key: &str,
) {
    database
        .update_settings(
            lettuce_conversations::PreparedConversationSettingsUpdate::new(
                lettuce_conversations::UpdateConversationSettings {
                    conversation_id,
                    expected_settings_revision: current_settings_revision(
                        database,
                        conversation_id,
                    ),
                    operation: OperationToken {
                        key: IdempotencyKey::new(operation_key).expect("key"),
                        request_digest: ContentHash::parse("cf".repeat(32)).expect("digest"),
                    },
                    patch: lettuce_conversations::CurrentConversationSettingsPatch {
                        prompt: lettuce_conversations::PatchValue::UseLaunchDefault,
                        ..lettuce_conversations::CurrentConversationSettingsPatch::default()
                    },
                },
                Vec::new(),
            )
            .expect("prepared prompt reset"),
            TimestampMillis::new(
                ConversationReader::get(database, conversation_id)
                    .expect("conversation")
                    .conversation
                    .updated_at
                    .get()
                    .max(NOW.get() + 6),
            ),
        )
        .expect("reset conversation prompt");
}

fn set_starter_prompt(
    database: &Database,
    character_id: CharacterId,
    starter_id: lettuce_types::ConversationStarterId,
    prompt_id: Option<lettuce_types::PromptDocumentId>,
) {
    let details = CharacterRepository::get(database, character_id)
        .expect("character")
        .expect("character exists");
    let starter = details
        .starters
        .iter()
        .find(|starter| starter.id == starter_id)
        .expect("starter exists");
    lettuce_characters::StarterRepository::update_starter(
        database,
        character_id,
        details.character.revision,
        starter_id,
        lettuce_characters::ConversationStarterDraftUpdate {
            name: starter.name.clone(),
            scene_id: starter.scene_id,
            prompt_id,
            lorebooks: starter.lorebooks.clone(),
        },
        NOW,
    )
    .expect("update starter prompt");
}

#[tokio::test]
async fn a_direct_turn_follows_the_character_prompt_live_and_its_override_wins() {
    let database = database_with_builtins();
    let first = prompt_with_text(&database, "First", PromptPurpose::DirectChat, "First voice");
    let second = prompt_with_text(
        &database,
        "Second",
        PromptPurpose::DirectChat,
        "Second voice",
    );
    let selected = prompt_with_text(
        &database,
        "Selected",
        PromptPurpose::DirectChat,
        "Chosen voice",
    );
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.direct_prompt_id = Some(first);
    });
    let turn = LiveTurn::start(&database, &request(character_id, "live-character-launch"));

    let (prompt, text) = turn.prompt(&database).await;
    assert_eq!(prompt, Some((first, Revision::INITIAL)));
    assert!(text.contains("First voice"));

    rewrite_prompt(&database, first, "First voice, edited");
    let (prompt, text) = turn.prompt(&database).await;
    assert_eq!(
        prompt,
        Some((first, Revision::INITIAL.next().expect("next")))
    );
    assert!(
        text.contains("First voice, edited"),
        "the character prompt's edit is read live"
    );

    set_direct_prompt(&database, character_id, Some(second));
    let (prompt, text) = turn.prompt(&database).await;
    assert_eq!(
        prompt.map(|(id, _)| id),
        Some(second),
        "a chat follows the prompt the character points at now"
    );
    assert!(text.contains("Second voice"));
    assert!(!text.contains("First voice"));

    override_conversation_prompt(&database, turn.conversation_id, selected, "live-select");
    let (prompt, text) = turn.prompt(&database).await;
    assert_eq!(prompt.map(|(id, _)| id), Some(selected));
    assert!(text.contains("Chosen voice"));
    rewrite_prompt(&database, selected, "Chosen voice, edited");
    let (_, text) = turn.prompt(&database).await;
    assert!(
        text.contains("Chosen voice, edited"),
        "the chat's selected prompt is read live"
    );
    set_direct_prompt(&database, character_id, Some(first));
    assert_eq!(
        turn.prompt(&database).await.0.map(|(id, _)| id),
        Some(selected),
        "the chat's override wins over the character's prompt"
    );
    reset_conversation_prompt(&database, turn.conversation_id, "live-reset");
    assert_eq!(
        turn.prompt(&database).await.0.map(|(id, _)| id),
        Some(first),
        "resetting the override returns to the live chain"
    );
    set_direct_prompt(&database, character_id, Some(second));
    override_conversation_prompt(&database, turn.conversation_id, selected, "live-reselect");
    let revision = PromptRepository::get(&database, selected)
        .expect("read selected")
        .expect("selected exists")
        .revision;
    PromptRepository::archive(&database, selected, revision, NOW).expect("archive selected");
    let (prompt, text) = turn.prompt(&database).await;
    assert_eq!(
        prompt.map(|(id, _)| id),
        Some(second),
        "an archived selection falls through to the live character's prompt"
    );
    assert!(!text.contains("Chosen voice"));
}

#[tokio::test]
async fn a_direct_turn_on_the_app_default_follows_the_character_and_app_default_live() {
    let database = database_with_builtins();
    let bundled = BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(NOW)
        .expect("prompt ids")
        .get(BuiltInPromptId::AppDefault);
    let character_prompt = prompt_with_text(
        &database,
        "Character",
        PromptPurpose::DirectChat,
        "Character voice",
    );
    let app_default = prompt_with_text(&database, "App", PromptPurpose::DirectChat, "App voice");
    let character_id = plain_character(&database);
    let turn = LiveTurn::start(&database, &request(character_id, "app-default-launch"));
    let (prompt, _) = turn.prompt(&database).await;
    assert_eq!(prompt.map(|(id, _)| id), Some(bundled));

    set_direct_prompt(&database, character_id, Some(character_prompt));
    let (prompt, text) = turn.prompt(&database).await;
    assert_eq!(
        prompt.map(|(id, _)| id),
        Some(character_prompt),
        "a chat that launched on the app default follows the character's new prompt"
    );
    assert!(text.contains("Character voice"));

    set_direct_prompt(&database, character_id, None);
    set_app_default_prompt(&database, Some(app_default));
    let (prompt, text) = turn.prompt(&database).await;
    assert_eq!(prompt.map(|(id, _)| id), Some(app_default));
    assert!(text.contains("App voice"));
    rewrite_prompt(&database, app_default, "App voice, edited");
    let (_, text) = turn.prompt(&database).await;
    assert!(
        text.contains("App voice, edited"),
        "the app default prompt is read live"
    );

    set_app_default_prompt(&database, None);
    let (prompt, _) = turn.prompt(&database).await;
    let (_, bundled_revision) = prompt.expect("bundled app default");
    rewrite_prompt(&database, bundled, "Bundled voice");
    let (prompt, text) = turn.prompt(&database).await;
    assert_eq!(prompt.map(|(id, _)| id), Some(bundled));
    assert!(prompt.is_some_and(|(_, revision)| revision > bundled_revision));
    assert!(
        text.contains("Bundled voice"),
        "the bundled prompt's edit is read live"
    );
}

#[tokio::test]
async fn a_direct_turn_follows_a_starter_prompt_live_and_honors_selection_states() {
    let database = database_with_builtins();
    let starter_prompt = prompt_with_text(
        &database,
        "Starter",
        PromptPurpose::DirectChat,
        "Starter voice",
    );
    let character_prompt = prompt_with_text(
        &database,
        "Character",
        PromptPurpose::DirectChat,
        "Character voice",
    );
    let companion_prompt = prompt_with_text(
        &database,
        "Companion",
        PromptPurpose::CompanionChat,
        "Companion voice",
    );
    let mut starter = starter_with(CharacterId::new(), 0, "Greeting", Vec::new());
    starter.prompt_id = Some(starter_prompt);
    let starter_id = starter.id;
    let character_id = seed_character(
        &database,
        Vec::new(),
        Vec::new(),
        vec![starter],
        |defaults| defaults.direct_prompt_id = Some(character_prompt),
    );

    let started = LiveTurn::start(
        &database,
        &request_with_starter(character_id, "starter-launch", starter_id),
    );
    let (prompt, _) = started.prompt(&database).await;
    assert_eq!(prompt.map(|(id, _)| id), Some(starter_prompt));
    rewrite_prompt(&database, starter_prompt, "Starter voice, edited");
    set_direct_prompt(&database, character_id, None);
    let (prompt, text) = started.prompt(&database).await;
    assert_eq!(prompt.map(|(id, _)| id), Some(starter_prompt));
    assert!(
        text.contains("Starter voice, edited"),
        "the starter's prompt is read live"
    );
    let second_starter_prompt = prompt_with_text(
        &database,
        "Second starter",
        PromptPurpose::DirectChat,
        "Second starter voice",
    );
    set_starter_prompt(
        &database,
        character_id,
        starter_id,
        Some(second_starter_prompt),
    );
    let (prompt, text) = started.prompt(&database).await;
    assert_eq!(
        prompt.map(|(id, _)| id),
        Some(second_starter_prompt),
        "a chat follows the prompt its starter points at now"
    );
    assert!(text.contains("Second starter voice"));
    override_conversation_prompt(
        &database,
        started.conversation_id,
        character_prompt,
        "starter-override",
    );
    assert_eq!(
        started.prompt(&database).await.0.map(|(id, _)| id),
        Some(character_prompt),
        "the chat's override wins over the starter's prompt"
    );
    reset_conversation_prompt(&database, started.conversation_id, "starter-reset");
    set_direct_prompt(&database, character_id, Some(character_prompt));
    set_starter_prompt(&database, character_id, starter_id, None);
    assert_eq!(
        started.prompt(&database).await.0.map(|(id, _)| id),
        Some(character_prompt),
        "a starter without a prompt falls through to the character's prompt"
    );
    set_starter_prompt(&database, character_id, starter_id, Some(starter_prompt));
    assert_eq!(
        started.prompt(&database).await.0.map(|(id, _)| id),
        Some(starter_prompt)
    );
    let revision = CharacterRepository::get(&database, character_id)
        .expect("character")
        .expect("character exists")
        .character
        .revision;
    lettuce_characters::StarterRepository::remove_starter(
        &database,
        character_id,
        revision,
        starter_id,
        None,
        NOW,
    )
    .expect("remove starter");
    assert_eq!(
        started.prompt(&database).await.0.map(|(id, _)| id),
        Some(character_prompt),
        "a removed starter falls through to the character's prompt"
    );

    let disabled = LiveTurn::start(&database, &request(character_id, "disabled-launch"));
    disable_conversation_prompt(&database, disabled.conversation_id);
    assert_eq!(
        disabled.prompt(&database).await.0,
        None,
        "a disabled prompt yields none"
    );

    let companion = LiveTurn::start(&database, &request(character_id, "companion-select-launch"));
    override_conversation_prompt(
        &database,
        companion.conversation_id,
        companion_prompt,
        "companion-select",
    );
    let (prompt, text) = companion.prompt(&database).await;
    assert_eq!(prompt.map(|(id, _)| id), Some(companion_prompt));
    assert!(
        text.contains("Companion voice"),
        "a companion-chat selection is used"
    );
    let group_prompt = prompt_with_text(
        &database,
        "Group",
        PromptPurpose::GroupChatRoleplay,
        "Group voice",
    );
    let group = LiveTurn::start(&database, &request(character_id, "group-select-launch"));
    override_conversation_prompt(
        &database,
        group.conversation_id,
        group_prompt,
        "group-select",
    );
    let (prompt, text) = group.prompt(&database).await;
    assert_eq!(prompt.map(|(id, _)| id), Some(group_prompt));
    assert!(
        text.contains("Group voice"),
        "a group-chat selection is used"
    );
}

#[tokio::test]
async fn a_group_turn_reads_its_prompt_and_lorebooks_live() {
    let database = database_with_builtins();
    let group_prompt = prompt_with_text(
        &database,
        "Group",
        PromptPurpose::GroupChatRoleplay,
        "Group voice",
    );
    let first = seed_named_character_with(&database, "Ada", |defaults| {
        defaults.group_roleplay_prompt_id = Some(group_prompt);
    });
    let second = seed_named_character(&database, "Bea");
    let group_id = seed_group(
        &database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| {
            group.group_roleplay_prompt_id = Some(group_prompt);
        },
    );
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_group(&group_request(group_id, "group-snapshot-launch"), NOW)
        .expect("launch group");
    let conversation = launched.value.conversation;
    let sent = ConversationRepository::begin_send(
        &database,
        &direct_send_command(&conversation, "group-snapshot-send", "Hello cast."),
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("send group message");
    let source_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    let speaker = conversation
        .participants
        .iter()
        .find(|participant| participant.role == ParticipantRole::Character)
        .expect("speaker")
        .id;
    let turn = || {
        let mut request = context_request_for(&database, conversation.id, source_message_id);
        request.selected_speaker = Some(lettuce_conversations::SelectedSpeakerDecision {
            participant_id: speaker,
            method: lettuce_conversations::SpeakerDecisionMethod::Explicit,
            fallback: lettuce_conversations::SpeakerFallback::None,
            reference: None,
            rationale_summary: None,
            decision_model: None,
            usage_event_id: None,
        });
        request
    };
    rewrite_prompt(&database, group_prompt, "Group voice, edited");
    let (prompt, text) = assembled_prompt_with_text(&database, turn()).await;
    assert_eq!(prompt.map(|(id, _)| id), Some(group_prompt));
    assert!(text.contains("Group voice, edited"));

    let group_book = seed_lorebook(&database, "Group lore");
    add_lore_entry(&database, group_book, "The group harbour.");
    let speaker_book = seed_lorebook(&database, "Speaker lore");
    add_lore_entry(&database, speaker_book, "The speaker tide.");
    let group = GroupRepository::get(&database, group_id)
        .expect("group")
        .expect("exists");
    GroupLorebookBindingRepository::bind_group_lorebook(
        &database,
        group_id,
        group.group.revision,
        LorebookBindingCreate {
            lorebook_id: group_book,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind group book");
    CharacterLorebookBindingRepository::bind_character_lorebook(
        &database,
        first,
        Revision::INITIAL,
        LorebookBindingCreate {
            lorebook_id: speaker_book,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind speaker book");
    let (_, text) = assembled_prompt_with_text(&database, turn()).await;
    let group_at = text.find("The group harbour.").expect("group lore");
    let speaker_at = text.find("The speaker tide.").expect("speaker lore");
    assert!(group_at < speaker_at);

    database
        .update_settings(
            lettuce_conversations::PreparedConversationSettingsUpdate::new(
                lettuce_conversations::UpdateConversationSettings {
                    conversation_id: conversation.id,
                    expected_settings_revision: None,
                    operation: OperationToken {
                        key: IdempotencyKey::new("empty-group-books").expect("key"),
                        request_digest: ContentHash::parse("cf".repeat(32)).expect("digest"),
                    },
                    patch: lettuce_conversations::CurrentConversationSettingsPatch {
                        lorebooks: lettuce_conversations::PatchValue::Clear,
                        ..lettuce_conversations::CurrentConversationSettingsPatch::default()
                    },
                },
                Vec::new(),
            )
            .expect("prepared lorebook override"),
            TimestampMillis::new(NOW.get() + 20),
        )
        .expect("empty the group books");
    let (_, text) = assembled_prompt_with_text(&database, turn()).await;
    assert!(!text.contains("The group harbour."));
    assert!(text.contains("The speaker tide."));
    let (prompt, _) = assembled_prompt_with_text(&database, turn()).await;
    assert_eq!(
        prompt.map(|(id, _)| id),
        Some(group_prompt),
        "a group keeps reading its member prompt live"
    );
}

#[test]
fn scene_only_launch_materializes_one_trimmed_scene_message() {
    let database = database();
    let scene = text_scene(CharacterId::new(), 0, "  A quiet harbour at dawn.  ");
    let scene_id = scene.id;
    let character_id = seed_character(&database, vec![scene], Vec::new(), Vec::new(), |defaults| {
        defaults.default_scene_id = Some(scene_id);
    });
    let plan = plan_for(&database, &request(character_id, "scene-only"));
    let details = direct_details(&plan);
    assert!(matches!(details.scene, SnapshotSelection::Inherited(_)));
    assert_eq!(plan.initial_timeline.entries.len(), 1);
    let entry = &plan.initial_timeline.entries[0];
    assert_eq!(entry.role, MessageRole::Scene);
    assert_eq!(entry.author_participant_id, None);
    assert_eq!(message_text(&entry.parts[0]), "A quiet harbour at dawn.");
    assert!(matches!(
        entry.origin,
        InitialMessageOrigin::SelectedScene { .. }
    ));
}

#[test]
fn starter_only_launch_maps_roles_authors_and_origins() {
    let database = database();
    let starter = starter_with(
        CharacterId::new(),
        0,
        "Greeting",
        vec![
            message(StarterRole::User, "Hello"),
            message(StarterRole::Assistant, "Welcome."),
        ],
    );
    let starter_id = starter.id;
    let user_message_id = starter.messages[0].id;
    let character_id = seed_character(&database, Vec::new(), Vec::new(), vec![starter], |_| {});
    let plan = plan_for(
        &database,
        &request_with_starter(character_id, "starter-only", starter_id),
    );
    let user = plan
        .participants
        .iter()
        .find(|participant| participant.role == ParticipantRole::User)
        .expect("user participant")
        .id;
    let character = plan
        .participants
        .iter()
        .find(|participant| participant.role == ParticipantRole::Character)
        .expect("character participant")
        .id;
    assert_eq!(plan.initial_timeline.entries.len(), 2);
    assert_eq!(plan.initial_timeline.entries[0].role, MessageRole::User);
    assert_eq!(
        plan.initial_timeline.entries[0].author_participant_id,
        Some(user)
    );
    assert!(matches!(
        plan.initial_timeline.entries[0].origin,
        InitialMessageOrigin::StarterMessage { starter_message_id, .. }
            if starter_message_id == user_message_id
    ));
    assert_eq!(
        plan.initial_timeline.entries[1].role,
        MessageRole::Assistant
    );
    assert_eq!(
        plan.initial_timeline.entries[1].author_participant_id,
        Some(character)
    );
}

#[test]
fn scene_and_starter_launch_puts_the_scene_first() {
    let database = database();
    let scene = text_scene(CharacterId::new(), 0, "The room is quiet.");
    let scene_id = scene.id;
    let mut starter = starter_with(
        CharacterId::new(),
        0,
        "Greeting",
        vec![message(StarterRole::Assistant, "Welcome.")],
    );
    starter.scene_id = Some(scene_id);
    let starter_id = starter.id;
    let character_id = seed_character(&database, vec![scene], Vec::new(), vec![starter], |_| {});
    let plan = plan_for(
        &database,
        &request_with_starter(character_id, "scene-and-starter", starter_id),
    );
    assert_eq!(plan.initial_timeline.entries.len(), 2);
    assert_eq!(plan.initial_timeline.entries[0].role, MessageRole::Scene);
    assert_eq!(
        plan.initial_timeline.entries[1].role,
        MessageRole::Assistant
    );
}

#[test]
fn a_starter_scene_replaces_the_requested_scene() {
    let database = database();
    let requested = text_scene(CharacterId::new(), 0, "Requested scene.");
    let starter_scene = text_scene(CharacterId::new(), 1, "Starter scene.");
    let requested_id = requested.id;
    let starter_scene_id = starter_scene.id;
    let mut starter = starter_with(CharacterId::new(), 0, "Greeting", Vec::new());
    starter.scene_id = Some(starter_scene_id);
    let starter_id = starter.id;
    let character_id = seed_character(
        &database,
        vec![requested, starter_scene],
        Vec::new(),
        vec![starter],
        |_| {},
    );
    let mut launch = request(character_id, "starter-scene-override");
    launch.scene = LaunchSelection::Explicit(requested_id);
    launch.starter = LaunchSelection::Explicit(starter_id);
    let plan = plan_for(&database, &launch);
    let details = direct_details(&plan);
    match &details.scene {
        SnapshotSelection::Explicit(scene) => assert_eq!(scene.source_id, starter_scene_id),
        other => panic!("expected the starter scene, got {other:?}"),
    }
}

#[test]
fn a_starter_without_a_scene_clears_the_requested_scene() {
    let database = database();
    let requested = text_scene(CharacterId::new(), 0, "Requested scene.");
    let requested_id = requested.id;
    let starter = starter_with(CharacterId::new(), 0, "Greeting", Vec::new());
    let starter_id = starter.id;
    let character_id = seed_character(
        &database,
        vec![requested],
        Vec::new(),
        vec![starter],
        |defaults| {
            defaults.default_scene_id = Some(requested_id);
        },
    );
    let mut launch = request(character_id, "starter-clears-scene");
    launch.scene = LaunchSelection::Explicit(requested_id);
    launch.starter = LaunchSelection::Explicit(starter_id);
    let plan = plan_for(&database, &launch);
    assert_eq!(direct_details(&plan).scene, SnapshotSelection::Disabled);
    assert!(plan.initial_timeline.entries.is_empty());
}

#[test]
fn scene_text_prefers_variant_then_base_then_direction() {
    let character_id = CharacterId::new();
    let mut scene = text_scene(character_id, 0, "  Base body.  ");
    let variant_id = SceneVariantId::new();
    let variant = SceneVariant {
        id: variant_id,
        scene_id: scene.id,
        ordinal: 0,
        content: SceneDocumentV1::new(vec![ScenePart::Text {
            text: " Variant body. ".into(),
        }])
        .expect("variant document"),
        direction: None,
        revision: Revision::INITIAL,
        created_at: TimestampMillis::new(1),
        updated_at: TimestampMillis::new(1),
    };
    scene.selected_variant_id = Some(variant_id);
    assert_eq!(
        policy::resolve_scene_text(&scene, std::slice::from_ref(&variant)),
        Some("Variant body.".to_owned())
    );

    let blank_variant = SceneVariant {
        content: SceneDocumentV1::new(vec![ScenePart::Text { text: "   ".into() }])
            .expect("variant document"),
        ..variant.clone()
    };
    assert_eq!(
        policy::resolve_scene_text(&scene, &[blank_variant]),
        Some("Base body.".to_owned())
    );

    assert_eq!(
        policy::resolve_scene_text(&scene, &[]),
        Some("Base body.".to_owned())
    );

    let mut blank_scene = text_scene(character_id, 0, "   ");
    blank_scene.direction = Some("  Keep it slow.  ".into());
    assert_eq!(
        policy::resolve_scene_text(&blank_scene, &[]),
        Some("Keep it slow.".to_owned())
    );

    let empty_scene = text_scene(character_id, 0, "  ");
    assert_eq!(policy::resolve_scene_text(&empty_scene, &[]), None);
}

#[test]
fn scene_message_keeps_inline_images_where_the_scene_places_them() {
    use lettuce_characters::{SceneAssetLink, SceneAssetSlot};
    use lettuce_conversations::{MediaAssetRole, MessagePart};
    let character_id = CharacterId::new();
    let mut scene = text_scene(character_id, 0, "unused");
    let link_id = lettuce_types::SceneAssetLinkId::new();
    let asset_id = lettuce_types::AssetId::new();
    scene.assets = vec![SceneAssetLink { id: link_id, asset_id, slot: SceneAssetSlot::Inline, ordinal: 0 }];
    scene.content = SceneDocumentV1::new(vec![
        ScenePart::InlineAsset { link_id },
        ScenePart::Text { text: " The ER is loud. ".into() },
        ScenePart::InlineAsset { link_id },
    ])
    .expect("scene document");
    let image = MessagePart::MediaAsset { asset_id, role: MediaAssetRole::Inline };
    assert_eq!(
        policy::resolve_scene_parts(&scene, &[]),
        Some(vec![image.clone(), MessagePart::Text { text: " The ER is loud. ".into() }, image.clone()])
    );
    assert_eq!(policy::resolve_group_scene_parts(&scene, &[]), policy::resolve_scene_parts(&scene, &[]));

    scene.content = SceneDocumentV1::new(vec![ScenePart::InlineAsset { link_id }]).expect("scene document");
    scene.direction = Some("Slow.".into());
    assert_eq!(policy::resolve_scene_parts(&scene, &[]), Some(vec![image]));

    let mut blank = text_scene(character_id, 0, "  ");
    blank.direction = Some(" Slow. ".into());
    assert_eq!(policy::resolve_scene_parts(&blank, &[]), Some(vec![MessagePart::Text { text: "Slow.".into() }]));
    assert_eq!(policy::resolve_group_scene_parts(&blank, &[]), None);
}

#[test]
fn a_blank_scene_is_selected_without_a_timeline_entry() {
    let database = database();
    let scene = text_scene(CharacterId::new(), 0, "   ");
    let scene_id = scene.id;
    let character_id = seed_character(&database, vec![scene], Vec::new(), Vec::new(), |defaults| {
        defaults.default_scene_id = Some(scene_id);
    });
    let plan = plan_for(&database, &request(character_id, "blank-scene"));
    let details = direct_details(&plan);
    match &details.scene {
        SnapshotSelection::Inherited(scene) => assert_eq!(scene.title, "Scene 1"),
        other => panic!("expected an inherited scene, got {other:?}"),
    }
    assert!(plan.initial_timeline.entries.is_empty());
}

#[test]
fn scene_titles_are_bounded_and_fall_back_to_the_ordinal() {
    assert_eq!(policy::scene_title(None, 0), "Scene 1");
    assert_eq!(policy::scene_title(Some("   "), 3), "Scene 4");
    assert_eq!(policy::scene_title(Some(" Harbour "), 0), "Harbour");
    let long = "x".repeat(400);
    assert!(policy::scene_title(Some(&long), 0).chars().count() < 256);
}

#[test]
fn starter_message_content_is_copied_verbatim() {
    let database = database();
    let starter = starter_with(
        CharacterId::new(),
        0,
        "Greeting",
        vec![message(StarterRole::Assistant, "  spaced out  ")],
    );
    let starter_id = starter.id;
    let character_id = seed_character(&database, Vec::new(), Vec::new(), vec![starter], |_| {});
    let plan = plan_for(
        &database,
        &request_with_starter(character_id, "verbatim-starter-message", starter_id),
    );
    assert_eq!(plan.initial_timeline.entries.len(), 1);
    assert_eq!(
        message_text(&plan.initial_timeline.entries[0].parts[0]),
        "  spaced out  "
    );
}

#[test]
fn a_blank_starter_message_is_preserved() {
    let database = database();
    let starter = starter_with(
        CharacterId::new(),
        0,
        "Greeting",
        vec![message(StarterRole::Assistant, "")],
    );
    let starter_id = starter.id;
    let character_id = seed_character(&database, Vec::new(), Vec::new(), vec![starter], |_| {});
    let plan = plan_for(
        &database,
        &request_with_starter(character_id, "blank-starter-message", starter_id),
    );
    assert_eq!(plan.initial_timeline.entries.len(), 1);
    assert_eq!(message_text(&plan.initial_timeline.entries[0].parts[0]), "");
}

#[test]
fn starter_lorebooks_distinguish_explicit_empty_inherit_and_disabled() {
    let database = database();
    let book = seed_lorebook(&database, "Atlas");
    let starter = starter_with(CharacterId::new(), 0, "Greeting", Vec::new());
    let starter_id = starter.id;
    let character_id = seed_character(&database, Vec::new(), Vec::new(), vec![starter], |_| {});
    let bound = CharacterLorebookBindingRepository::bind_character_lorebook(
        &database,
        character_id,
        Revision::INITIAL,
        LorebookBindingCreate {
            lorebook_id: book,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind");

    let inherit = plan_for(
        &database,
        &request_with_starter(character_id, "starter-books-inherit", starter_id),
    );
    assert!(matches!(
        direct_details(&inherit).lorebooks,
        SnapshotSelection::Inherited(_)
    ));
    assert_eq!(
        lorebook_names(&direct_details(&inherit).lorebooks),
        Some(vec!["Atlas".to_owned()])
    );

    let details = CharacterRepository::get(&database, character_id)
        .expect("character")
        .expect("character exists");
    let mut starter = details.starters[0].clone();
    starter.lorebooks = Selection::Explicit(Vec::new());
    let update = lettuce_characters::ConversationStarterDraftUpdate {
        name: starter.name.clone(),
        scene_id: starter.scene_id,
        prompt_id: starter.prompt_id,
        lorebooks: Selection::Explicit(Vec::new()),
    };
    lettuce_characters::StarterRepository::update_starter(
        &database,
        character_id,
        bound.owner_revision,
        starter_id,
        update,
        NOW,
    )
    .expect("explicit empty");
    let explicit_empty = plan_for(
        &database,
        &request_with_starter(character_id, "starter-books-empty", starter_id),
    );
    assert_eq!(
        direct_details(&explicit_empty).lorebooks,
        SnapshotSelection::Explicit(Vec::new())
    );

    let revision = CharacterRepository::get(&database, character_id)
        .expect("character")
        .expect("character exists")
        .character
        .revision;
    lettuce_characters::StarterRepository::update_starter(
        &database,
        character_id,
        revision,
        starter_id,
        lettuce_characters::ConversationStarterDraftUpdate {
            name: "Greeting".into(),
            scene_id: None,
            prompt_id: None,
            lorebooks: Selection::Disabled,
        },
        NOW,
    )
    .expect("disabled");
    let disabled = plan_for(
        &database,
        &request_with_starter(character_id, "starter-books-disabled", starter_id),
    );
    assert_eq!(
        direct_details(&disabled).lorebooks,
        SnapshotSelection::Disabled
    );
}

#[test]
fn inherited_lorebooks_keep_binding_order_and_deduplicate_persona_books() {
    let database = database();
    let shared = seed_lorebook(&database, "Shared");
    let character_book = seed_lorebook(&database, "Character");
    let persona_book = seed_lorebook(&database, "Persona");
    let character_id = plain_character(&database);
    let first = CharacterLorebookBindingRepository::bind_character_lorebook(
        &database,
        character_id,
        Revision::INITIAL,
        LorebookBindingCreate {
            lorebook_id: character_book,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind character book");
    CharacterLorebookBindingRepository::bind_character_lorebook(
        &database,
        character_id,
        first.owner_revision,
        LorebookBindingCreate {
            lorebook_id: shared,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind shared book");
    let persona_id = seed_persona(&database, "Traveller");
    let bound = PersonaLorebookBindingRepository::bind_persona_lorebook(
        &database,
        persona_id,
        Revision::INITIAL,
        LorebookBindingCreate {
            lorebook_id: shared,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind persona shared");
    PersonaLorebookBindingRepository::bind_persona_lorebook(
        &database,
        persona_id,
        bound.owner_revision,
        LorebookBindingCreate {
            lorebook_id: persona_book,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind persona book");

    let mut launch = request(character_id, "inherited-books");
    launch.persona = LaunchSelection::Explicit(persona_id);
    let plan = plan_for(&database, &launch);
    let details = direct_details(&plan);
    assert_eq!(
        lorebook_names(&details.lorebooks),
        Some(vec![
            "Character".to_owned(),
            "Shared".to_owned(),
            "Persona".to_owned(),
        ])
    );
    match &details.persona {
        SnapshotSelection::Explicit(persona) => assert_eq!(
            lorebook_names(&persona.lorebooks),
            Some(vec!["Shared".to_owned(), "Persona".to_owned()])
        ),
        other => panic!("expected an explicit persona, got {other:?}"),
    }
    let sources: Vec<SnapshotSource> = ConversationLaunchPlanner::new(&database)
        .prepare_direct(&launch)
        .expect("prepare")
        .into_parts()
        .1
        .iter()
        .map(|draft| draft.source)
        .collect();
    assert_eq!(
        sources
            .iter()
            .filter(|source| matches!(source, SnapshotSource::Lorebook(_)))
            .count(),
        3
    );
}

#[test]
fn persona_resolution_covers_explicit_inherited_and_disabled() {
    let database = database();
    let character_id = plain_character(&database);
    let persona_id = seed_persona(&database, "Traveller");

    let mut explicit = request(character_id, "persona-explicit");
    explicit.persona = LaunchSelection::Explicit(persona_id);
    assert!(matches!(
        direct_details(&plan_for(&database, &explicit)).persona,
        SnapshotSelection::Explicit(_)
    ));

    let inherit = request(character_id, "persona-inherit-none");
    assert_eq!(
        direct_details(&plan_for(&database, &inherit)).persona,
        SnapshotSelection::Disabled
    );

    let default_revision = PersonaRepository::get_default_snapshot(&database)
        .expect("default snapshot")
        .state
        .revision;
    PersonaRepository::set_default(&database, persona_id, default_revision, NOW)
        .expect("set default");
    let inherited = request(character_id, "persona-inherited");
    assert!(matches!(
        direct_details(&plan_for(&database, &inherited)).persona,
        SnapshotSelection::Inherited(_)
    ));

    let mut disabled = request(character_id, "persona-disabled");
    disabled.persona = LaunchSelection::Disabled;
    assert_eq!(
        direct_details(&plan_for(&database, &disabled)).persona,
        SnapshotSelection::Disabled
    );

    let mut missing = request(character_id, "persona-missing");
    let persona_id = PersonaId::new();
    missing.persona = LaunchSelection::Explicit(persona_id);
    assert_eq!(
        ConversationLaunchPlanner::new(&database)
            .prepare_direct(&missing)
            .expect_err("missing persona"),
        ConversationLaunchError::PersonaNotFound { persona_id }
    );
}

#[test]
fn prompt_precedence_prefers_the_starter_and_rejects_a_wrong_purpose() {
    let database = database();
    let character_prompt = seed_prompt(&database, "Character prompt", PromptPurpose::DirectChat);
    let starter_prompt = seed_prompt(&database, "Starter prompt", PromptPurpose::DirectChat);
    let mut starter = starter_with(CharacterId::new(), 0, "Greeting", Vec::new());
    starter.prompt_id = Some(starter_prompt);
    let starter_id = starter.id;
    let character_id = seed_character(
        &database,
        Vec::new(),
        Vec::new(),
        vec![starter],
        |defaults| {
            defaults.direct_prompt_id = Some(character_prompt);
        },
    );

    let inherited = plan_for(&database, &request(character_id, "prompt-inherited"));
    match &direct_details(&inherited).prompt {
        SnapshotSelection::Inherited(prompt) => assert_eq!(prompt.source_id, character_prompt),
        other => panic!("expected an inherited prompt, got {other:?}"),
    }

    let mut explicit = request(character_id, "prompt-explicit");
    explicit.starter = LaunchSelection::Explicit(starter_id);
    match &direct_details(&plan_for(&database, &explicit)).prompt {
        SnapshotSelection::Explicit(prompt) => assert_eq!(prompt.source_id, starter_prompt),
        other => panic!("expected an explicit prompt, got {other:?}"),
    }

    let group_starter_prompt = seed_prompt(
        &database,
        "Group starter prompt",
        PromptPurpose::GroupChatRoleplay,
    );
    set_starter_prompt(
        &database,
        character_id,
        starter_id,
        Some(group_starter_prompt),
    );
    let group_starter = request_with_starter(character_id, "prompt-group-starter", starter_id);
    match &direct_details(&plan_for(&database, &group_starter)).prompt {
        SnapshotSelection::Explicit(prompt) => {
            assert_eq!(prompt.source_id, group_starter_prompt);
        }
        other => panic!("expected the starter's group prompt, got {other:?}"),
    }
    let companion_starter_prompt = seed_prompt(
        &database,
        "Companion starter prompt",
        PromptPurpose::CompanionChat,
    );
    set_starter_prompt(
        &database,
        character_id,
        starter_id,
        Some(companion_starter_prompt),
    );
    assert_eq!(
        ConversationLaunchPlanner::new(&database)
            .prepare_direct(&request_with_starter(
                character_id,
                "prompt-companion-starter",
                starter_id,
            ))
            .expect_err("a companion-chat starter prompt"),
        ConversationLaunchError::PromptWrongPurpose {
            prompt_id: companion_starter_prompt
        }
    );

    let wrong = seed_prompt(&database, "Group prompt", PromptPurpose::GroupChatRoleplay);
    let wrong_character =
        seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
            defaults.direct_prompt_id = Some(wrong);
        });
    assert_eq!(
        ConversationLaunchPlanner::new(&database)
            .prepare_direct(&request(wrong_character, "prompt-wrong-purpose"))
            .expect_err("wrong purpose"),
        ConversationLaunchError::PromptWrongPurpose { prompt_id: wrong }
    );
}

#[test]
fn companion_prompt_prefers_authored_config_and_falls_back_to_built_in() {
    let database = database_with_builtins();
    let built_in = BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(NOW)
        .expect("prompt ids")
        .get(BuiltInPromptId::Companion);
    let authored = seed_prompt(
        &database,
        "Companion override",
        PromptPurpose::CompanionChat,
    );
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        let mut config = lettuce_companions::CompanionSoulConfig::default();
        config.prompting.prompt_template_id = Some(authored);
        defaults.companion_soul = Some(config);
    });
    match &direct_details(&plan_for(
        &database,
        &request(character_id, "companion-authored-prompt"),
    ))
    .prompt
    {
        SnapshotSelection::Inherited(prompt) => assert_eq!(prompt.source_id, authored),
        other => panic!("expected inherited companion prompt, got {other:?}"),
    }

    PromptRepository::archive(&database, authored, Revision::INITIAL, NOW)
        .expect("archive companion prompt");
    match &direct_details(&plan_for(
        &database,
        &request(character_id, "companion-archived-prompt"),
    ))
    .prompt
    {
        SnapshotSelection::Inherited(prompt) => assert_eq!(prompt.source_id, built_in),
        other => panic!("expected built-in companion prompt, got {other:?}"),
    }
}

#[test]
fn a_companion_launch_ignores_the_starter_prompt_for_its_companion_chain() {
    let database = database_with_builtins();
    let built_in = BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(NOW)
        .expect("prompt ids")
        .get(BuiltInPromptId::Companion);
    let authored = seed_prompt(
        &database,
        "Companion template",
        PromptPurpose::CompanionChat,
    );
    let direct_prompt = seed_prompt(&database, "Starter prompt", PromptPurpose::DirectChat);
    let companion_prompt =
        seed_prompt(&database, "Starter companion", PromptPurpose::CompanionChat);
    let starters = || {
        [direct_prompt, companion_prompt]
            .into_iter()
            .zip(0..)
            .map(|(prompt_id, ordinal)| {
                let mut starter = starter_with(CharacterId::new(), ordinal, "Hello", Vec::new());
                starter.prompt_id = Some(prompt_id);
                starter
            })
            .collect::<Vec<_>>()
    };
    let configured_starters = starters();
    let unconfigured_starters = starters();
    let configured = seed_character(
        &database,
        Vec::new(),
        Vec::new(),
        configured_starters.clone(),
        |defaults| {
            defaults.interaction_mode = InteractionMode::Companion;
            let mut config = lettuce_companions::CompanionSoulConfig::default();
            config.prompting.prompt_template_id = Some(authored);
            defaults.companion_soul = Some(config);
        },
    );
    let unconfigured = seed_character(
        &database,
        Vec::new(),
        Vec::new(),
        unconfigured_starters.clone(),
        |defaults| defaults.interaction_mode = InteractionMode::Companion,
    );

    for (character_id, starters, expected) in [
        (configured, configured_starters, authored),
        (unconfigured, unconfigured_starters, built_in),
    ] {
        for starter in starters {
            let launch = request_with_starter(
                character_id,
                &format!("companion-starter-{}", starter.id),
                starter.id,
            );
            match &direct_details(&plan_for(&database, &launch)).prompt {
                SnapshotSelection::Inherited(prompt) => assert_eq!(prompt.source_id, expected),
                other => panic!("expected the companion chain prompt, got {other:?}"),
            }
        }
    }
}

#[test]
fn the_companion_chain_prefers_the_template_then_the_app_default_then_the_bundled_prompt() {
    let without_built_ins = database();
    let database = database_with_builtins();
    let built_in = BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(NOW)
        .expect("prompt ids")
        .get(BuiltInPromptId::Companion);
    let template = seed_prompt(
        &database,
        "Companion template",
        PromptPurpose::CompanionChat,
    );
    let app_default = seed_prompt(&database, "App companion", PromptPurpose::CompanionChat);
    let direct = seed_prompt(&database, "Direct prompt", PromptPurpose::DirectChat);
    let missing = lettuce_types::PromptDocumentId::new();
    let config = |template| {
        let mut config = lettuce_companions::CompanionSoulConfig::default();
        config.prompting.prompt_template_id = template;
        config
    };
    let resolve = |template, app_default| {
        policy::companion_prompt(&database, Some(&config(template)), app_default)
            .expect("companion chain")
            .map(|document| document.id)
    };
    assert_eq!(resolve(Some(template), Some(app_default)), Some(template));
    assert_eq!(resolve(None, Some(app_default)), Some(app_default));
    assert_eq!(resolve(Some(missing), Some(app_default)), Some(app_default));
    assert_eq!(resolve(Some(direct), Some(app_default)), Some(app_default));
    assert_eq!(resolve(None, Some(direct)), Some(built_in));
    assert_eq!(resolve(None, Some(missing)), Some(built_in));
    assert_eq!(resolve(None, None), Some(built_in));
    PromptRepository::archive(&database, template, Revision::INITIAL, NOW)
        .expect("archive template");
    PromptRepository::archive(&database, app_default, Revision::INITIAL, NOW)
        .expect("archive app default");
    assert_eq!(resolve(Some(template), Some(app_default)), Some(built_in));
    assert_eq!(
        policy::companion_prompt(&database, None, None)
            .expect("companion chain")
            .map(|document| document.id),
        Some(built_in)
    );
    assert_eq!(
        policy::companion_prompt(&without_built_ins, None, None).expect("companion chain"),
        None
    );
}

#[test]
fn the_direct_chain_ends_in_the_app_default_then_the_bundled_prompt() {
    let without_built_ins = database();
    let database = database_with_builtins();
    let built_in = BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(NOW)
        .expect("prompt ids")
        .get(BuiltInPromptId::AppDefault);
    let app_default = seed_prompt(&database, "App default", PromptPurpose::DirectChat);
    let companion = seed_prompt(&database, "Companion prompt", PromptPurpose::CompanionChat);
    let resolve = |app_default| {
        policy::direct_app_default_prompt(&database, app_default)
            .expect("direct chain")
            .map(|document| document.id)
    };
    assert_eq!(resolve(Some(app_default)), Some(app_default));
    assert_eq!(resolve(Some(companion)), Some(built_in));
    assert_eq!(
        resolve(Some(lettuce_types::PromptDocumentId::new())),
        Some(built_in)
    );
    assert_eq!(resolve(None), Some(built_in));
    let group = seed_prompt(&database, "Group prompt", PromptPurpose::GroupChatRoleplay);
    let summarizer = seed_prompt(
        &database,
        "Summarizer",
        PromptPurpose::DynamicMemorySummarizer,
    );
    let chain = |selected, character| {
        policy::direct_prompt(&database, selected, None, character, None)
            .expect("direct chain")
            .map(|document| document.id)
    };
    assert_eq!(
        chain(
            Some(lettuce_types::PromptDocumentId::new()),
            Some(app_default)
        ),
        Some(app_default),
        "a missing selection falls through to the character's prompt"
    );
    assert_eq!(chain(Some(companion), Some(app_default)), Some(companion));
    assert_eq!(chain(Some(group), Some(app_default)), Some(group));
    assert_eq!(
        chain(Some(summarizer), Some(app_default)),
        Some(app_default)
    );
    assert_eq!(chain(None, Some(companion)), Some(built_in));
    let with_starter = |selected, starter| {
        policy::direct_prompt(&database, selected, starter, Some(app_default), None)
            .expect("direct chain")
            .map(|document| document.id)
    };
    assert_eq!(
        with_starter(Some(lettuce_types::PromptDocumentId::new()), Some(group)),
        Some(group),
        "an unusable override falls through to the starter's prompt"
    );
    assert_eq!(
        with_starter(Some(companion), Some(group)),
        Some(companion),
        "the chat's override wins over the starter's prompt"
    );
    assert_eq!(
        with_starter(None, Some(companion)),
        Some(app_default),
        "a companion-chat starter prompt falls through like legacy's starter picker"
    );
    assert_eq!(with_starter(None, Some(summarizer)), Some(app_default));
    PromptRepository::archive(&database, app_default, Revision::INITIAL, NOW)
        .expect("archive app default");
    assert_eq!(resolve(Some(app_default)), Some(built_in));
    assert_eq!(
        policy::direct_app_default_prompt(&without_built_ins, None).expect("direct chain"),
        None
    );

    let character_prompt = seed_prompt(&database, "Character prompt", PromptPurpose::DirectChat);
    let plain = plain_character(&database);
    match &direct_details(&plan_for(&database, &request(plain, "direct-bundled"))).prompt {
        SnapshotSelection::Inherited(prompt) => assert_eq!(prompt.source_id, built_in),
        other => panic!("expected the bundled app default prompt, got {other:?}"),
    }
    let archived = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.direct_prompt_id = Some(character_prompt);
    });
    PromptRepository::archive(&database, character_prompt, Revision::INITIAL, NOW)
        .expect("archive character prompt");
    match &direct_details(&plan_for(&database, &request(archived, "direct-archived"))).prompt {
        SnapshotSelection::Inherited(prompt) => assert_eq!(prompt.source_id, built_in),
        other => panic!("expected the bundled app default prompt, got {other:?}"),
    }
}

#[test]
fn model_prefers_the_character_default_over_the_application_default() {
    let database = database();
    let application = seed_model(&database, ProviderProtocol::OpenAiCompatible, "openrouter");
    let character_model = seed_model(&database, ProviderProtocol::Gemini, "gemini");
    set_application_default_model(&database, application);
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.model_profile_id = Some(character_model);
    });
    match &direct_details(&plan_for(
        &database,
        &request(character_id, "model-character"),
    ))
    .model
    {
        SnapshotSelection::Inherited(model) => {
            assert_eq!(model.source_id, character_model);
            assert_eq!(model.provider_protocol, ProviderProtocol::Gemini);
            assert_eq!(model.context_length, Some(8192));
            assert_eq!(model.max_output_tokens, Some(1024));
        }
        other => panic!("expected an inherited model, got {other:?}"),
    }

    let plain = plain_character(&database);
    match &direct_details(&plan_for(&database, &request(plain, "model-application"))).model {
        SnapshotSelection::Inherited(model) => assert_eq!(model.source_id, application),
        other => panic!("expected the application default model, got {other:?}"),
    }
}

#[test]
fn a_launch_without_any_model_default_is_disabled() {
    let database = database();
    let character_id = plain_character(&database);
    let plan = plan_for(&database, &request(character_id, "model-disabled"));
    assert_eq!(direct_details(&plan).model, SnapshotSelection::Disabled);
    let participant = plan
        .participants
        .iter()
        .find(|participant| participant.role == ParticipantRole::Character)
        .expect("character participant");
    assert_eq!(participant.model_selection, SnapshotSelection::Disabled);
}

#[test]
fn an_unmapped_provider_protocol_becomes_other() {
    let database = database();
    let model = seed_model(
        &database,
        ProviderProtocol::StableDiffusion,
        "mystery-vendor",
    );
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.model_profile_id = Some(model);
    });
    match &direct_details(&plan_for(
        &database,
        &request(character_id, "provider-other"),
    ))
    .model
    {
        SnapshotSelection::Inherited(model) => {
            assert_eq!(model.provider_protocol, ProviderProtocol::StableDiffusion);
        }
        other => panic!("expected an inherited model, got {other:?}"),
    }
}

#[test]
fn memory_is_inherited_from_the_character_policy() {
    let database = database();
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.memory_policy = MemoryPolicy::Dynamic;
    });
    match &direct_details(&plan_for(&database, &request(character_id, "memory"))).memory {
        SnapshotSelection::Inherited(memory) => {
            assert_eq!(memory.mode, MemoryModeSnapshot::Dynamic);
            assert!(memory.selected_revision_ids.is_empty());
            assert!(memory.policy_ref.is_none());
            let policy = memory.dynamic_policy.as_ref().expect("dynamic policy");
            assert_eq!(policy.max_entries, 200);
            assert_eq!(policy.retrieval_limit, 5);
        }
        other => panic!("expected inherited memory, got {other:?}"),
    }
}

#[test]
fn a_foreign_scene_or_starter_is_rejected() {
    let database = database();
    let foreign_scene = text_scene(CharacterId::new(), 0, "Elsewhere.");
    let foreign_scene_id = foreign_scene.id;
    let foreign_starter = starter_with(CharacterId::new(), 0, "Elsewhere", Vec::new());
    let foreign_starter_id = foreign_starter.id;
    seed_character(
        &database,
        vec![foreign_scene],
        Vec::new(),
        vec![foreign_starter],
        |_| {},
    );
    let character_id = plain_character(&database);

    let mut scene_request = request(character_id, "foreign-scene");
    scene_request.scene = LaunchSelection::Explicit(foreign_scene_id);
    assert_eq!(
        ConversationLaunchPlanner::new(&database)
            .prepare_direct(&scene_request)
            .expect_err("foreign scene"),
        ConversationLaunchError::SceneNotOwned {
            scene_id: foreign_scene_id,
            character_id,
        }
    );

    let mut starter_request = request(character_id, "foreign-starter");
    starter_request.starter = LaunchSelection::Explicit(foreign_starter_id);
    assert_eq!(
        ConversationLaunchPlanner::new(&database)
            .prepare_direct(&starter_request)
            .expect_err("foreign starter"),
        ConversationLaunchError::StarterNotOwned {
            starter_id: foreign_starter_id,
            character_id,
        }
    );
}

#[test]
fn two_planner_runs_on_identical_state_are_byte_identical() {
    let database = database();
    let scene = text_scene(CharacterId::new(), 0, "A quiet harbour.");
    let scene_id = scene.id;
    let character_id = seed_character(&database, vec![scene], Vec::new(), Vec::new(), |defaults| {
        defaults.default_scene_id = Some(scene_id);
    });
    let launch = request(character_id, "determinism");
    let first = plan_for(&database, &launch);
    let second = plan_for(&database, &launch);
    assert_eq!(first, second);
}

#[test]
fn an_identical_retry_replays_a_single_conversation() {
    let database = database();
    let character_id = plain_character(&database);
    let launch = request(character_id, "idempotent");
    let planner = ConversationLaunchPlanner::new(&database);
    let first = planner.launch_direct(&launch, NOW).expect("first launch");
    let second = planner
        .launch_direct(&launch, TimestampMillis::new(2_000))
        .expect("replayed launch");
    assert_eq!(first.value.conversation.id, second.value.conversation.id);
    assert_eq!(first.operation.id, second.operation.id);
    assert_eq!(
        ConversationReader::page(
            &database,
            &lettuce_conversations::ConversationQuery::default()
        )
        .expect("page")
        .items
        .len(),
        1
    );
}

#[test]
fn companion_launch_numbers_episodes_per_persona_without_linking_or_ending_earlier_chats() {
    let database = database_with_builtins();
    let first_persona = seed_persona(&database, "Mira");
    let second_persona = seed_persona(&database, "Noor");
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let planner = ConversationLaunchPlanner::new(&database);

    let mut first_request = request(character_id, "continuity-first");
    first_request.persona = LaunchSelection::Explicit(first_persona);
    let first = planner
        .launch_direct(&first_request, NOW)
        .expect("first episode");
    let first_episode = database
        .get_continuity_episode(first.value.conversation.id)
        .expect("load first episode")
        .expect("first episode exists");
    assert_eq!(first_episode.episode_index, 1);
    assert_eq!(first_episode.previous_conversation_id, None);
    assert_eq!(first_episode.ended_at, None);

    let mut second_request = request(character_id, "continuity-second");
    second_request.persona = LaunchSelection::Explicit(first_persona);
    let second_at = TimestampMillis::new(NOW.get() + 100);
    let second = planner
        .launch_direct(&second_request, second_at)
        .expect("second episode");
    let second_episode = database
        .get_continuity_episode(second.value.conversation.id)
        .expect("load second episode")
        .expect("second episode exists");
    assert_eq!(second_episode.episode_index, 2);
    assert_eq!(second_episode.previous_conversation_id, None);
    assert_eq!(
        database
            .get_continuity_episode(first.value.conversation.id)
            .expect("reload first episode")
            .expect("first episode remains")
            .ended_at,
        None
    );

    planner
        .launch_direct(&second_request, TimestampMillis::new(NOW.get() + 200))
        .expect("replay second episode");
    assert_eq!(
        database
            .get_continuity_episode(second.value.conversation.id)
            .expect("reload second episode")
            .expect("second episode remains")
            .ended_at,
        None
    );

    let mut isolated_request = request(character_id, "continuity-isolated-persona");
    isolated_request.persona = LaunchSelection::Explicit(second_persona);
    let isolated = planner
        .launch_direct(&isolated_request, TimestampMillis::new(NOW.get() + 300))
        .expect("isolated persona episode");
    let isolated_episode = database
        .get_continuity_episode(isolated.value.conversation.id)
        .expect("load isolated episode")
        .expect("isolated episode exists");
    assert_eq!(isolated_episode.episode_index, 1);
    assert_eq!(isolated_episode.previous_conversation_id, None);
}

#[test]
fn lorebook_entry_admission_binds_one_restart_safe_creation_job() {
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "lorebook-entry");
    let mut stored_profile = ModelProfileRepository::get(&database, model_id)
        .expect("profile")
        .expect("profile exists");
    stored_profile.config.chat_parameters.temperature = None;
    let account = ProviderAccountRepository::get(&database, stored_profile.provider_account_id)
        .expect("account")
        .expect("account exists");
    let profile = ResolvedInferenceProfile {
        chat_profile: lettuce_models::resolve_chat_profile(
            &lettuce_models::ExpectedModelIdentity {
                model_profile_id: stored_profile.id,
                model_revision: stored_profile.revision,
                provider_account_id: account.id,
                provider_account_revision: account.revision,
                external_model_id: stored_profile.external_model_id.clone(),
                display_name: stored_profile.display_name.clone(),
                provider_protocol: account.protocol,
                model_kind: stored_profile.kind,
            },
            &stored_profile,
            &account,
            &lettuce_models::ChatParameterResolutionInput::default(),
            &lettuce_models::ChatRequirements::default(),
        )
        .expect("resolve profile"),
        tool_policy: ToolPolicy::Required,
        output_policy: OutputPolicy::Plain,
        safety_policy: SafetyContext::Standard,
        correlation_id: None,
    };
    let character_id = plain_character(&database);
    let conversation = ConversationLaunchPlanner::new(&database)
        .launch_direct(
            &request(character_id, "lorebook-entry-admission-launch"),
            NOW,
        )
        .expect("launch")
        .value
        .conversation;
    let lorebook_id = seed_lorebook(&database, "Harbour Canon");
    let prompt_id = BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(TimestampMillis::new(NOW.get() + 1))
        .expect("prompt ids")
        .get(BuiltInPromptId::LorebookEntryWriter);
    let prompt = PromptRepository::get(&database, prompt_id)
        .expect("prompt")
        .expect("prompt exists");
    let request_id = RequestId::new();
    let selected_message_id = MessageId::new();
    let values = lettuce_creation::LorebookEntryPromptValues {
        lorebook_name: "Harbour Canon".into(),
        character_name: "Ada".into(),
        session_title: "Session".into(),
        existing_entries: "(none)".into(),
        direction_prompt: "(none)".into(),
        selected_messages: "1. user: We met by the harbour.".into(),
        memory_summary: "(none)".into(),
        selected_memories: "(none)".into(),
        none_marker: "(none)".into(),
    };
    let make_request = || crate::LorebookEntryAdmissionRequest {
        request_id,
        conversation_id: conversation.id,
        lorebook_id,
        character_id,
        persona_id: None,
        selected_message_ids: vec![selected_message_id],
        selected_memory_ids: Vec::new(),
        source: lettuce_creation::LorebookEntrySource::Messages,
        include_memory_summary: true,
        time_awareness_enabled: false,
        force: false,
        profile: profile.clone(),
        prompt: &prompt,
        prompt_values: values.clone(),
        fallback_format: lettuce_creation::LorebookEntryFallbackFormat::Json,
        now: TimestampMillis::new(NOW.get() + 2),
    };
    let coordinator = crate::LorebookEntryAdmissionCoordinator::new(&database, &database);
    let mut invalid = make_request();
    invalid.request_id = RequestId::new();
    invalid.source = lettuce_creation::LorebookEntrySource::Memory;
    invalid.selected_message_ids.clear();
    invalid.prompt_values.memory_summary = "(none)".into();
    assert!(matches!(
        coordinator.admit(invalid),
        Err(crate::LorebookEntryAdmissionError::Run(
            lettuce_creation::LorebookEntryRunRepositoryError::Invalid { .. }
        ))
    ));
    let admitted = coordinator.admit(make_request()).expect("admit run");
    assert!(admitted.created);
    assert_eq!(admitted.job.kind, JobKind::CreationRun);
    assert_eq!(admitted.run.job_id, admitted.job.id);
    assert_eq!(admitted.run.prompt_id, prompt.id);
    assert_eq!(admitted.run.profile, profile);
    let replay = coordinator.admit(make_request()).expect("replay run");
    assert!(!replay.created);
    assert_eq!(replay.run, admitted.run);
    assert_eq!(replay.job, admitted.job);

    let mut changed = make_request();
    changed.force = true;
    assert!(matches!(
        coordinator.admit(changed),
        Err(crate::LorebookEntryAdmissionError::Run(
            lettuce_creation::LorebookEntryRunRepositoryError::Conflict
        ))
    ));
}

#[tokio::test]
async fn lorebook_keyword_admission_freezes_legacy_inputs_and_replays() {
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "lorebook-keyword");
    let mut stored_profile = ModelProfileRepository::get(&database, model_id)
        .expect("profile")
        .expect("profile exists");
    stored_profile.config.chat_parameters.temperature = None;
    stored_profile.config.chat_parameters.reasoning_mode =
        Some(lettuce_models::ReasoningMode::Disabled);
    let account = ProviderAccountRepository::get(&database, stored_profile.provider_account_id)
        .expect("account")
        .expect("account exists");
    let profile = ResolvedInferenceProfile {
        chat_profile: lettuce_models::resolve_chat_profile(
            &lettuce_models::ExpectedModelIdentity {
                model_profile_id: stored_profile.id,
                model_revision: stored_profile.revision,
                provider_account_id: account.id,
                provider_account_revision: account.revision,
                external_model_id: stored_profile.external_model_id.clone(),
                display_name: stored_profile.display_name.clone(),
                provider_protocol: account.protocol,
                model_kind: stored_profile.kind,
            },
            &stored_profile,
            &account,
            &lettuce_models::ChatParameterResolutionInput::default(),
            &lettuce_models::ChatRequirements::default(),
        )
        .expect("resolve profile"),
        tool_policy: ToolPolicy::Required,
        output_policy: OutputPolicy::Plain,
        safety_policy: SafetyContext::Standard,
        correlation_id: None,
    };
    let prompt_id = BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(TimestampMillis::new(NOW.get() + 1))
        .expect("prompt ids")
        .get(BuiltInPromptId::LorebookKeywordGenerator);
    let mut prompt = PromptRepository::get(&database, prompt_id)
        .expect("prompt")
        .expect("prompt exists");
    for value in [false, true] {
        prompt.entries.push(lettuce_context::PromptEntry {
            name: format!("reasoning-{value}"),
            content: format!("KEYWORD_REASONING_{value}"),
            conditions: Some(lettuce_context::PromptEntryCondition::ReasoningEnabled { value }),
            ..Default::default()
        });
    }
    let request_id = RequestId::new();
    let make_request = || crate::LorebookKeywordRequest {
        request_id,
        title: Some("   ".into()),
        content: "  Ada keeps the brass harbour key.  ".into(),
        direction_prompt: None,
        existing_keywords: vec!["  harbour  ".into(), "".into(), " key ".into()],
        profile: profile.clone(),
        prompt: &prompt,
        fallback_format: lettuce_creation::LorebookEntryFallbackFormat::Json,
        now: TimestampMillis::new(NOW.get() + 2),
    };
    let coordinator = crate::LorebookKeywordCoordinator::new(&database, &database);
    let mut invalid = make_request();
    invalid.request_id = RequestId::new();
    invalid.content = "  ".into();
    assert!(matches!(
        coordinator.prepare_and_admit(invalid),
        Err(crate::LorebookKeywordAdmissionError::InvalidInput { .. })
    ));

    let admitted = coordinator
        .prepare_and_admit(make_request())
        .expect("admit keyword run");
    assert!(admitted.created);
    assert_eq!(admitted.job.kind, JobKind::CreationRun);
    assert_eq!(admitted.run.job_id, admitted.job.id);
    assert_eq!(admitted.run.prompt_id, prompt.id);
    assert_eq!(admitted.run.prompt_values.entry_title, "(untitled)");
    assert_eq!(
        admitted.run.prompt_values.entry_content,
        "Ada keeps the brass harbour key."
    );
    assert_eq!(admitted.run.prompt_values.existing_keywords, "harbour, key");
    assert_eq!(admitted.run.prompt_values.direction_prompt, "(none)");

    let replay = coordinator
        .prepare_and_admit(make_request())
        .expect("replay keyword run");
    assert!(!replay.created);
    assert_eq!(replay.run, admitted.run);
    assert_eq!(replay.job, admitted.job);

    let mut changed = make_request();
    changed.content = "Changed content".into();
    assert!(matches!(
        coordinator.prepare_and_admit(changed),
        Err(crate::LorebookKeywordAdmissionError::Run(
            lettuce_creation::LorebookKeywordRunRepositoryError::Conflict
        ))
    ));

    let dispatcher = crate::LorebookKeywordDispatchCoordinator::new(&database, &database);
    let native_work = dispatcher
        .claim(
            request_id,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 3),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .expect("claim keyword run")
        .expect("keyword work");
    let handle = native_work.handle.clone();
    let native_inference = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([InferenceOutcome {
            provider_response_id: None,
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts: Vec::new(),
                tool_calls: vec![ProposedToolCall {
                    provider_call_id: Some("keyword-native".into()),
                    name: "write_lorebook_keywords".into(),
                    arguments: serde_json::json!({
                        "keywords": [" Harbour ", "harbour", "Brass Key"]
                    }),
                    raw_arguments: None,
                    provider_replay: None,
                }],
                provider_replay: None,
                media: Vec::new(),
            }],
            usage: Some(InferenceUsage {
                image_tokens: None,
                audio_tokens: None,
                total_tokens: None,
                provider_reported_cost: None,
                cache_write_tokens: None,
                web_search_requests: None,
                cached_input_tokens: None,
                reasoning_tokens: None,
                input_tokens: 20,
                output_tokens: 5,
            }),
            finish_reason: lettuce_conversations::FinishReason::Stop,
            provider_finish_reason: Some("tool_calls".into()),
            provider_request_id: Some("keyword-native-request".into()),
            warning_codes: Vec::new(),
        }])),
        requests: Mutex::new(Vec::new()),
    };
    let executor = crate::LorebookKeywordExecutionCoordinator::new(&database, &native_inference);
    let result = executor
        .run(
            request_id,
            &prompt,
            &handle,
            None,
            TimestampMillis::new(NOW.get() + 4),
        )
        .await
        .expect("execute native keywords");
    assert_eq!(result.result.keywords, ["Harbour", "Brass Key"]);
    assert_eq!(result.attempts, 1);
    assert!(!result.replayed);
    let replayed = executor
        .run(
            request_id,
            &prompt,
            &handle,
            None,
            TimestampMillis::new(NOW.get() + 5),
        )
        .await
        .expect("replay native keywords");
    assert!(replayed.replayed);
    {
        let requests = native_inference.requests.lock().expect("keyword requests");
        assert_eq!(requests.len(), 1);
        let text = requests[0]
            .context
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match part {
                ProviderContextPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("KEYWORD_REASONING_false"));
        assert!(!text.contains("KEYWORD_REASONING_true"));
        assert!(requests[0].tools.is_some());
        assert!(
            requests[0]
                .context
                .messages
                .last()
                .is_some_and(|message| matches!(
                    message.parts.as_slice(),
                    [ProviderContextPart::Text { text }]
                        if text == "Analyze the lorebook entry content and return exactly one result now. You MUST call write_lorebook_keywords with a concise, deduplicated keyword list."
                ))
        );
    }
    assert!(matches!(
        dispatcher
            .settle(
                native_work,
                Ok(result),
                CancellationReason::User,
                TimestampMillis::new(NOW.get() + 6),
            )
            .expect("settle keywords"),
        crate::LorebookKeywordSettledWork::Succeeded { .. }
    ));

    let fallback_request_id = RequestId::new();
    let mut fallback_request = make_request();
    fallback_request.request_id = fallback_request_id;
    let fallback_admitted = coordinator
        .prepare_and_admit(fallback_request)
        .expect("admit fallback keywords");
    let fallback_work = dispatcher
        .claim(
            fallback_request_id,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 7),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .expect("claim fallback keywords")
        .expect("fallback keyword work");
    let fallback_inference = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([
            InferenceOutcome {
                provider_response_id: Some("gen-keyword-primary".into()),
                candidates: vec![InferenceCandidate {
                    ordinal: 0,
                    parts: vec![MessagePart::Text {
                        text: "none".into(),
                    }],
                    tool_calls: Vec::new(),
                    provider_replay: None,
                    media: Vec::new(),
                }],
                usage: None,
                finish_reason: lettuce_conversations::FinishReason::Stop,
                provider_finish_reason: Some("stop".into()),
                provider_request_id: Some("keyword-primary-empty".into()),
                warning_codes: Vec::new(),
            },
            InferenceOutcome {
                provider_response_id: Some("gen-keyword-fallback".into()),
                candidates: vec![InferenceCandidate {
                    ordinal: 0,
                    parts: vec![MessagePart::Text {
                        text: serde_json::json!({"result": {
                            "name": "write_lorebook_keywords",
                            "arguments": {"keywords": ["Ada", "ada", "Harbour Key"]}
                        }})
                        .to_string(),
                    }],
                    tool_calls: Vec::new(),
                    provider_replay: None,
                    media: Vec::new(),
                }],
                usage: Some(InferenceUsage {
                    image_tokens: None,
                    audio_tokens: None,
                    total_tokens: None,
                    provider_reported_cost: None,
                    cache_write_tokens: None,
                    web_search_requests: None,
                    cached_input_tokens: None,
                    reasoning_tokens: None,
                    input_tokens: 22,
                    output_tokens: 6,
                }),
                finish_reason: lettuce_conversations::FinishReason::Stop,
                provider_finish_reason: Some("stop".into()),
                provider_request_id: Some("keyword-fallback".into()),
                warning_codes: Vec::new(),
            },
        ])),
        requests: Mutex::new(Vec::new()),
    };
    let fallback = crate::LorebookKeywordExecutionCoordinator::new(&database, &fallback_inference)
        .run(
            fallback_request_id,
            &prompt,
            &fallback_work.handle,
            None,
            TimestampMillis::new(NOW.get() + 8),
        )
        .await
        .expect("execute fallback keywords");
    use lettuce_usage::{JobInferenceUsageResult, JobUsageLedger};
    let evidence = database
        .job_usage(fallback_admitted.job.id)
        .expect("keyword dispatch evidence");
    assert_eq!(evidence.len(), 2);
    for id in ["gen-keyword-primary", "gen-keyword-fallback"] {
        assert!(evidence.iter().any(|event| matches!(&event.result,
            Some(JobInferenceUsageResult::Response { provider_response_id: Some(value), .. }) if value == id)));
    }
    let replay = crate::LorebookKeywordExecutionCoordinator::new(&database, &fallback_inference)
        .run(
            fallback_request_id,
            &prompt,
            &fallback_work.handle,
            None,
            TimestampMillis::new(NOW.get() + 10),
        )
        .await
        .expect("fallback checkpoint replay");
    assert!(replay.replayed);
    assert_eq!(
        database
            .job_usage(fallback_admitted.job.id)
            .expect("replayed evidence"),
        evidence
    );
    assert_eq!(fallback.result.keywords, ["Ada", "Harbour Key"]);
    assert_eq!(fallback.attempts, 2);
    assert_eq!(
        lettuce_creation::LorebookKeywordRunRepository::load_lorebook_keyword_attempts(
            &database,
            fallback_admitted.run.request_id,
        )
        .expect("keyword attempts")[1]
            .usage
            .as_ref()
            .map(|usage| usage.output_tokens),
        Some(6)
    );
    assert!(matches!(
        dispatcher
            .settle(
                fallback_work,
                Ok(fallback),
                CancellationReason::User,
                TimestampMillis::new(NOW.get() + 9),
            )
            .expect("settle fallback keywords"),
        crate::LorebookKeywordSettledWork::Succeeded { .. }
    ));
}

#[test]
fn staged_generator_settings_select_builtins_and_parameter_fallback() {
    let database = database_with_builtins();
    let settings = lettuce_settings::GlobalSettingsStore::load(&database).expect("settings");
    let builtins = BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(NOW)
        .expect("builtins");
    let selected =
        crate::select_staged_lorebook_settings(&settings, &Default::default(), &builtins);
    assert_eq!(
        selected.planner_prompt_id,
        Some(builtins.lorebook_generator_planner)
    );
    assert_eq!(
        selected.writer_prompt_id,
        Some(builtins.lorebook_generator_writer)
    );
    assert_eq!(
        selected.refine_prompt_id,
        Some(builtins.lorebook_generator_refine)
    );
    assert_eq!(
        selected.coherence_prompt_id,
        Some(builtins.lorebook_generator_coherence)
    );
    let parameters = crate::staged_lorebook_parameter_defaults(
        &settings.settings.lorebook_generator,
        &Default::default(),
        ProviderProtocol::OpenAiCompatible,
        &Default::default(),
    );
    assert_eq!(
        parameters.operation.max_output_tokens,
        lettuce_models::ParameterOverride::Set(4096)
    );
    assert_eq!(
        parameters.operation.temperature,
        lettuce_models::ParameterOverride::Set(0.3)
    );
    assert_eq!(
        parameters.operation.top_p,
        lettuce_models::ParameterOverride::Set(1.0)
    );
    assert_eq!(parameters.session, Default::default());
}

#[test]
fn staged_lorebook_configured_admission_resolves_and_validates_before_job_creation() {
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "ollama");
    let mut model = ModelProfileRepository::get(&database, model_id)
        .expect("load model")
        .expect("model exists");
    model.config.capabilities.parameter_support.temperature =
        lettuce_models::CapabilityStatus::Supported;
    model.config.capabilities.parameter_support.top_p = lettuce_models::CapabilityStatus::Supported;
    ModelProfileRepository::upsert(&database, model.clone(), Some(model.revision))
        .expect("save model");
    set_application_default_model(&database, model_id);
    let builtins = BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(NOW)
        .expect("builtins");
    let coordinator = crate::StagedLorebookCoordinator::new(&database, &database);
    let request = crate::StagedLorebookConfiguredRequest {
        request_id: RequestId::new(),
        project_id: lettuce_types::CreationWorkflowId::new(),
        brief: "Harbour world".into(),
        initial_lorebook_name: None,
        target_count: None,
        excerpts: Vec::new(),
        overrides: Default::default(),
        safety_policy: SafetyContext::Standard,
        now: NOW,
    };
    let admitted = coordinator
        .admit_configured(request.clone(), &builtins)
        .expect("configured admission");
    assert_eq!(admitted.run.project.target_count, 12);
    assert_eq!(
        admitted.run.planner_prompt_id,
        builtins.lorebook_generator_planner
    );
    assert_eq!(
        admitted.run.planner_profile.chat_profile.model_profile_id,
        model_id
    );
    assert_eq!(
        admitted
            .run
            .planner_profile
            .chat_profile
            .parameters
            .visible_max_output_tokens,
        Some(4096)
    );
    assert!(
        !coordinator
            .admit_configured(request.clone(), &builtins)
            .expect("admission replay")
            .created
    );
    let mut invalid = request.clone();
    invalid.request_id = RequestId::new();
    invalid.project_id = lettuce_types::CreationWorkflowId::new();
    invalid.overrides.model_profile_id = Some(ModelProfileId::new());
    assert!(matches!(
        coordinator.admit_configured(invalid.clone(), &builtins),
        Err(crate::StagedLorebookAdmissionError::Model(
            lettuce_models::ModelRepositoryError::NotFound
        ))
    ));
    invalid.overrides.model_profile_id = None;
    invalid.overrides.planner_prompt_id = Some(lettuce_types::PromptDocumentId::new());
    assert!(matches!(
        coordinator.admit_configured(invalid.clone(), &builtins),
        Err(crate::StagedLorebookAdmissionError::MissingPrompt)
    ));
    invalid.overrides.planner_prompt_id = Some(builtins.lorebook_generator_writer);
    assert!(matches!(
        coordinator.admit_configured(invalid.clone(), &builtins),
        Err(crate::StagedLorebookAdmissionError::InvalidInput { .. })
    ));
    invalid.overrides.planner_prompt_id = None;
    assert_eq!(
        lettuce_jobs::JobStore::list(&database, Default::default())
            .expect("jobs")
            .items
            .len(),
        1
    );
    invalid.target_count = Some(1);
    assert_eq!(
        coordinator
            .admit_configured(invalid, &builtins)
            .expect("clamped admission")
            .run
            .project
            .target_count,
        5
    );

    let stored = GlobalSettingsStore::load(&database).expect("settings");
    let mut settings = stored.settings;
    settings.lorebook_generator.default_target_count = Some(20);
    settings.lorebook_generator.max_output_tokens = Some(8192);
    settings.lorebook_generator.selection.model_profile_id = Some(ModelProfileId::new());
    GlobalSettingsStore::save(&database, settings, Some(model_id), stored.revision)
        .expect("save settings");
    let mut configured = request.clone();
    configured.request_id = RequestId::new();
    configured.project_id = lettuce_types::CreationWorkflowId::new();
    assert!(matches!(
        coordinator.admit_configured(configured.clone(), &builtins),
        Err(crate::StagedLorebookAdmissionError::Model(
            lettuce_models::ModelRepositoryError::NotFound
        ))
    ));
    configured.overrides.model_profile_id = Some(model_id);
    let mut model = ModelProfileRepository::get(&database, model_id)
        .expect("load feature model")
        .expect("feature model exists");
    model
        .config
        .feature_parameters
        .lorebook_generator
        .parameters
        .temperature = lettuce_models::ParameterOverride::Set(0.6);
    model
        .config
        .feature_parameters
        .lorebook_generator
        .parameters
        .top_p = lettuce_models::ParameterOverride::Set(0.8);
    model
        .config
        .feature_parameters
        .lorebook_generator
        .parameters
        .max_output_tokens = lettuce_models::ParameterOverride::Set(2048);
    model.config.chat_parameters.reasoning_mode = Some(lettuce_models::ReasoningMode::Enabled);
    model.config.chat_parameters.reasoning_budget_tokens = Some(100);
    ModelProfileRepository::upsert(&database, model.clone(), Some(model.revision))
        .expect("save feature model");
    assert_eq!(
        coordinator
            .admit_configured(request.clone(), &builtins)
            .expect("replay ignores changed model and settings")
            .run,
        admitted.run
    );
    let mut changed = request;
    changed.overrides.model_profile_id = Some(model_id);
    assert!(matches!(
        coordinator.admit_configured(changed, &builtins),
        Err(crate::StagedLorebookAdmissionError::Repository(
            lettuce_creation::StagedLorebookRepositoryError::Conflict
        ))
    ));
    let configured = coordinator
        .admit_configured(configured, &builtins)
        .expect("explicit model overrides missing setting");
    assert_eq!(configured.run.project.target_count, 20);
    let parameters = &configured.run.planner_profile.chat_profile.parameters;
    assert_eq!(parameters.temperature, Some(0.6));
    assert_eq!(parameters.top_p, Some(0.8));
    assert_eq!(parameters.visible_max_output_tokens, Some(2048));
    assert_eq!(parameters.context_length, Some(8192));
    assert_eq!(
        parameters.reasoning_mode,
        Some(lettuce_models::ReasoningMode::Disabled)
    );
    assert_eq!(parameters.reasoning_budget_tokens, None);
}

#[test]
fn configured_lorebook_documents_retain_identity_and_replay_after_restart() {
    use lettuce_creation::StagedLorebookRepository;
    use lettuce_media::{
        AssetKind, AssetOrigin, AssetProvenanceV1, IngestRequest, LocalMediaBlobStore,
        RetentionClass,
    };
    use lettuce_models::CapabilityStatus;
    use lettuce_platform::{DirectorySnapshot, FilesystemAuthority, ManagedRoot};
    let root = std::env::temp_dir().join(format!("lettuce-project-source-{}", RequestId::new()));
    let snapshot = DirectorySnapshot::new(&root).expect("directories");
    let authority = FilesystemAuthority::new(&snapshot).expect("authority");
    let catalog = root.join("catalog.sqlite");
    let database = Database::open(&catalog).expect("database");
    let builtins = BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(NOW)
        .expect("builtins");
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "source-planner");
    let mut model = ModelProfileRepository::get(&database, model_id)
        .expect("model")
        .expect("model exists");
    let revision = model.revision;
    model.config.capabilities.parameter_support.temperature = CapabilityStatus::Supported;
    model.config.capabilities.parameter_support.top_p = CapabilityStatus::Supported;
    ModelProfileRepository::upsert(&database, model, Some(revision)).expect("sampling support");
    let store = LocalMediaBlobStore::new(
        authority.managed_files(),
        authority
            .read_capability(ManagedRoot::MediaBlobs)
            .expect("read authority"),
        authority
            .write_capability(ManagedRoot::MediaBlobs)
            .expect("write authority"),
        Database::open(&catalog).expect("blob catalog"),
        Database::open(&catalog).expect("asset catalog"),
    );
    let asset = store
        .ingest(
            b"Ada keeps the harbour key.".as_slice(),
            IngestRequest::new(
                AssetKind::SourceDocument,
                AssetOrigin::Upload,
                RetentionClass::Temporary {
                    expires_at: TimestampMillis::new(NOW.get() + 100),
                },
                AssetProvenanceV1::default(),
            ),
        )
        .expect("ingest source")
        .asset;
    let request = crate::StagedLorebookConfiguredRequest {
        request_id: RequestId::new(),
        project_id: lettuce_types::CreationWorkflowId::new(),
        brief: "Harbour world".into(),
        initial_lorebook_name: None,
        target_count: Some(5),
        excerpts: Vec::new(),
        overrides: lettuce_settings::LorebookGeneratorSelection {
            model_profile_id: Some(model_id),
            ..Default::default()
        },
        safety_policy: SafetyContext::Standard,
        now: TimestampMillis::new(NOW.get() + 2),
    }
    .with_intake(
        &store,
        &[
            crate::StagedLorebookIntakeSource::Document {
                asset_id: asset.id,
                label: "Notes.txt",
            },
            crate::StagedLorebookIntakeSource::Text {
                label: "Preface",
                body: "Harbour history",
            },
        ],
    )
    .expect("prepare documents");
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend_from_slice(&13_u32.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&2_u32.to_be_bytes());
    png.extend_from_slice(&3_u32.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0]);
    png.extend_from_slice(b"payload");
    let image = store
        .ingest(
            png.as_slice(),
            IngestRequest::new(
                AssetKind::OtherImage,
                AssetOrigin::Upload,
                RetentionClass::Library,
                AssetProvenanceV1::default(),
            ),
        )
        .expect("image asset")
        .asset;
    assert!(matches!(
        request
            .clone()
            .with_documents(&store, &[(image.id, "Image.png".into())]),
        Err(crate::StagedLorebookDocumentError::InvalidDocument)
    ));
    let coordinator = crate::StagedLorebookCoordinator::new(&database, &database);
    let mut wrong_role = request.clone();
    wrong_role.excerpts[0].asset_id = Some(image.id);
    assert!(matches!(
        coordinator.admit_configured(wrong_role, &builtins),
        Err(crate::StagedLorebookAdmissionError::Repository(
            lettuce_creation::StagedLorebookRepositoryError::Invalid { .. }
        ))
    ));
    let mut invalid = request.clone();
    let mut missing = invalid.excerpts[0].clone();
    missing.source_id = "src_03".into();
    missing.asset_id = Some(lettuce_types::AssetId::new());
    invalid.excerpts.push(missing);
    let invalid_result = coordinator.admit_configured(invalid, &builtins);
    assert!(
        matches!(
            invalid_result,
            Err(crate::StagedLorebookAdmissionError::Repository(
                lettuce_creation::StagedLorebookRepositoryError::Invalid { .. }
            ))
        ),
        "{invalid_result:?}"
    );
    assert!(matches!(
        database.load_staged_lorebook(request.request_id),
        Err(lettuce_creation::StagedLorebookRepositoryError::NotFound)
    ));
    assert_eq!(
        database
            .lorebook_project_jobs(request.project_id)
            .expect("project jobs"),
        Vec::new(),
        "a failed admission leaves no job behind"
    );
    let admitted = coordinator
        .admit_configured(request.clone(), &builtins)
        .expect("admit sources");
    assert!(admitted.created);
    assert_eq!(
        database
            .lorebook_project_jobs(request.project_id)
            .expect("project jobs"),
        vec![admitted.job.clone()]
    );
    assert_eq!(admitted.run.project.excerpts[0].asset_id, Some(asset.id));
    assert_eq!(admitted.run.project.excerpts[1].asset_id, None);
    assert_eq!(admitted.run.project.excerpts[1].source_id, "src_02");
    assert_eq!(admitted.run.project.excerpts[1].content, "Harbour history");
    let mut changed = request.clone();
    changed.excerpts[0].asset_id = None;
    assert!(matches!(
        coordinator.admit_configured(changed, &builtins),
        Err(crate::StagedLorebookAdmissionError::Repository(
            lettuce_creation::StagedLorebookRepositoryError::Conflict
        ))
    ));
    let planning = coordinator
        .start_planning(
            request.request_id,
            admitted.run.project.revision,
            TimestampMillis::new(NOW.get() + 3),
        )
        .expect("start planning");
    let review = database
        .submit_staged_lorebook_outline(
            request.request_id,
            planning.project.revision,
            vec![lettuce_creation::StagedLorebookEntryPlan {
                id: lettuce_types::LorebookEntryId::new(),
                ordinal: 0,
                title: "Harbour history".into(),
                category: "History".into(),
                proposed_keys: vec!["harbour".into()],
                rationale: "Connect the source notes".into(),
                source_refs: vec!["src_01".into(), "src_02".into()],
            }],
            TimestampMillis::new(NOW.get() + 4),
        )
        .expect("save outline awaiting approval");
    drop(store);
    drop(database);
    let database = Database::open(&catalog).expect("reopen database");
    let restored = database
        .load_staged_lorebook(request.request_id)
        .expect("load saved review");
    assert_eq!(restored, review);
    assert_eq!(
        restored.project.stage,
        lettuce_creation::StagedLorebookStage::AwaitingOutlineApproval
    );
    let replay = crate::StagedLorebookCoordinator::new(&database, &database)
        .admit_configured(request, &builtins)
        .expect("replay without reading files");
    assert!(!replay.created);
    assert_eq!(replay.run, review);
    let approved = crate::StagedLorebookCoordinator::new(&database, &database)
        .approve_outline(
            review.request_id,
            review.project.revision,
            TimestampMillis::new(NOW.get() + 5),
        )
        .expect("resume review after reopen");
    assert_eq!(
        approved.project.drafts[0].plan_id,
        review.project.outline[0].id
    );
    assert_eq!(approved.project.excerpts, review.project.excerpts);
    drop(database);
    drop(authority);
    std::fs::remove_dir_all(root).expect("cleanup fixture");
}

#[tokio::test]
async fn staged_lorebook_admission_and_planning_are_restart_safe() {
    Box::pin(async {
    use lettuce_usage::{JobInferenceUsageResult, JobUsageLedger};
    let assert_evidence = |database: &lettuce_database::Database,
                           job_id,
                           expected_id: &str,
                           input| {
        let evidence = database
            .job_usage(job_id)
            .expect("staged dispatch evidence");
        assert_eq!(evidence.len(), 1);
        assert!(matches!(&evidence[0].result,
            Some(JobInferenceUsageResult::Response { usage: Some(usage), provider_response_id: Some(id), .. })
                if id == expected_id && usage.input_tokens == input));
    };
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "staged-lorebook");
    let mut stored_profile = ModelProfileRepository::get(&database, model_id)
        .expect("profile")
        .expect("profile exists");
    stored_profile.config.chat_parameters.temperature = None;
    let stored_profile = ModelProfileRepository::upsert(
        &database,
        {
            let mut model = stored_profile.clone();
            model.config.chat_parameters.temperature = Some(0.3);
            model.config.chat_parameters.top_p = Some(1.0);
            model.config.chat_parameters.max_output_tokens = Some(4096);
            model.config.chat_parameters.reasoning_mode =
                Some(lettuce_models::ReasoningMode::Disabled);
            model.config.capabilities.parameter_support.temperature =
                lettuce_models::CapabilityStatus::Supported;
            model.config.capabilities.parameter_support.top_p =
                lettuce_models::CapabilityStatus::Supported;
            model
        },
        Some(stored_profile.revision),
    )
    .expect("save writer model parameters");
    let account = ProviderAccountRepository::get(&database, stored_profile.provider_account_id)
        .expect("account")
        .expect("account exists");
    let profile = ResolvedInferenceProfile {
        chat_profile: lettuce_models::resolve_chat_profile(
            &lettuce_models::ExpectedModelIdentity {
                model_profile_id: stored_profile.id,
                model_revision: stored_profile.revision,
                provider_account_id: account.id,
                provider_account_revision: account.revision,
                external_model_id: stored_profile.external_model_id.clone(),
                display_name: stored_profile.display_name.clone(),
                provider_protocol: account.protocol,
                model_kind: stored_profile.kind,
            },
            &stored_profile,
            &account,
            &lettuce_models::ChatParameterResolutionInput::default(),
            &lettuce_models::ChatRequirements::default(),
        )
        .expect("resolve profile"),
        tool_policy: ToolPolicy::Required,
        output_policy: OutputPolicy::Plain,
        safety_policy: SafetyContext::Standard,
        correlation_id: None,
    };
    let prompt_id = BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(TimestampMillis::new(NOW.get() + 1))
        .expect("prompt ids")
        .get(BuiltInPromptId::LorebookGeneratorPlanner);
    let mut prompt = PromptRepository::get(&database, prompt_id)
        .expect("prompt")
        .expect("prompt exists");
    for value in [false, true] {
        prompt.entries.push(lettuce_context::PromptEntry {
            name: format!("reasoning-{value}"),
            content: format!("REASONING_CONDITION_{value}"),
            conditions: Some(lettuce_context::PromptEntryCondition::ReasoningEnabled { value }),
            ..Default::default()
        });
    }
    let request_id = RequestId::new();
    let project_id = lettuce_types::CreationWorkflowId::new();
    let make_request = || crate::StagedLorebookAdmissionRequest {
        request_id,
        project_id,
        brief: "  Harbour world  ".into(),
        initial_lorebook_name: Some(" Harbour Canon ".into()),
        target_count: 2,
        excerpts: vec![lettuce_creation::StagedLorebookSourceExcerpt {
            asset_id: None,
            source_id: "src_01".into(),
            label: "Notes".into(),
            content: "Ada keeps the harbour key.".into(),
        }],
        planner_profile: profile.clone(),
        configured_inputs: Some(lettuce_creation::StagedLorebookConfiguredInputs {
            overrides: lettuce_settings::LorebookGeneratorSelection {
                model_profile_id: Some(model_id),
                ..Default::default()
            },
            target_count: Some(2),
        }),
        planner_prompt: &prompt,
        now: TimestampMillis::new(NOW.get() + 2),
    };
    let coordinator = crate::StagedLorebookCoordinator::new(&database, &database);
    let admitted = coordinator
        .admit(
            make_request()
                .with_sources(&[lettuce_creation::StagedLorebookSourceInput::Text {
                    label: "Notes",
                    body: "Ada keeps the harbour key.",
                }])
                .expect("prepare staged text sources"),
        )
        .expect("admit staged project");
    assert!(admitted.created);
    assert_eq!(admitted.run.project.target_count, 5);
    assert_eq!(admitted.run.project.brief, "Harbour world");
    assert_eq!(admitted.job.kind, JobKind::CreationRun);
    let replay = coordinator
        .admit(make_request())
        .expect("replay staged project");
    assert!(!replay.created);
    assert_eq!(replay.run, admitted.run);

    let mut changed = make_request();
    changed.brief = "Changed".into();
    assert!(matches!(
        coordinator.admit(changed),
        Err(crate::StagedLorebookAdmissionError::Repository(
            lettuce_creation::StagedLorebookRepositoryError::Conflict
        ))
    ));
    let planning_at = TimestampMillis::new(NOW.get() + 3);
    let planning = coordinator
        .start_planning(request_id, Revision::new(1), planning_at)
        .expect("start planning");
    assert_eq!(
        planning.project.stage,
        lettuce_creation::StagedLorebookStage::Planning
    );
    assert_eq!(planning.project.revision, Revision::new(2));
    let replay_after_start = coordinator
        .admit(make_request())
        .expect("replay admission after planning");
    assert!(!replay_after_start.created);
    assert_eq!(replay_after_start.run, planning);
    assert_eq!(
        coordinator
            .start_planning(request_id, Revision::new(1), planning_at)
            .expect("replay start planning"),
        planning
    );
    let inference = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([InferenceOutcome {
            provider_response_id: Some("gen-planner".into()),
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts: Vec::new(),
                tool_calls: vec![ProposedToolCall {
                    provider_call_id: Some("planner-outline".into()),
                    name: lettuce_creation::STAGED_LOREBOOK_PLANNER_TOOL_NAME.into(),
                    arguments: serde_json::json!({"entries": [{
                        "title": " Harbour Key ",
                        "category": "item",
                        "proposedKeys": ["harbour key"],
                        "rationale": "Recurring object",
                        "sourceRefs": ["src_01"]
                    }]}),
                    raw_arguments: None,
                    provider_replay: None,
                }],
                provider_replay: None,
                media: Vec::new(),
            }],
            usage: Some(InferenceUsage {
                image_tokens: None,
                audio_tokens: None,
                total_tokens: None,
                provider_reported_cost: None,
                cache_write_tokens: Some(3),
                web_search_requests: Some(0),
                cached_input_tokens: Some(7),
                reasoning_tokens: Some(2),
                input_tokens: 40,
                output_tokens: 10,
            }),
            finish_reason: lettuce_conversations::FinishReason::Stop,
            provider_finish_reason: Some("tool_calls".into()),
            provider_request_id: Some("planner-request".into()),
            warning_codes: Vec::new(),
        }])),
        requests: Mutex::new(Vec::new()),
    };
    let dispatcher = crate::StagedLorebookPlannerDispatchCoordinator::new(&database, &database);
    let work = dispatcher
        .claim(
            request_id,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 4),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .expect("claim planner")
        .expect("planner work");
    let handle = work.handle.clone();
    let executor = crate::StagedLorebookPlannerExecutionCoordinator::new(&database, &inference);
    let outlined_at = TimestampMillis::new(NOW.get() + 4);
    let mut edited_live_prompt = prompt.clone();
    edited_live_prompt.revision = prompt.revision.next().expect("edited live prompt revision");
    edited_live_prompt.entries.clear();
    let result = executor
        .run(request_id, &edited_live_prompt, &handle, None, outlined_at)
        .await
        .expect("execute planner");
    assert!(!result.replayed);
    let outlined = result.run.clone();
    assert_eq!(
        outlined.project.stage,
        lettuce_creation::StagedLorebookStage::AwaitingOutlineApproval
    );
    assert_eq!(outlined.project.revision, Revision::new(3));
    assert_eq!(outlined.project.outline[0].title, "Harbour Key");
    assert_eq!(
        outlined
            .planner_attempt
            .as_ref()
            .and_then(|attempt| attempt.usage.as_ref())
            .map(|usage| (
                usage.input_tokens,
                usage.output_tokens,
                usage.cached_input_tokens,
                usage.reasoning_tokens,
                usage.cache_write_tokens,
                usage.web_search_requests
            )),
        Some((40, 10, Some(7), Some(2), Some(3), Some(0)))
    );
    {
        let requests = inference.requests.lock().expect("requests");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].profile.tool_policy, ToolPolicy::Required);
        assert_eq!(
            requests[0]
                .tools
                .as_ref()
                .expect("planner tools")
                .definitions[0]
                .name,
            lettuce_creation::STAGED_LOREBOOK_PLANNER_TOOL_NAME
        );
        let rendered_text = requests[0]
            .context
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match part {
                ProviderContextPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered_text.contains("Harbour world"));
        assert!(rendered_text.contains("REASONING_CONDITION_false"));
        assert!(!rendered_text.contains("REASONING_CONDITION_true"));
        assert!(rendered_text.contains("[src_01] Notes\nAda keeps the harbour key."));
        assert!(rendered_text.contains(
            "Call propose_lorebook_outline now with exactly the requested number of entries."
        ));
    }
    let replayed = executor
        .run(
            request_id,
            &edited_live_prompt,
            &handle,
            None,
            TimestampMillis::new(NOW.get() + 5),
        )
        .await
        .expect("replay planner checkpoint");
    assert!(replayed.replayed);
    assert_eq!(replayed.run, outlined);
    assert_eq!(inference.requests.lock().expect("requests").len(), 1);
    assert!(matches!(
        dispatcher
            .settle(
                work,
                Ok(result),
                CancellationReason::User,
                TimestampMillis::new(NOW.get() + 5),
            )
            .expect("settle planner job"),
        crate::StagedLorebookPlannerSettledWork::Succeeded { ref job, .. }
            if job.state == JobState::Succeeded
    ));
    assert!(matches!(
        coordinator.start_planning(
            request_id,
            Revision::new(1),
            TimestampMillis::new(NOW.get() + 5)
        ),
        Err(crate::StagedLorebookAdmissionError::Repository(
            lettuce_creation::StagedLorebookRepositoryError::Conflict
        ))
    ));
    assert_evidence(&database, handle.id(), "gen-planner", 40);
    let drafting_at = TimestampMillis::new(NOW.get() + 6);
    let drafting = coordinator
        .approve_outline(request_id, Revision::new(3), drafting_at)
        .expect("approve outline");
    assert_eq!(
        drafting.project.stage,
        lettuce_creation::StagedLorebookStage::Drafting
    );
    assert_eq!(drafting.project.revision, Revision::new(4));
    assert_eq!(drafting.project.drafts.len(), 1);
    assert_eq!(
        drafting.project.drafts[0].plan_id,
        drafting.project.outline[0].id
    );
    assert_eq!(drafting.project.drafts[0].title, "Harbour Key");
    assert_eq!(drafting.project.drafts[0].keywords, ["harbour key"]);
    assert!(drafting.project.drafts[0].content.is_empty());
    assert!(!drafting.project.drafts[0].always_active);
    assert!(drafting.project.drafts[0].revisions.is_empty());
    assert_eq!(
        coordinator
            .approve_outline(request_id, Revision::new(3), drafting_at)
            .expect("replay outline approval"),
        drafting
    );
    assert!(matches!(
        coordinator.approve_outline(
            request_id,
            Revision::new(3),
            TimestampMillis::new(NOW.get() + 7)
        ),
        Err(crate::StagedLorebookAdmissionError::Repository(
            lettuce_creation::StagedLorebookRepositoryError::Conflict
        ))
    ));

    let writer_builtins = BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(TimestampMillis::new(NOW.get() + 8))
        .expect("prompt ids");
    let writer_prompt_id = writer_builtins.get(BuiltInPromptId::LorebookGeneratorWriter);
    let writer_prompt = PromptRepository::get(&database, writer_prompt_id)
        .expect("writer prompt")
        .expect("writer prompt exists");
    let writer = crate::StagedLorebookWriterCoordinator::new(&database, &database, &database);
    let jobs_before_invalid_batch =
        lettuce_jobs::JobStore::list(&database, Default::default()).expect("jobs before batch");
    let mut invalid_profile = profile.clone();
    invalid_profile
        .chat_profile
        .capabilities
        .input_modalities
        .text = lettuce_models::CapabilityStatus::Unsupported;
    for (batch_profile, batch_prompt) in [
        (profile.clone(), &prompt),
        (invalid_profile, &writer_prompt),
    ] {
        assert!(matches!(
            writer.start_batch(
                request_id,
                drafting.project.revision,
                batch_profile,
                batch_prompt,
                TimestampMillis::new(NOW.get() + 9),
            ),
            Err(crate::StagedLorebookWriterAdmissionError::InvalidInput { .. })
        ));
        assert_eq!(
            lettuce_creation::StagedLorebookRepository::load_staged_lorebook(&database, request_id)
                .expect("unchanged project"),
            drafting
        );
        assert_eq!(
            lettuce_jobs::JobStore::list(&database, Default::default()).expect("unchanged jobs"),
            jobs_before_invalid_batch
        );
    }
    assert!(matches!(
        writer.start_configured_batch(
            request_id,
            drafting.project.revision,
            &lettuce_settings::LorebookGeneratorSelection {
                model_profile_id: Some(model_id),
                writer_prompt_id: Some(lettuce_types::PromptDocumentId::new()),
                ..Default::default()
            },
            &writer_builtins,
            SafetyContext::Standard,
            TimestampMillis::new(NOW.get() + 9),
        ),
        Err(crate::StagedLorebookWriterAdmissionError::Configuration(
            crate::StagedLorebookAdmissionError::MissingPrompt
        ))
    ));
    assert_eq!(
        lettuce_creation::StagedLorebookRepository::load_staged_lorebook(&database, request_id)
            .expect("configuration failure leaves project unchanged"),
        drafting
    );
    let frozen_batch =
        lettuce_creation::StagedLorebookRepository::start_staged_lorebook_draft_batch(
            &database,
            request_id,
            Revision::new(4),
            Some(lettuce_creation::StagedLorebookWriterBatchInputs {
                prompt_snapshot: Some(writer_prompt.clone()),
                overrides: Default::default(),
                profile: profile.clone(),
                prompt_id: writer_prompt.id,
                prompt_name: writer_prompt.name.clone(),
                prompt_revision: writer_prompt.revision,
            }),
            TimestampMillis::new(NOW.get() + 9),
        )
        .expect("persist configured batch before any writer admission");
    let settings = GlobalSettingsStore::load(&database).expect("settings before batch restart");
    let mut changed_settings = settings.settings;
    changed_settings
        .lorebook_generator
        .selection
        .writer_prompt_id = Some(lettuce_types::PromptDocumentId::new());
    GlobalSettingsStore::save(
        &database,
        changed_settings,
        settings.default_model_profile_id,
        settings.revision,
    )
    .expect("change writer prompt before restart");
    let batch = writer
        .start_configured_batch(
            request_id,
            Revision::new(4),
            &Default::default(),
            &writer_builtins,
            SafetyContext::Standard,
            TimestampMillis::new(NOW.get() + 9),
        )
        .expect("start staged writer batch");
    assert_eq!(batch.project, frozen_batch);
    assert!(matches!(
        writer.start_configured_batch(
            request_id,
            Revision::new(4),
            &lettuce_settings::LorebookGeneratorSelection {
                model_profile_id: Some(model_id),
                ..Default::default()
            },
            &writer_builtins,
            SafetyContext::Standard,
            TimestampMillis::new(NOW.get() + 9),
        ),
        Err(crate::StagedLorebookWriterAdmissionError::Run(
            lettuce_creation::StagedLorebookWriterRunRepositoryError::Conflict
        ))
    ));
    assert_eq!(batch.writers.len(), 1);
    let admitted_writer = batch.writers[0].clone();
    let writer_request_id = admitted_writer.run.request_id;
    assert!(admitted_writer.created);
    assert_eq!(admitted_writer.run.project_revision, Revision::new(5));
    assert_eq!(admitted_writer.run.prompt_values.brief, "Harbour world");
    assert_eq!(
        admitted_writer.run.prompt_values.outline,
        "1. Harbour Key [item] keys: harbour key"
    );
    assert_eq!(admitted_writer.run.prompt_values.entry_title, "Harbour Key");
    assert_eq!(admitted_writer.run.prompt_values.entry_category, "item");
    assert_eq!(
        admitted_writer.run.prompt_values.entry_proposed_keys,
        "harbour key"
    );
    assert_eq!(
        admitted_writer.run.prompt_values.entry_rationale,
        "Recurring object"
    );
    assert_eq!(
        admitted_writer.run.prompt_values.relevant_excerpts,
        "[src_01] Notes\nAda keeps the harbour key."
    );
    assert_eq!(admitted_writer.job.kind, JobKind::CreationRun);
    let writer_replay = writer
        .start_batch(
            request_id,
            Revision::new(4),
            profile.clone(),
            &writer_prompt,
            TimestampMillis::new(NOW.get() + 10),
        )
        .expect("replay staged writer");
    assert_eq!(writer_replay.writers.len(), 1);
    assert!(!writer_replay.writers[0].created);
    assert_eq!(writer_replay.writers[0].run, admitted_writer.run);
    let foreign_writer_request_id = RequestId::new();
    assert!(matches!(
        writer.prepare_and_admit(crate::StagedLorebookWriterRequest {
            request_id: foreign_writer_request_id,
            project_request_id: request_id,
            plan_id: lettuce_types::LorebookEntryId::new(),
            profile: profile.clone(),
            prompt: &writer_prompt,
            now: TimestampMillis::new(NOW.get() + 10),
        }),
        Err(crate::StagedLorebookWriterAdmissionError::InvalidInput { .. })
    ));
    assert!(matches!(
        lettuce_creation::StagedLorebookWriterRunRepository::load_staged_lorebook_writer_run(
            &database,
            foreign_writer_request_id
        ),
        Err(lettuce_creation::StagedLorebookWriterRunRepositoryError::NotFound)
    ));

    let writer_inference = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([InferenceOutcome {
            provider_response_id: Some("gen-writer".into()),
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts: Vec::new(),
                tool_calls: vec![ProposedToolCall {
                    provider_call_id: Some("staged-writer".into()),
                    name: lettuce_creation::STAGED_LOREBOOK_WRITER_TOOL_NAME.into(),
                    arguments: serde_json::json!({
                        "title": " Harbour Key ",
                        "keywords": [" harbour ", "key"],
                        "content": " Ada keeps the brass harbour key. ",
                        "alwaysActive": true
                    }),
                    raw_arguments: None,
                    provider_replay: None,
                }],
                provider_replay: None,
                media: Vec::new(),
            }],
            usage: Some(InferenceUsage {
                image_tokens: None,
                audio_tokens: None,
                total_tokens: None,
                provider_reported_cost: None,
                cache_write_tokens: None,
                web_search_requests: None,
                cached_input_tokens: None,
                reasoning_tokens: None,
                input_tokens: 60,
                output_tokens: 20,
            }),
            finish_reason: lettuce_conversations::FinishReason::Stop,
            provider_finish_reason: Some("tool_calls".into()),
            provider_request_id: Some("staged-writer-request".into()),
            warning_codes: Vec::new(),
        }])),
        requests: Mutex::new(Vec::new()),
    };
    let writer_dispatcher =
        crate::StagedLorebookWriterDispatchCoordinator::new(&database, &database, &database);
    let writer_work = writer_dispatcher
        .claim(
            writer_request_id,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 11),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .expect("claim staged writer")
        .expect("staged writer work");
    let writer_handle = writer_work.handle.clone();
    let writer_executor = crate::StagedLorebookWriterExecutionCoordinator::new(
        &database,
        &database,
        &writer_inference,
    );
    let written = writer_executor
        .run(
            writer_request_id,
            &edited_live_prompt,
            &writer_handle,
            None,
            TimestampMillis::new(NOW.get() + 12),
        )
        .await
        .expect("execute staged writer");
    assert!(!written.replayed);
    assert_eq!(written.project.project.revision, Revision::new(6));
    assert_eq!(written.project.project.drafts[0].title, "Harbour Key");
    assert_eq!(
        written.project.project.drafts[0].content,
        "Ada keeps the brass harbour key."
    );
    let stored_writer =
        lettuce_creation::StagedLorebookWriterRunRepository::load_staged_lorebook_writer_run(
            &database,
            writer_request_id,
        )
        .expect("stored writer");
    assert_eq!(
        stored_writer
            .attempt
            .as_ref()
            .and_then(|attempt| attempt.usage.as_ref())
            .map(|usage| (usage.input_tokens, usage.output_tokens)),
        Some((60, 20))
    );
    {
        let requests = writer_inference.requests.lock().expect("writer requests");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].profile.tool_policy, ToolPolicy::Required);
        let text = requests[0]
            .context
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match part {
                ProviderContextPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Harbour world"));
        assert!(text.contains("[src_01] Notes\nAda keeps the harbour key."));
        assert!(text.contains("Call write_lorebook_entry now with the final entry."));
    }
    let mut changed_writer_prompt = writer_prompt.clone();
    changed_writer_prompt.revision = writer_prompt
        .revision
        .next()
        .expect("next writer prompt revision");
    let written_replay = writer_executor
        .run(
            writer_request_id,
            &changed_writer_prompt,
            &writer_handle,
            None,
            TimestampMillis::new(NOW.get() + 13),
        )
        .await
        .expect("replay staged writer");
    assert!(written_replay.replayed);
    assert_evidence(&database, writer_handle.id(), "gen-writer", 60);
    assert_eq!(written_replay.project, written.project);
    assert_eq!(
        writer_inference
            .requests
            .lock()
            .expect("writer requests")
            .len(),
        1
    );
    assert!(matches!(
        writer_dispatcher
            .settle(
                writer_work,
                Ok(written.clone()),
                CancellationReason::User,
                TimestampMillis::new(NOW.get() + 13),
            )
            .expect("settle staged writer job"),
        crate::StagedLorebookWriterSettledWork::Succeeded { ref job, .. }
            if job.state == JobState::Succeeded
    ));

    let plan_id = written.project.project.drafts[0].plan_id;
    let edit_at = TimestampMillis::new(NOW.get() + 14);
    let edit = lettuce_creation::StagedLorebookDraftEdit {
        plan_id,
        title: "  Manual title  ".into(),
        keywords: vec![" harbour ".into(), String::new(), " key ".into()],
        content: "  Manual content  ".into(),
        always_active: false,
    };
    let edited = coordinator
        .edit_draft(
            request_id,
            written.project.project.revision,
            edit.clone(),
            edit_at,
        )
        .expect("edit staged draft");
    assert_eq!(edited.project.drafts[0].title, "  Manual title  ");
    assert_eq!(edited.project.drafts[0].content, "  Manual content  ");
    assert_eq!(edited.project.drafts[0].keywords, ["harbour", "key"]);
    assert_eq!(
        coordinator
            .edit_draft(
                request_id,
                written.project.project.revision,
                edit.clone(),
                edit_at,
            )
            .expect("replay staged draft edit"),
        edited
    );
    let mut changed_edit = edit;
    changed_edit.content = "Different".into();
    assert!(matches!(
        coordinator.edit_draft(
            request_id,
            written.project.project.revision,
            changed_edit,
            edit_at,
        ),
        Err(crate::StagedLorebookAdmissionError::Repository(
            lettuce_creation::StagedLorebookRepositoryError::Conflict
        ))
    ));
    let approval_at = TimestampMillis::new(NOW.get() + 15);
    let approved = coordinator
        .set_draft_approved(
            request_id,
            edited.project.revision,
            plan_id,
            true,
            approval_at,
        )
        .expect("approve staged draft");
    assert_eq!(
        approved.project.drafts[0].status,
        lettuce_creation::StagedLorebookDraftStatus::Approved
    );
    assert_eq!(
        coordinator
            .set_draft_approved(
                request_id,
                edited.project.revision,
                plan_id,
                true,
                approval_at,
            )
            .expect("replay staged draft approval"),
        approved
    );
    let unapproved = coordinator
        .set_draft_approved(
            request_id,
            approved.project.revision,
            plan_id,
            false,
            TimestampMillis::new(NOW.get() + 16),
        )
        .expect("unapprove staged draft");
    assert_eq!(
        unapproved.project.drafts[0].status,
        lettuce_creation::StagedLorebookDraftStatus::Drafted
    );

    let refine_prompt_id = BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(TimestampMillis::new(NOW.get() + 17))
        .expect("prompt ids")
        .get(BuiltInPromptId::LorebookGeneratorRefine);
    let refine_prompt = PromptRepository::get(&database, refine_prompt_id)
        .expect("refine prompt")
        .expect("refine prompt exists");
    let refine_request_id = RequestId::new();
    let refine_request = crate::StagedLorebookRefineRequest {
        request_id: refine_request_id,
        project_request_id: request_id,
        plan_id,
        feedback: "  Make it more precise.  ".into(),
        profile: profile.clone(),
        prompt: &refine_prompt,
        now: TimestampMillis::new(NOW.get() + 17),
    };
    let admitted_refine = writer
        .prepare_and_admit_configured_refinement(
            crate::StagedLorebookConfiguredRefineRequest {
                request_id: refine_request.request_id,
                project_request_id: refine_request.project_request_id,
                plan_id: refine_request.plan_id,
                feedback: refine_request.feedback.clone(),
                overrides: Default::default(),
                safety_policy: SafetyContext::Standard,
                now: refine_request.now,
            },
            &writer_builtins,
        )
        .expect("admit staged refinement");
    assert!(admitted_refine.created);
    let settings = GlobalSettingsStore::load(&database).expect("settings before refinement replay");
    let mut changed_settings = settings.settings;
    changed_settings
        .lorebook_generator
        .selection
        .refine_prompt_id = Some(lettuce_types::PromptDocumentId::new());
    GlobalSettingsStore::save(
        &database,
        changed_settings,
        settings.default_model_profile_id,
        settings.revision,
    )
    .expect("change live refinement prompt");
    let mut replay_refine = crate::StagedLorebookConfiguredRefineRequest {
        request_id: refine_request.request_id,
        project_request_id: refine_request.project_request_id,
        plan_id: refine_request.plan_id,
        feedback: refine_request.feedback.clone(),
        overrides: Default::default(),
        safety_policy: SafetyContext::Standard,
        now: refine_request.now,
    };
    let replay = writer
        .prepare_and_admit_configured_refinement(replay_refine.clone(), &writer_builtins)
        .expect("replay ignores missing live prompt");
    assert!(!replay.created);
    assert_eq!(replay.run, admitted_refine.run);
    replay_refine.feedback = "different instruction".into();
    assert!(matches!(
        writer.prepare_and_admit_configured_refinement(replay_refine, &writer_builtins),
        Err(crate::StagedLorebookWriterAdmissionError::Run(
            lettuce_creation::StagedLorebookWriterRunRepositoryError::Conflict
        ))
    ));
    assert_eq!(admitted_refine.run.project_revision, Revision::new(9));
    assert_eq!(
        admitted_refine
            .run
            .refinement
            .as_ref()
            .map(|refinement| refinement.feedback.as_str()),
        Some("Make it more precise.")
    );
    assert_eq!(
        admitted_refine.run.prompt_values.entry_title,
        "  Manual title  "
    );
    assert_eq!(
        admitted_refine.run.prompt_values.entry_content,
        "  Manual content  "
    );
    assert_eq!(
        admitted_refine.run.prompt_values.entry_keywords,
        "harbour, key"
    );
    assert_eq!(
        admitted_refine.run.prompt_values.entry_always_active,
        "false"
    );
    assert_eq!(
        admitted_refine.run.prompt_values.none_marker.as_deref(),
        Some("(none)")
    );
    let mut keywordless = admitted_refine.run.clone();
    keywordless
        .refinement
        .as_mut()
        .expect("refinement")
        .base_draft
        .keywords
        .clear();
    keywordless.prompt_values.entry_keywords = "(none)".into();
    keywordless.validate().expect("keywordless refinement");
    keywordless.prompt_values.entry_keywords = "harbour, key".into();
    assert!(keywordless.validate().is_err());
    keywordless.prompt_values.entry_keywords = String::new();
    keywordless.prompt_values.none_marker = Some(String::new());
    keywordless.validate().expect("blank filler refinement");
    keywordless.prompt_values.none_marker = None;
    assert!(keywordless.validate().is_err());
    keywordless.prompt_values.entry_keywords = "(none)".into();
    keywordless
        .validate()
        .expect("refinement stored before the filler was recorded");
    assert!(
        !writer
            .prepare_and_admit_refinement(refine_request.clone())
            .expect("replay staged refinement")
            .created
    );
    let mut changed_refine = refine_request.clone();
    changed_refine.feedback = "Different".into();
    assert!(matches!(
        writer.prepare_and_admit_refinement(changed_refine),
        Err(crate::StagedLorebookWriterAdmissionError::Run(
            lettuce_creation::StagedLorebookWriterRunRepositoryError::Conflict
        ))
    ));

    let refine_inference = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([InferenceOutcome {
            provider_response_id: Some("gen-refine".into()),
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts: Vec::new(),
                tool_calls: vec![ProposedToolCall {
                    provider_call_id: Some("staged-refine".into()),
                    name: lettuce_creation::STAGED_LOREBOOK_WRITER_TOOL_NAME.into(),
                    arguments: serde_json::json!({
                        "title": " Precise title ",
                        "keywords": [" harbour ", "fact"],
                        "content": " Precise revised content. ",
                        "alwaysActive": true
                    }),
                    raw_arguments: None,
                    provider_replay: None,
                }],
                provider_replay: None,
                media: Vec::new(),
            }],
            usage: Some(InferenceUsage {
                image_tokens: None,
                audio_tokens: None,
                total_tokens: None,
                provider_reported_cost: None,
                cache_write_tokens: None,
                web_search_requests: None,
                cached_input_tokens: None,
                reasoning_tokens: None,
                input_tokens: 40,
                output_tokens: 12,
            }),
            finish_reason: lettuce_conversations::FinishReason::Stop,
            provider_finish_reason: Some("tool_calls".into()),
            provider_request_id: Some("staged-refine-request".into()),
            warning_codes: Vec::new(),
        }])),
        requests: Mutex::new(Vec::new()),
    };
    let refine_work = writer_dispatcher
        .claim(
            refine_request_id,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 18),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .expect("claim staged refinement")
        .expect("staged refinement work");
    let refine_executor = crate::StagedLorebookWriterExecutionCoordinator::new(
        &database,
        &database,
        &refine_inference,
    );
    let refined = refine_executor
        .run(
            refine_request_id,
            &edited_live_prompt,
            &refine_work.handle,
            None,
            TimestampMillis::new(NOW.get() + 19),
        )
        .await
        .expect("execute staged refinement");
    assert_evidence(&database, refine_work.handle.id(), "gen-refine", 40);
    assert_eq!(refined.project.project.revision, Revision::new(10));
    assert_eq!(refined.project.project.drafts[0].title, "Precise title");
    assert_eq!(
        refined.project.project.drafts[0].content,
        "Precise revised content."
    );
    assert_eq!(refined.project.project.drafts[0].revisions.len(), 1);
    assert_eq!(
        refined.project.project.drafts[0].revisions[0].feedback,
        "Make it more precise."
    );
    assert_eq!(
        refined.project.project.drafts[0].revisions[0].content,
        "Precise revised content."
    );
    assert_eq!(
        refined.project.project.drafts[0].revisions[0].timestamp,
        TimestampMillis::new(NOW.get() + 19)
    );
    let mut changed_refine_prompt = refine_prompt.clone();
    changed_refine_prompt.revision = refine_prompt
        .revision
        .next()
        .expect("next refine prompt revision");
    let refine_replay = refine_executor
        .run(
            refine_request_id,
            &changed_refine_prompt,
            &refine_work.handle,
            None,
            TimestampMillis::new(NOW.get() + 20),
        )
        .await
        .expect("replay staged refinement");
    assert!(refine_replay.replayed);
    assert_evidence(&database, refine_work.handle.id(), "gen-refine", 40);
    assert_eq!(refine_replay.project, refined.project);
    {
        let refine_requests = refine_inference.requests.lock().expect("refine requests");
        assert_eq!(refine_requests.len(), 1);
        let refine_text = refine_requests[0]
            .context
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match part {
                ProviderContextPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(refine_text.contains("  Manual title  "));
        assert!(refine_text.contains("Make it more precise."));
        assert!(refine_text.contains("Call write_lorebook_entry now with the revised entry."));
    }
    let mut changed_refined_draft = refined.project.project.drafts[0].clone();
    changed_refined_draft.content = "Changed after settlement".into();
    changed_refined_draft.revisions[0].content = changed_refined_draft.content.clone();
    assert!(matches!(
        lettuce_creation::StagedLorebookRepository::settle_staged_lorebook_refinement(
            &database,
            request_id,
            Revision::new(9),
            changed_refined_draft,
            TimestampMillis::new(NOW.get() + 19),
        ),
        Err(lettuce_creation::StagedLorebookRepositoryError::Conflict)
    ));
    writer_dispatcher
        .settle(
            refine_work,
            Ok(refined.clone()),
            CancellationReason::User,
            TimestampMillis::new(NOW.get() + 20),
        )
        .expect("settle completed refinement job");
    let coherence_at = TimestampMillis::new(NOW.get() + 21);
    let mut failed_refine_request = refine_request.clone();
    failed_refine_request.request_id = RequestId::new();
    failed_refine_request.now = TimestampMillis::new(NOW.get() + 20);
    let failed_refine = writer
        .prepare_and_admit_refinement(failed_refine_request)
        .expect("admit failing refinement");
    let failed_refine_work = writer_dispatcher
        .claim(
            failed_refine.run.request_id,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 20),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .expect("claim failing refinement")
        .expect("refinement work");
    let failed_refine_at = failed_refine_work.job.updated_at;
    assert!(matches!(writer_dispatcher.settle(
        failed_refine_work, Err(crate::StagedLorebookWriterExecutionError::InvalidResponse { reason: "simulated failure".to_owned() }),
        CancellationReason::User, failed_refine_at,
    ).expect("settle failed refinement"), crate::StagedLorebookWriterSettledWork::Failed { ref job, .. } if job.state == JobState::Failed));
    assert_eq!(
        lettuce_creation::StagedLorebookRepository::load_staged_lorebook(&database, request_id)
            .expect("retained refined project"),
        refined.project
    );
    let proposals = vec![
        lettuce_creation::StagedLorebookCoherenceChange::MergeKeys {
            id: "change_0".into(),
            plan_id,
            remove_keys: vec!["fact".into()],
            reason: "duplicate".into(),
        },
        lettuce_creation::StagedLorebookCoherenceChange::ToggleAlwaysActive {
            id: "change_1".into(),
            plan_id,
            new_value: false,
            reason: "not global".into(),
        },
    ];
    let reviewing = coordinator
        .submit_coherence(
            request_id,
            refined.project.project.revision,
            proposals.clone(),
            coherence_at,
        )
        .expect("submit coherence proposals");
    assert_eq!(
        reviewing.project.stage,
        lettuce_creation::StagedLorebookStage::CoherenceReview
    );
    assert_eq!(
        coordinator
            .submit_coherence(
                request_id,
                refined.project.project.revision,
                proposals.clone(),
                coherence_at,
            )
            .expect("replay coherence proposals"),
        reviewing
    );
    let applied_at = TimestampMillis::new(NOW.get() + 22);
    let accepted = vec!["change_1".to_owned()];
    let coherence_applied = coordinator
        .apply_coherence(
            request_id,
            reviewing.project.revision,
            accepted.clone(),
            applied_at,
        )
        .expect("apply selected coherence changes");
    assert_eq!(
        coherence_applied.project.stage,
        lettuce_creation::StagedLorebookStage::DraftsReady
    );
    assert!(!coherence_applied.project.drafts[0].always_active);
    assert_eq!(
        coherence_applied.project.drafts[0].keywords,
        ["harbour", "fact"]
    );
    assert_eq!(
        coordinator
            .apply_coherence(request_id, reviewing.project.revision, accepted, applied_at,)
            .expect("replay coherence application"),
        coherence_applied
    );
    assert!(matches!(
        coordinator.apply_coherence(
            request_id,
            reviewing.project.revision,
            vec!["change_0".into()],
            applied_at,
        ),
        Err(crate::StagedLorebookAdmissionError::Repository(
            lettuce_creation::StagedLorebookRepositoryError::Conflict
        ))
    ));

    let coherence_prompt_id = BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(TimestampMillis::new(NOW.get() + 23))
        .expect("prompt ids")
        .get(BuiltInPromptId::LorebookGeneratorCoherence);
    let coherence_prompt = PromptRepository::get(&database, coherence_prompt_id)
        .expect("coherence prompt")
        .expect("coherence prompt exists");
    let coherence_request_id = RequestId::new();
    let coherence_request = crate::StagedLorebookCoherenceRequest {
        request_id: coherence_request_id,
        project_request_id: request_id,
        profile: profile.clone(),
        prompt: &coherence_prompt,
        now: TimestampMillis::new(NOW.get() + 23),
    };
    let admitted_coherence = coordinator
        .admit_configured_coherence(
            crate::StagedLorebookConfiguredCoherenceRequest {
                request_id: coherence_request.request_id,
                project_request_id: coherence_request.project_request_id,
                overrides: Default::default(),
                safety_policy: SafetyContext::Standard,
                now: coherence_request.now,
            },
            &writer_builtins,
        )
        .expect("admit coherence inference");
    assert!(admitted_coherence.created);
    let settings = GlobalSettingsStore::load(&database).expect("settings before coherence replay");
    let mut changed_settings = settings.settings;
    changed_settings
        .lorebook_generator
        .selection
        .coherence_prompt_id = Some(lettuce_types::PromptDocumentId::new());
    GlobalSettingsStore::save(
        &database,
        changed_settings,
        settings.default_model_profile_id,
        settings.revision,
    )
    .expect("change live coherence prompt");
    let mut replay_coherence = crate::StagedLorebookConfiguredCoherenceRequest {
        request_id: coherence_request.request_id,
        project_request_id: coherence_request.project_request_id,
        overrides: Default::default(),
        safety_policy: SafetyContext::Standard,
        now: coherence_request.now,
    };
    let replay = coordinator
        .admit_configured_coherence(replay_coherence.clone(), &writer_builtins)
        .expect("coherence replay ignores missing live prompt");
    assert!(!replay.created);
    assert_eq!(replay.run, admitted_coherence.run);
    replay_coherence.overrides.coherence_prompt_id = Some(coherence_prompt_id);
    assert!(matches!(
        coordinator.admit_configured_coherence(replay_coherence, &writer_builtins),
        Err(crate::StagedLorebookAdmissionError::Repository(
            lettuce_creation::StagedLorebookRepositoryError::Conflict
        ))
    ));
    let coherence_run = admitted_coherence
        .run
        .coherence_runs
        .iter()
        .find(|run| run.request_id == coherence_request_id)
        .expect("coherence run");
    assert_eq!(coherence_run.project_revision, Revision::new(12));
    assert_eq!(
        coherence_run.drafted_entries,
        "Entry 1 (idx 0): \"Precise title\"\nKeys: harbour, fact\nAlwaysActive: false\nContent: Precise revised content."
    );
    assert!(
        !coordinator
            .admit_coherence(coherence_request)
            .expect("replay coherence admission")
            .created
    );
    let coherence_inference = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([InferenceOutcome {
            provider_response_id: Some("gen-coherence".into()),
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts: Vec::new(),
                tool_calls: vec![ProposedToolCall {
                    provider_call_id: Some("coherence-call".into()),
                    name: lettuce_creation::STAGED_LOREBOOK_COHERENCE_TOOL_NAME.into(),
                    arguments: serde_json::json!({"changes": [{
                        "kind": "toggleAlwaysActive",
                        "entryIdx": 0,
                        "newValue": true,
                        "reason": "overview"
                    }]}),
                    raw_arguments: None,
                    provider_replay: None,
                }],
                provider_replay: None,
                media: Vec::new(),
            }],
            usage: Some(InferenceUsage {
                image_tokens: None,
                audio_tokens: None,
                total_tokens: None,
                provider_reported_cost: None,
                cache_write_tokens: None,
                web_search_requests: None,
                cached_input_tokens: None,
                reasoning_tokens: None,
                input_tokens: 30,
                output_tokens: 10,
            }),
            finish_reason: lettuce_conversations::FinishReason::Stop,
            provider_finish_reason: Some("tool_calls".into()),
            provider_request_id: Some("coherence-request".into()),
            warning_codes: Vec::new(),
        }])),
        requests: Mutex::new(Vec::new()),
    };
    let coherence_dispatcher =
        crate::StagedLorebookCoherenceDispatchCoordinator::new(&database, &database);
    let coherence_work = coherence_dispatcher
        .claim(
            request_id,
            coherence_request_id,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 24),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .expect("claim coherence inference")
        .expect("coherence work");
    let coherence_executor =
        crate::StagedLorebookCoherenceExecutionCoordinator::new(&database, &coherence_inference);
    let coherence_result = coherence_executor
        .run(
            request_id,
            coherence_request_id,
            &edited_live_prompt,
            &coherence_work.handle,
            None,
            TimestampMillis::new(NOW.get() + 25),
        )
        .await
        .expect("execute coherence inference");
    assert!(!coherence_result.replayed);
    assert_eq!(coherence_result.run.project.revision, Revision::new(13));
    assert_eq!(coherence_result.run.project.coherence_proposals.len(), 1);
    let mut changed_coherence_prompt = coherence_prompt.clone();
    changed_coherence_prompt.revision = coherence_prompt
        .revision
        .next()
        .expect("next coherence prompt revision");
    let coherence_replay = coherence_executor
        .run(
            request_id,
            coherence_request_id,
            &changed_coherence_prompt,
            &coherence_work.handle,
            None,
            TimestampMillis::new(NOW.get() + 26),
        )
        .await
        .expect("replay coherence inference");
    assert!(coherence_replay.replayed);
    assert_evidence(&database, coherence_work.handle.id(), "gen-coherence", 30);
    assert_eq!(coherence_replay.run, coherence_result.run);
    {
        let requests = coherence_inference.requests.lock().expect("requests");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].profile.tool_policy, ToolPolicy::Required);
        let text = requests[0]
            .context
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match part {
                ProviderContextPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Entry 1 (idx 0): \"Precise title\""));
        assert!(text.contains("Call propose_coherence_changes now with the list of changes."));
    }
    assert!(matches!(
        coherence_dispatcher
            .settle(
                coherence_work,
                Ok(coherence_result),
                CancellationReason::User,
                TimestampMillis::new(NOW.get() + 26),
            )
            .expect("settle coherence job"),
        crate::StagedLorebookCoherenceSettledWork::Succeeded { ref job, .. }
            if job.state == JobState::Succeeded
    ));

    let reviewed = coordinator
        .apply_coherence(
            request_id,
            Revision::new(13),
            vec!["change_0".into()],
            TimestampMillis::new(NOW.get() + 27),
        )
        .expect("finish coherence review");
    let accepted = coordinator
        .set_draft_approved(
            request_id,
            reviewed.project.revision,
            reviewed.project.drafts[0].plan_id,
            true,
            TimestampMillis::new(NOW.get() + 28),
        )
        .expect("approve final draft");
    let destination = lettuce_types::LorebookId::new();
    let commit = lettuce_creation::StagedLorebookCommitRequest {
        project_request_id: request_id,
        expected_project_revision: accepted.project.revision,
        target: lettuce_creation::StagedLorebookCommitTarget::New {
            id: destination,
            name: Some("  ".into()),
        },
        now: TimestampMillis::new(NOW.get() + 29),
    };
    let receipt = coordinator
        .commit(commit.clone())
        .expect("commit staged book");
    assert_eq!(
        receipt.created_entry_ids,
        vec![accepted.project.drafts[0].plan_id]
    );
    assert_eq!(
        coordinator
            .commit(commit.clone())
            .expect("replay final commit"),
        receipt
    );
    let book = lettuce_context::LorebookRepository::get(&database, destination)
        .expect("staged commit fixture")
        .expect("staged commit fixture");
    assert_eq!(book.book.name, "Harbour Canon");
    assert_eq!(book.entries.len(), 1);
    assert_eq!(book.entries[0].content, accepted.project.drafts[0].content);
    assert_eq!(
        book.entries[0].keywords,
        accepted.project.drafts[0].keywords
    );
    assert!(book.entries[0].enabled);
    assert!(!book.entries[0].case_sensitive);
    assert_eq!(book.entries[0].priority, 0);
    assert_eq!(book.entries[0].ordinal, 0);
    let mut changed_commit = commit;
    changed_commit.now = TimestampMillis::new(NOW.get() + 30);
    assert!(coordinator.commit(changed_commit).is_err());
    let committed =
        lettuce_creation::StagedLorebookRepository::load_staged_lorebook(&database, request_id)
            .expect("staged commit fixture");
    assert_eq!(
        committed.project.stage,
        lettuce_creation::StagedLorebookStage::Committed
    );

    for case in ["collision", "new", "existing"] {
        use lettuce_creation::{StagedLorebookCommitTarget, StagedLorebookRepository};
        let at = TimestampMillis::new(NOW.get() + 100);
        let mut input = make_request();
        input.request_id = RequestId::new();
        input.project_id = lettuce_types::CreationWorkflowId::new();
        let id = input.request_id;
        coordinator.admit(input).expect("staged commit fixture");
        let planning = coordinator
            .start_planning(id, Revision::INITIAL, at)
            .expect("staged commit fixture");
        let plans: Vec<_> = (0..3)
            .map(|index| lettuce_creation::StagedLorebookEntryPlan {
                id: if case == "collision" && index == 0 {
                    receipt.created_entry_ids[0]
                } else {
                    lettuce_types::LorebookEntryId::new()
                },
                ordinal: index,
                title: format!("Entry {index}"),
                category: "place".into(),
                proposed_keys: vec!["harbour".into()],
                rationale: "world context".into(),
                source_refs: Vec::new(),
            })
            .collect();
        let outline = database
            .submit_staged_lorebook_outline(id, planning.project.revision, plans, at)
            .expect("staged commit fixture");
        let mut run = coordinator
            .approve_outline(id, outline.project.revision, at)
            .expect("staged commit fixture");
        for index in 0..3 {
            run = coordinator
                .edit_draft(
                    id,
                    run.project.revision,
                    lettuce_creation::StagedLorebookDraftEdit {
                        plan_id: run.project.drafts[index].plan_id,
                        title: if index == 1 {
                            " ".into()
                        } else {
                            " Kept title ".into()
                        },
                        content: if index == 1 {
                            " ".into()
                        } else {
                            " Kept content ".into()
                        },
                        keywords: vec!["harbour".into()],
                        always_active: true,
                    },
                    at,
                )
                .expect("staged commit fixture");
            if index != 2 {
                run = coordinator
                    .set_draft_approved(
                        id,
                        run.project.revision,
                        run.project.drafts[index].plan_id,
                        true,
                        at,
                    )
                    .expect("staged commit fixture");
            }
        }
        run = database
            .start_staged_lorebook_draft_batch(id, run.project.revision, None, at)
            .expect("staged commit fixture");
        let target_id = if case == "existing" {
            destination
        } else {
            lettuce_types::LorebookId::new()
        };
        let request = lettuce_creation::StagedLorebookCommitRequest {
            project_request_id: id,
            expected_project_revision: run.project.revision,
            target: if case == "existing" {
                StagedLorebookCommitTarget::Existing {
                    id: target_id,
                    expected_revision: Revision::INITIAL,
                }
            } else {
                StagedLorebookCommitTarget::New {
                    id: target_id,
                    name: Some(" Override name ".into()),
                }
            },
            now: at,
        };
        if case == "collision" {
            assert!(coordinator.commit(request).is_err());
            assert!(
                lettuce_context::LorebookRepository::get(&database, target_id)
                    .expect("staged commit fixture")
                    .is_none(),
                "book insert rolls back when an entry ID already exists"
            );
            assert_eq!(
                database
                    .load_staged_lorebook(id)
                    .expect("staged commit fixture"),
                run
            );
            let cancelled = coordinator
                .cancel(id, run.project.revision, at)
                .expect("cancel reviewed project");
            assert_eq!(cancelled.project.drafts, run.project.drafts);
            assert_eq!(cancelled.project.outline, run.project.outline);
            assert_eq!(
                cancelled.project.stage,
                lettuce_creation::StagedLorebookStage::Cancelled
            );
            assert_eq!(
                coordinator
                    .cancel(id, run.project.revision, at)
                    .expect("replay cancellation"),
                cancelled
            );
            assert_eq!(
                lettuce_jobs::JobStore::get(&database, run.job_id)
                    .expect("cancelled job")
                    .expect("job exists")
                    .state,
                JobState::Cancelled
            );
            assert!(
                coordinator
                    .start_planning(id, cancelled.project.revision, at)
                    .is_err()
            );
            continue;
        }
        if case == "existing" {
            let mut stale = request.clone();
            stale.target = StagedLorebookCommitTarget::Existing {
                id: target_id,
                expected_revision: Revision::new(9),
            };
            assert!(coordinator.commit(stale).is_err());
        }
        let saved = coordinator
            .commit(request.clone())
            .expect("staged commit fixture");
        assert_eq!(
            saved.created_entry_ids,
            vec![run.project.drafts[0].plan_id, run.project.drafts[2].plan_id]
        );
        assert_eq!(
            coordinator.commit(request).expect("staged commit fixture"),
            saved
        );
        let details = lettuce_context::LorebookRepository::get(&database, target_id)
            .expect("staged commit fixture")
            .expect("staged commit fixture");
        let entry = details.entries.last().expect("staged commit fixture");
        assert_eq!(entry.title, " Kept title ");
        assert_eq!(entry.content, " Kept content ");
        assert!(entry.always_active);
        assert_eq!(entry.ordinal, u32::from(case == "existing") + 1);
        if case == "existing" {
            assert_eq!(details.entries[0], book.entries[0]);
            assert_eq!(details.book.name, book.book.name);
            assert_eq!(details.book.revision, Revision::new(2));
        } else {
            assert_eq!(details.book.name, "Override name");
        }
    }

    let mut editable_input = make_request();
    let mut retry_input = make_request();
    retry_input.request_id = RequestId::new();
    retry_input.project_id = lettuce_types::CreationWorkflowId::new();
    let retry_project_id = retry_input.request_id;
    coordinator
        .admit(retry_input)
        .expect("admit planner retry fixture");
    coordinator
        .start_planning(
            retry_project_id,
            Revision::INITIAL,
            TimestampMillis::new(NOW.get() + 499),
        )
        .expect("start retry fixture");
    let at = TimestampMillis::new(NOW.get() + 500);
    let work = dispatcher
        .claim(
            retry_project_id,
            WorkerId::new(),
            at,
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .expect("claim invalid planner")
        .expect("invalid planner work");
    let at = work.job.updated_at;
    let invalid_inference = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([InferenceOutcome {
            provider_response_id: Some("gen-invalid-planner".into()),
            candidates: Vec::new(),
            usage: Some(InferenceUsage {
                image_tokens: None,
                audio_tokens: None,
                total_tokens: None,
                input_tokens: 6,
                output_tokens: 1,
                cached_input_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
                web_search_requests: None,
                provider_reported_cost: None,
            }),
            finish_reason: lettuce_conversations::FinishReason::Stop,
            provider_finish_reason: None,
            provider_request_id: None,
            warning_codes: Vec::new(),
        }])),
        requests: Mutex::new(Vec::new()),
    };
    let invalid_result =
        crate::StagedLorebookPlannerExecutionCoordinator::new(&database, &invalid_inference)
            .run(retry_project_id, &prompt, &work.handle, None, at)
            .await;
    assert!(matches!(
        invalid_result,
        Err(crate::StagedLorebookPlannerExecutionError::InvalidResponse { .. })
    ));
    let old_job_id = work.job.id;
    assert_evidence(&database, old_job_id, "gen-invalid-planner", 6);
    dispatcher
        .settle(work, invalid_result, CancellationReason::User, at)
        .expect("fail invalid planner");
    let failed_run = lettuce_creation::StagedLorebookRepository::load_staged_lorebook(
        &database,
        retry_project_id,
    )
    .expect("failed planner checkpoint");
    let retry_id = RequestId::new();
    let retried = coordinator
        .retry_planner(retry_project_id, retry_id, failed_run.project.revision, at)
        .expect("retry invalid planner");
    assert_ne!(retried.job_id, old_job_id);
    assert!(retried.planner_attempt.is_none());
    assert_eq!(
        retried.planner_retries[0].previous_attempt,
        failed_run.planner_attempt
    );
    assert_eq!(retried.planner_retries[0].previous_job_id, old_job_id);
    assert_eq!(
        coordinator
            .retry_planner(retry_project_id, retry_id, failed_run.project.revision, at)
            .expect("replay retry admission"),
        retried
    );
    assert!(
        coordinator
            .retry_planner(
                retry_project_id,
                RequestId::new(),
                retried.project.revision,
                at
            )
            .is_err(),
        "active retry cannot be replaced"
    );
    let retry_inference = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([InferenceOutcome {
            provider_response_id: None,
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts: Vec::new(),
                provider_replay: None,
                tool_calls: vec![ProposedToolCall {
                    provider_call_id: Some("retry-outline".into()),
                    name: lettuce_creation::STAGED_LOREBOOK_PLANNER_TOOL_NAME.into(),
                    arguments: serde_json::json!({"entries": [{"title": "Harbour", "category": "place", "proposedKeys": ["harbour"], "rationale": "world", "sourceRefs": ["src_01"]}]}),
                    raw_arguments: None,
                    provider_replay: None,
                }],
                media: Vec::new(),
            }],
            usage: None,
            finish_reason: lettuce_conversations::FinishReason::Stop,
            provider_finish_reason: None,
            provider_request_id: None,
            warning_codes: Vec::new(),
        }])),
        requests: Mutex::new(Vec::new()),
    };
    let retry_work = dispatcher
        .claim(
            retry_project_id,
            WorkerId::new(),
            at,
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .expect("claim retry")
        .expect("retry work");
    let retry_executor =
        crate::StagedLorebookPlannerExecutionCoordinator::new(&database, &retry_inference);
    let success = retry_executor
        .run(
            retry_project_id,
            &prompt,
            &retry_work.handle,
            None,
            retry_work.job.updated_at,
        )
        .await
        .expect("successful planner retry");
    assert_eq!(
        success.run.project.stage,
        lettuce_creation::StagedLorebookStage::AwaitingOutlineApproval
    );
    assert!(
        retry_executor
            .run(
                retry_project_id,
                &prompt,
                &retry_work.handle,
                None,
                retry_work.job.updated_at
            )
            .await
            .expect("replay retry result")
            .replayed
    );
    assert_eq!(retry_inference.requests.lock().expect("requests").len(), 1);
    assert!(
        coordinator
            .retry_planner(
                retry_project_id,
                RequestId::new(),
                success.run.project.revision,
                retry_work.job.updated_at
            )
            .is_err()
    );
    let settlement_at = retry_work.job.updated_at;
    dispatcher
        .settle(
            retry_work,
            Ok(success),
            CancellationReason::User,
            settlement_at,
        )
        .expect("settle successful retry");

    editable_input.request_id = RequestId::new();
    editable_input.project_id = lettuce_types::CreationWorkflowId::new();
    let editable_id = editable_input.request_id;
    coordinator
        .admit(editable_input)
        .expect("admit editable outline");
    let edit_at = TimestampMillis::new(NOW.get() + 150);
    coordinator
        .start_planning(editable_id, Revision::INITIAL, edit_at)
        .expect("start editable outline");
    let plans: Vec<_> = (0..3)
        .map(|ordinal| lettuce_creation::StagedLorebookEntryPlan {
            id: lettuce_types::LorebookEntryId::new(),
            ordinal,
            title: format!("Plan {ordinal}"),
            category: "place".into(),
            proposed_keys: vec!["harbour".into()],
            rationale: String::new(),
            source_refs: vec!["src_01".into()],
        })
        .collect();
    let original = lettuce_creation::StagedLorebookRepository::submit_staged_lorebook_outline(
        &database,
        editable_id,
        Revision::new(2),
        plans.clone(),
        edit_at,
    )
    .expect("submit editable outline");
    let mut edited_plans = vec![plans[2].clone(), plans[0].clone()];
    edited_plans[1].title = "Edited harbour".into();
    let mut added = plans[1].clone();
    added.id = lettuce_types::LorebookEntryId::new();
    added.title = "New place".into();
    edited_plans.push(added);
    let edited = coordinator
        .edit_outline(
            editable_id,
            original.project.revision,
            edited_plans.clone(),
            edit_at,
        )
        .expect("edit and reorder outline");
    assert_eq!(
        edited
            .project
            .outline
            .iter()
            .map(|plan| plan.ordinal)
            .collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    assert_eq!(edited.project.outline[0].id, plans[2].id);
    assert_eq!(edited.planner_attempt, original.planner_attempt);
    assert_eq!(
        coordinator
            .edit_outline(
                editable_id,
                original.project.revision,
                edited_plans.clone(),
                edit_at
            )
            .expect("replay outline edit"),
        edited
    );
    assert!(
        coordinator
            .edit_outline(editable_id, original.project.revision, plans, edit_at)
            .is_err()
    );
    let mut untitled = edited_plans.clone();
    untitled[0].title = String::new();
    assert!(
        coordinator
            .edit_outline(editable_id, edited.project.revision, untitled, edit_at)
            .is_err()
    );
    let approved = coordinator
        .approve_outline(editable_id, edited.project.revision, edit_at)
        .expect("approve edited outline");
    assert_eq!(
        approved
            .project
            .drafts
            .iter()
            .map(|draft| draft.plan_id)
            .collect::<Vec<_>>(),
        edited
            .project
            .outline
            .iter()
            .map(|plan| plan.id)
            .collect::<Vec<_>>()
    );
    assert_eq!(approved.project.drafts[1].title, "Edited harbour");
    assert!(
        coordinator
            .edit_outline(
                editable_id,
                approved.project.revision,
                edited_plans,
                edit_at
            )
            .is_err()
    );

    let batch_coordinator =
        crate::StagedLorebookWriterCoordinator::new(&database, &database, &database);
    let first_batch = batch_coordinator
        .start_batch(
            editable_id,
            approved.project.revision,
            profile.clone(),
            &writer_prompt,
            TimestampMillis::new(NOW.get() + 151),
        )
        .expect("start multi-entry batch");
    let successful = &first_batch.writers[0].run;
    let complete_draft = lettuce_creation::StagedLorebookEntryDraft {
        plan_id: successful.plan_id,
        title: "Completed".into(),
        content: "Complete content".into(),
        keywords: vec![],
        always_active: false,
        status: lettuce_creation::StagedLorebookDraftStatus::Drafted,
        revisions: vec![],
    };
    let partial = lettuce_creation::StagedLorebookRepository::settle_staged_lorebook_draft(
        &database,
        editable_id,
        successful.project_revision,
        complete_draft.clone(),
        TimestampMillis::new(NOW.get() + 152),
    )
    .expect("complete first entry");
    let resumed = batch_coordinator
        .start_batch(
            editable_id,
            partial.project.revision,
            profile.clone(),
            &writer_prompt,
            TimestampMillis::new(NOW.get() + 153),
        )
        .expect("resume partial batch");
    assert_eq!(resumed.writers.len(), 2);
    assert!(resumed.writers.iter().all(|writer| !writer.created));
    assert_eq!(resumed.writers[0].run, first_batch.writers[1].run);
    for writer in &resumed.writers {
        let work = writer_dispatcher
            .claim(
                writer.run.request_id,
                WorkerId::new(),
                TimestampMillis::new(NOW.get() + 154),
                Duration::from_secs(30),
                &ResourceAvailability::all(),
            )
            .expect("claim failing writer")
            .expect("failing work");
        assert!(
            matches!(writer_dispatcher.settle(work, Err(crate::StagedLorebookWriterExecutionError::InvalidResponse { reason: "simulated failure".to_owned() }), CancellationReason::User, TimestampMillis::new(NOW.get() + 154)).expect("settle failed writer"),
            crate::StagedLorebookWriterSettledWork::Failed { ref job, .. } if job.state == JobState::Failed)
        );
    }
    let failed =
        lettuce_creation::StagedLorebookRepository::load_staged_lorebook(&database, editable_id)
            .expect("load failed batch");
    assert!(matches!(
        batch_coordinator.start_batch(
            editable_id,
            approved.project.revision,
            profile.clone(),
            &writer_prompt,
            TimestampMillis::new(NOW.get() + 155),
        ),
        Err(crate::StagedLorebookWriterAdmissionError::Project(
            lettuce_creation::StagedLorebookRepositoryError::Conflict
        ))
    ));
    assert_eq!(
        lettuce_creation::StagedLorebookRepository::load_staged_lorebook(&database, editable_id)
            .expect("stale batch request leaves project unchanged"),
        failed
    );
    let retry = batch_coordinator
        .start_batch(
            editable_id,
            failed.project.revision,
            profile.clone(),
            &writer_prompt,
            failed
                .project
                .updated_at
                .max(TimestampMillis::new(NOW.get() + 155)),
        )
        .expect("retry failed batch");
    assert_eq!(retry.writers.len(), 2);
    assert!(retry.writers.iter().all(|writer| writer.created));
    assert_ne!(
        retry.writers[0].run.request_id,
        resumed.writers[0].run.request_id
    );
    assert_ne!(retry.writers[0].job.id, resumed.writers[0].job.id);
    assert!(
        lettuce_creation::StagedLorebookRepository::fail_staged_lorebook_draft(
            &database,
            editable_id,
            resumed.writers[0].run.plan_id,
            resumed.writers[0].run.project_revision,
            retry.project.project.updated_at,
        )
        .is_err(),
        "old batch failure cannot fail the new retry"
    );
    assert_eq!(
        lettuce_creation::StagedLorebookRepository::load_staged_lorebook(&database, editable_id)
            .expect("unchanged retry batch"),
        retry.project
    );
    assert_eq!(retry.project.project.drafts[0], complete_draft);
    struct ConcurrentWriters {
        barrier: tokio::sync::Barrier,
        calls: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl InferencePort for ConcurrentWriters {
        async fn run(&self, _request: InferenceRequest) -> Result<InferenceOutcome, PortError> {
            let index = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.barrier.wait().await;
            if index == 0 {
                return Err(PortError::Empty);
            }
            Ok(InferenceOutcome {
                provider_response_id: None,
                candidates: vec![InferenceCandidate {
                    ordinal: 0,
                    parts: vec![],
                    tool_calls: vec![ProposedToolCall {
                        provider_call_id: Some("batch-writer".into()),
                        name: lettuce_creation::STAGED_LOREBOOK_WRITER_TOOL_NAME.into(),
                        arguments: serde_json::json!({"title":"Harbour", "content":"Harbour history", "keywords":["harbour"], "alwaysActive":false}),
                        raw_arguments: None,
                        provider_replay: None,
                    }],
                    provider_replay: None,
                    media: Vec::new(),
                }],
                usage: None,
                finish_reason: lettuce_conversations::FinishReason::Stop,
                provider_finish_reason: None,
                provider_request_id: None,
                warning_codes: vec![],
            })
        }
    }
    let concurrent = ConcurrentWriters {
        barrier: tokio::sync::Barrier::new(2),
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let denied = writer_dispatcher
        .run_batch(
            &retry,
            &concurrent,
            &writer_prompt,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 157),
            Duration::from_secs(30),
            &ResourceAvailability::none(),
        )
        .await;
    assert_eq!(denied.len(), 2);
    assert!(denied.iter().all(|outcome| matches!(outcome, Ok(None))));
    for writer in &retry.writers {
        assert_eq!(
            lettuce_jobs::JobStore::get(&database, writer.job.id)
                .expect("job")
                .expect("exists"),
            writer.job
        );
    }
    let mut duplicate = retry.clone();
    duplicate.writers[1] = duplicate.writers[0].clone();
    let rejected = writer_dispatcher
        .run_batch(
            &duplicate,
            &concurrent,
            &writer_prompt,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 157),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .await;
    assert!(matches!(
        rejected.as_slice(),
        [Err(
            crate::StagedLorebookWriterDispatchError::InvalidWork { .. }
        )]
    ));
    assert_eq!(
        concurrent.calls.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    let outcomes = tokio::time::timeout(
        Duration::from_secs(5),
        writer_dispatcher.run_batch(
            &retry,
            &concurrent,
            &writer_prompt,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 157),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        ),
    )
    .await
    .expect("writers must execute concurrently");
    assert_eq!(outcomes.len(), 2);
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(
                outcome,
                Ok(Some(
                    crate::StagedLorebookWriterSettledWork::Succeeded { .. }
                ))
            ))
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(
                outcome,
                Ok(Some(crate::StagedLorebookWriterSettledWork::Failed { .. }))
            ))
            .count(),
        1
    );
    let replay = writer_dispatcher
        .run_batch(
            &retry,
            &concurrent,
            &writer_prompt,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 158),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .await;
    assert!(replay.iter().all(|outcome| matches!(outcome, Ok(None))));
    assert_eq!(
        concurrent.calls.load(std::sync::atomic::Ordering::SeqCst),
        2
    );

    let batch_evidence = retry
        .writers
        .iter()
        .flat_map(|writer| {
            database
                .job_usage(writer.run.job_id)
                .expect("batch evidence")
        })
        .collect::<Vec<_>>();
    assert_eq!(batch_evidence.len(), 2);
    assert_eq!(
        batch_evidence
            .iter()
            .filter(|event| matches!(&event.result, Some(JobInferenceUsageResult::Failure { cancelled: false, snapshot }) if snapshot.operation_kind.as_deref() == Some("lorebook_entry_write") && snapshot.error_message.as_deref() == Some("conversation dependency returned no result")))
            .count(),
        1
    );
    assert_eq!(
        batch_evidence
            .iter()
            .filter(|event| matches!(event.result, Some(JobInferenceUsageResult::Response { .. })))
            .count(),
        1
    );

    let finished =
        lettuce_creation::StagedLorebookRepository::load_staged_lorebook(&database, editable_id)
            .expect("finished batch");
    let cancel_batch = batch_coordinator
        .start_batch(
            editable_id,
            finished.project.revision,
            profile.clone(),
            &writer_prompt,
            finished
                .project
                .updated_at
                .max(TimestampMillis::new(NOW.get() + 159)),
        )
        .expect("retry failed sibling");
    assert_eq!(cancel_batch.writers.len(), 1);
    let cancelled = coordinator
        .cancel(
            editable_id,
            cancel_batch.project.project.revision,
            cancel_batch
                .project
                .project
                .updated_at
                .max(TimestampMillis::new(NOW.get() + 160)),
        )
        .expect("cancel batch project");
    let results = writer_dispatcher
        .run_batch(
            &cancel_batch,
            &concurrent,
            &writer_prompt,
            WorkerId::new(),
            cancelled
                .project
                .updated_at
                .max(TimestampMillis::new(NOW.get() + 161)),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .await;
    assert!(matches!(results.as_slice(), [Ok(None)]));
    assert_eq!(
        lettuce_jobs::JobStore::get(&database, cancel_batch.writers[0].job.id)
            .expect("cancelled job")
            .expect("job exists")
            .state,
        JobState::Cancelled
    );
    assert_eq!(
        concurrent.calls.load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    assert_eq!(
        lettuce_creation::StagedLorebookRepository::load_staged_lorebook(&database, editable_id)
            .expect("cancelled project unchanged"),
        cancelled
    );

    let stale_draft = lettuce_creation::StagedLorebookEntryDraft {
        plan_id: resumed.writers[0].run.plan_id,
        ..complete_draft
    };
    assert!(
        lettuce_creation::StagedLorebookRepository::settle_staged_lorebook_draft(
            &database,
            editable_id,
            resumed.writers[0].run.project_revision,
            stale_draft,
            TimestampMillis::new(NOW.get() + 156)
        )
        .is_err()
    );

    let cancelled_request_id = RequestId::new();
    let mut cancelled_request = make_request();
    cancelled_request.request_id = cancelled_request_id;
    cancelled_request.project_id = lettuce_types::CreationWorkflowId::new();
    cancelled_request.now = TimestampMillis::new(NOW.get() + 11);
    coordinator
        .admit(cancelled_request)
        .expect("admit cancelled planner");
    coordinator
        .start_planning(
            cancelled_request_id,
            Revision::new(1),
            TimestampMillis::new(NOW.get() + 12),
        )
        .expect("start cancelled planner");
    let cancelled_work = dispatcher
        .claim(
            cancelled_request_id,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 13),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .expect("claim cancelled planner")
        .expect("cancelled planner work");
    let cancelled_project = coordinator
        .cancel(
            cancelled_request_id,
            Revision::new(2),
            TimestampMillis::new(NOW.get() + 14),
        )
        .expect("cancel claimed project");
    assert_eq!(
        cancelled_project.project.stage,
        lettuce_creation::StagedLorebookStage::Cancelled
    );
    assert!(
        coordinator
            .cancel(
                request_id,
                committed.project.revision,
                TimestampMillis::new(NOW.get() + 101)
            )
            .is_err(),
        "committed project cannot be cancelled"
    );
    let cancelled_inference = ScriptedInference {
        outcomes: Mutex::new(VecDeque::new()),
        requests: Mutex::new(Vec::new()),
    };
    let cancelled_executor =
        crate::StagedLorebookPlannerExecutionCoordinator::new(&database, &cancelled_inference);
    let cancelled = cancelled_executor
        .run(
            cancelled_request_id,
            &prompt,
            &cancelled_work.handle,
            None,
            TimestampMillis::new(NOW.get() + 14),
        )
        .await
        .expect_err("cancel before provider dispatch");
    assert!(matches!(
        dispatcher
            .settle(
                cancelled_work,
                Err(cancelled),
                CancellationReason::User,
                TimestampMillis::new(NOW.get() + 14),
            )
            .expect("settle cancelled planner"),
        crate::StagedLorebookPlannerSettledWork::Cancelled { ref job, .. }
            if job.state == JobState::Cancelled
    ));
    assert!(
        cancelled_inference
            .requests
            .lock()
            .expect("requests")
            .is_empty()
    );

    struct CancelDuringInference<'a> {
        database: &'a lettuce_database::Database,
        request_id: RequestId,
        at: TimestampMillis,
    }
    #[async_trait::async_trait]
    impl InferencePort for CancelDuringInference<'_> {
        async fn run(&self, _: InferenceRequest) -> Result<InferenceOutcome, PortError> {
            lettuce_creation::StagedLorebookRepository::cancel_staged_lorebook(
                self.database,
                self.request_id,
                Revision::new(2),
                self.at,
            )
            .expect("cancel while provider is running");
            Ok(InferenceOutcome {
                provider_response_id: Some("gen-cancelled-response".into()),
                candidates: Vec::new(),
                usage: Some(InferenceUsage {
                    image_tokens: None,
                    audio_tokens: None,
                    total_tokens: None,
                    input_tokens: 9,
                    output_tokens: 2,
                    cached_input_tokens: None,
                    cache_write_tokens: None,
                    reasoning_tokens: None,
                    web_search_requests: None,
                    provider_reported_cost: lettuce_conversations::ProviderReportedCost::new(0.01),
                }),
                finish_reason: lettuce_conversations::FinishReason::Stop,
                provider_finish_reason: None,
                provider_request_id: None,
                warning_codes: Vec::new(),
            })
        }
    }
    let mut input = make_request();
    input.request_id = RequestId::new();
    input.project_id = lettuce_types::CreationWorkflowId::new();
    let during_id = input.request_id;
    coordinator.admit(input).expect("admit cancellation race");
    coordinator
        .start_planning(
            during_id,
            Revision::INITIAL,
            TimestampMillis::new(NOW.get() + 200),
        )
        .expect("start cancellation race");
    let work = dispatcher
        .claim(
            during_id,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 201),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .expect("claim cancellation race")
        .expect("race work");
    let provider = CancelDuringInference {
        database: &database,
        request_id: during_id,
        at: TimestampMillis::new(NOW.get() + 202),
    };
    let result = crate::StagedLorebookPlannerExecutionCoordinator::new(&database, &provider)
        .run(
            during_id,
            &prompt,
            &work.handle,
            None,
            TimestampMillis::new(NOW.get() + 202),
        )
        .await;
    assert!(matches!(
        result,
        Err(crate::StagedLorebookPlannerExecutionError::Cancelled)
    ));
    assert!(matches!(
        dispatcher
            .settle(
                work,
                result,
                CancellationReason::User,
                TimestampMillis::new(NOW.get() + 203)
            )
            .expect("settle cancellation race"),
        crate::StagedLorebookPlannerSettledWork::Cancelled { .. }
    ));
    let retained =
        lettuce_creation::StagedLorebookRepository::load_staged_lorebook(&database, during_id)
            .expect("reload cancellation race");
    assert_evidence(&database, retained.job_id, "gen-cancelled-response", 9);
    assert!(retained.planner_attempt.is_none());
    assert!(retained.project.outline.is_empty());
    })
    .await;
}

#[tokio::test]
async fn lorebook_entry_preparation_loads_owned_sources_and_freezes_legacy_prompt_values() {
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "lorebook-entry-source");
    let mut stored_profile = ModelProfileRepository::get(&database, model_id)
        .expect("profile")
        .expect("profile exists");
    stored_profile.config.chat_parameters.temperature = None;
    let account = ProviderAccountRepository::get(&database, stored_profile.provider_account_id)
        .expect("account")
        .expect("account exists");
    let profile = ResolvedInferenceProfile {
        chat_profile: lettuce_models::resolve_chat_profile(
            &lettuce_models::ExpectedModelIdentity {
                model_profile_id: stored_profile.id,
                model_revision: stored_profile.revision,
                provider_account_id: account.id,
                provider_account_revision: account.revision,
                external_model_id: stored_profile.external_model_id.clone(),
                display_name: stored_profile.display_name.clone(),
                provider_protocol: account.protocol,
                model_kind: stored_profile.kind,
            },
            &stored_profile,
            &account,
            &lettuce_models::ChatParameterResolutionInput::default(),
            &lettuce_models::ChatRequirements::default(),
        )
        .expect("resolve profile"),
        tool_policy: ToolPolicy::Required,
        output_policy: OutputPolicy::Plain,
        safety_policy: SafetyContext::Standard,
        correlation_id: None,
    };
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.memory_policy = MemoryPolicy::Dynamic;
    });
    let first = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "lorebook-entry-source-first"), NOW)
        .expect("first launch")
        .value
        .conversation;
    let sent = ConversationRepository::begin_send(
        &database,
        &direct_send_command(
            &first,
            "lorebook-entry-source-first-send",
            "  We met by the harbour.  ",
        ),
        TimestampMillis::new(NOW.get() + 1),
    )
    .expect("first send");
    let selected_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    let second = ConversationLaunchPlanner::new(&database)
        .launch_direct(
            &request(character_id, "lorebook-entry-source-second"),
            TimestampMillis::new(NOW.get() + 2),
        )
        .expect("second launch")
        .value
        .conversation;
    let foreign = ConversationRepository::begin_send(
        &database,
        &direct_send_command(
            &second,
            "lorebook-entry-source-second-send",
            "Foreign message.",
        ),
        TimestampMillis::new(NOW.get() + 3),
    )
    .expect("second send");
    let foreign_message_id = match foreign.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        ref other => panic!("expected user-message input, got {other:?}"),
    };
    let first_space = MemoryRepository::get_for_branch(
        &database,
        first.id,
        lettuce_conversations::ConversationReader::get(&database, first.id)
            .expect("conversation branch")
            .conversation
            .active_branch_id,
    )
    .expect("first memory space")
    .expect("first memory space exists");
    let selected_memory_id = MemoryId::new();
    let memory_item = MemoryItem {
        id: selected_memory_id,
        short_id: lettuce_memory::MemoryShortId::derived(selected_memory_id),
        text: "  Ada keeps the brass harbour key.  ".into(),
        origin: lettuce_memory::MemoryOrigin::Model,
        category: Some(MemoryCategory::WorldDetail),
        source_message_id: Some(selected_message_id),
        source_role: Some(MessageRole::User),
        observed_at: Some(TimestampMillis::new(NOW.get() + 1)),
        observed_time_precision: Some("turn".into()),
        superseded_by: None,
        superseded_at: None,
        supersedes: Vec::new(),
        token_count: Some(8),
        is_cold: false,
        is_pinned: false,
        importance: Score::ZERO,
        persistence_importance: Score::ZERO,
        prompt_importance: Score::ZERO,
        volatility: Score::ZERO,
        access_count: 0,
        created_at: TimestampMillis::new(NOW.get() + 1),
        last_accessed_at: TimestampMillis::new(NOW.get() + 1),
    };
    let first_space = MemoryRepository::compare_and_apply(
        &database,
        MemoryChangeSet {
            space_id: first_space.id,
            expected_revision: first_space.revision,
            items: vec![memory_item],
        },
    )
    .expect("store selected memory");
    MemorySummaryRepository::compare_and_apply_summary(
        &database,
        MemorySummaryChange {
            expected_revision: first_space.revision,
            summary: MemorySummary {
                origin: lettuce_memory::MemoryOrigin::Model,
                branch_id: first.active_branch_id,
                space_id: first_space.id,
                text: "  Harbour facts accumulated.  ".into(),
                token_count: Some(4),
                window_start: 0,
                window_end: 1,
                source_message_ids: vec![selected_message_id],
                updated_at: TimestampMillis::new(NOW.get() + 4),
            },
        },
    )
    .expect("store memory summary");
    let second_space = MemoryRepository::get_for_branch(
        &database,
        second.id,
        lettuce_conversations::ConversationReader::get(&database, second.id)
            .expect("conversation branch")
            .conversation
            .active_branch_id,
    )
    .expect("second memory space")
    .expect("second memory space exists");
    let foreign_memory_id = MemoryId::new();
    MemoryRepository::compare_and_apply(
        &database,
        MemoryChangeSet {
            space_id: second_space.id,
            expected_revision: second_space.revision,
            items: vec![MemoryItem {
                id: foreign_memory_id,
                short_id: lettuce_memory::MemoryShortId::derived(foreign_memory_id),
                text: "Foreign memory.".into(),
                origin: lettuce_memory::MemoryOrigin::Model,
                category: Some(MemoryCategory::Other),
                source_message_id: Some(foreign_message_id),
                source_role: Some(MessageRole::User),
                observed_at: Some(TimestampMillis::new(NOW.get() + 3)),
                observed_time_precision: Some("turn".into()),
                superseded_by: None,
                superseded_at: None,
                supersedes: Vec::new(),
                token_count: Some(2),
                is_cold: false,
                is_pinned: false,
                importance: Score::ZERO,
                persistence_importance: Score::ZERO,
                prompt_importance: Score::ZERO,
                volatility: Score::ZERO,
                access_count: 0,
                created_at: TimestampMillis::new(NOW.get() + 3),
                last_accessed_at: TimestampMillis::new(NOW.get() + 3),
            }],
        },
    )
    .expect("store foreign memory");
    let lorebook_id = seed_lorebook(&database, "Harbour Canon");
    let prompt_id = BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(TimestampMillis::new(NOW.get() + 4))
        .expect("prompt ids")
        .get(BuiltInPromptId::LorebookEntryWriter);
    let prompt = PromptRepository::get(&database, prompt_id)
        .expect("prompt")
        .expect("prompt exists");
    let request_id = RequestId::new();
    let make_request = |request_id, message_ids| crate::LorebookEntryPreparationRequest {
        request_id,
        conversation_id: first.id,
        lorebook_id,
        selected_message_ids: message_ids,
        selected_memory_ids: Vec::new(),
        source: lettuce_creation::LorebookEntrySource::Messages,
        include_memory_summary: true,
        direction_prompt: Some("  Focus on lasting facts.  ".into()),
        force: false,
        time_awareness_enabled: false,
        profile: profile.clone(),
        prompt: &prompt,
        fallback_format: lettuce_creation::LorebookEntryFallbackFormat::Json,
        now: TimestampMillis::new(NOW.get() + 5),
    };
    let coordinator = crate::LorebookEntryPreparationCoordinator::new(&database, &database);
    let admitted = coordinator
        .prepare_and_admit(make_request(request_id, vec![selected_message_id]))
        .expect("prepare and admit");
    assert!(admitted.created);
    assert_eq!(admitted.run.character_id, character_id);
    assert_eq!(admitted.run.prompt_values.lorebook_name, "Harbour Canon");
    assert_eq!(admitted.run.prompt_values.character_name, "Ada");
    assert_eq!(admitted.run.prompt_values.session_title, "Session");
    assert_eq!(admitted.run.prompt_values.existing_entries, "(none)");
    assert_eq!(
        admitted.run.prompt_values.direction_prompt,
        "Focus on lasting facts."
    );
    assert_eq!(
        admitted.run.prompt_values.selected_messages,
        "1. user: We met by the harbour."
    );
    assert_eq!(admitted.run.prompt_values.memory_summary, "(none)");
    assert_eq!(admitted.run.prompt_values.selected_memories, "(none)");
    let replay = coordinator
        .prepare_and_admit(make_request(request_id, vec![selected_message_id]))
        .expect("replay");
    assert!(!replay.created);
    assert_eq!(replay.run, admitted.run);

    for rejected_message_id in [foreign_message_id, MessageId::new()] {
        let rejected_request_id = RequestId::new();
        assert!(matches!(
            coordinator
                .prepare_and_admit(make_request(rejected_request_id, vec![rejected_message_id])),
            Err(crate::LorebookEntryPreparationError::InvalidInput { .. })
        ));
        assert!(matches!(
            lettuce_creation::LorebookEntryRunRepository::load_lorebook_entry_run(
                &database,
                rejected_request_id
            ),
            Err(lettuce_creation::LorebookEntryRunRepositoryError::NotFound)
        ));
    }
    let mut memory_only = make_request(RequestId::new(), Vec::new());
    memory_only.source = lettuce_creation::LorebookEntrySource::Memory;
    memory_only.selected_memory_ids = vec![selected_memory_id];
    let memory_admitted = coordinator
        .prepare_and_admit(memory_only)
        .expect("prepare memory source");
    assert_eq!(
        memory_admitted.run.prompt_values.selected_memories,
        "1. Ada keeps the brass harbour key."
    );
    assert_eq!(
        memory_admitted.run.prompt_values.memory_summary,
        "Harbour facts accumulated."
    );
    for rejected_memory_id in [foreign_memory_id, MemoryId::new()] {
        let rejected_request_id = RequestId::new();
        let mut rejected = make_request(rejected_request_id, Vec::new());
        rejected.source = lettuce_creation::LorebookEntrySource::Memory;
        rejected.include_memory_summary = false;
        rejected.selected_memory_ids = vec![rejected_memory_id];
        assert!(matches!(
            coordinator.prepare_and_admit(rejected),
            Err(crate::LorebookEntryPreparationError::InvalidInput { .. })
        ));
        assert!(matches!(
            lettuce_creation::LorebookEntryRunRepository::load_lorebook_entry_run(
                &database,
                rejected_request_id
            ),
            Err(lettuce_creation::LorebookEntryRunRepositoryError::NotFound)
        ));
    }

    let native_inference = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([InferenceOutcome {
            provider_response_id: None,
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts: Vec::new(),
                tool_calls: vec![ProposedToolCall {
                    provider_call_id: Some("native-entry".into()),
                    name: "write_lorebook_entry".into(),
                    arguments: serde_json::json!({
                        "title": "Harbour Key",
                        "keywords": ["harbour", "key"],
                        "content": "Ada keeps the brass harbour key.",
                        "alwaysActive": false
                    }),
                    raw_arguments: None,
                    provider_replay: None,
                }],
                provider_replay: None,
                media: Vec::new(),
            }],
            usage: Some(InferenceUsage {
                image_tokens: None,
                audio_tokens: None,
                total_tokens: None,
                provider_reported_cost: None,
                cache_write_tokens: None,
                web_search_requests: None,
                cached_input_tokens: None,
                reasoning_tokens: None,
                input_tokens: 30,
                output_tokens: 12,
            }),
            finish_reason: lettuce_conversations::FinishReason::Stop,
            provider_finish_reason: Some("tool_calls".into()),
            provider_request_id: Some("native-request".into()),
            warning_codes: Vec::new(),
        }])),
        requests: Mutex::new(Vec::new()),
    };
    let dispatcher = crate::LorebookEntryDispatchCoordinator::new(&database, &database);
    let native_work = dispatcher
        .claim(
            admitted.run.request_id,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 6),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .expect("claim native entry")
        .expect("native entry work");
    let handle = native_work.handle.clone();
    let executor = crate::LorebookEntryExecutionCoordinator::new(&database, &native_inference);
    let generated = executor
        .run(
            admitted.run.request_id,
            &prompt,
            &handle,
            None,
            TimestampMillis::new(NOW.get() + 6),
        )
        .await
        .expect("execute native entry");
    assert_eq!(generated.attempts, 1);
    assert!(!generated.replayed);
    assert!(matches!(
        &generated.result,
        lettuce_creation::LorebookEntryGenerationResult::Entry { draft }
            if draft.title == "Harbour Key"
    ));
    let settled = dispatcher
        .settle(
            native_work,
            Ok(generated.clone()),
            CancellationReason::User,
            TimestampMillis::new(NOW.get() + 7),
        )
        .expect("settle native entry");
    assert!(matches!(
        settled,
        crate::LorebookEntrySettledWork::Succeeded { ref job, .. }
            if job.state == JobState::Succeeded
    ));
    let replayed = executor
        .run(
            admitted.run.request_id,
            &prompt,
            &handle,
            None,
            TimestampMillis::new(NOW.get() + 8),
        )
        .await
        .expect("replay native entry");
    assert!(replayed.replayed);
    {
        let native_requests = native_inference.requests.lock().expect("native requests");
        assert_eq!(native_requests.len(), 1);
        assert!(native_requests[0].tools.is_some());
        assert!(native_requests[0]
            .context
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .any(|part| matches!(part, ProviderContextPart::Text { text } if text.contains("# Selected Messages\n1. user: We met by the harbour."))));
        assert!(
            native_requests[0]
                .context
                .messages
                .last()
                .is_some_and(|message| matches!(
                    message.parts.as_slice(),
                    [ProviderContextPart::Text { text }]
                        if text == "Analyze the selected transcript and return exactly one result now. Use the write_lorebook_entry tool when there is a durable lorebook entry to create. Use no_entry when there is not."
                ))
        );
    }
    let native_attempts =
        lettuce_creation::LorebookEntryRunRepository::load_lorebook_entry_attempts(
            &database,
            admitted.run.request_id,
        )
        .expect("native attempts");
    assert_eq!(native_attempts.len(), 1);
    assert_eq!(
        native_attempts[0]
            .usage
            .as_ref()
            .map(|usage| usage.input_tokens),
        Some(30)
    );

    let fallback_request_id = RequestId::new();
    let fallback_admitted = coordinator
        .prepare_and_admit(make_request(fallback_request_id, vec![selected_message_id]))
        .expect("admit fallback run");
    for fail_admission in [true, false] {
        let failed_store = FailingUsageRepository {
            database: &database,
            fail_admission,
        };
        let failed_inference = ScriptedInference {
            outcomes: Mutex::new(VecDeque::from([InferenceOutcome {
                provider_response_id: Some("gen-unpersisted".into()),
                candidates: Vec::new(),
                usage: None,
                finish_reason: lettuce_conversations::FinishReason::Stop,
                provider_finish_reason: None,
                provider_request_id: None,
                warning_codes: Vec::new(),
            }])),
            requests: Mutex::new(Vec::new()),
        };
        assert!(matches!(
            crate::LorebookEntryExecutionCoordinator::new(&failed_store, &failed_inference)
                .run(
                    fallback_request_id,
                    &prompt,
                    &JobHandle::new(fallback_admitted.job.id),
                    None,
                    NOW
                )
                .await,
            Err(crate::LorebookEntryExecutionError::Inference(
                PortError::Unavailable
            ))
        ));
        assert_eq!(
            failed_inference
                .requests
                .lock()
                .expect("failed requests")
                .len(),
            usize::from(!fail_admission)
        );
        assert!(
            lettuce_creation::LorebookEntryRunRepository::load_lorebook_entry_attempts(
                &database,
                fallback_request_id
            )
            .expect("no false native checkpoint")
            .is_empty()
        );
    }
    let fallback_inference = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([
            InferenceOutcome {
                provider_response_id: Some("gen-entry-primary".into()),
                candidates: vec![InferenceCandidate {
                    ordinal: 0,
                    parts: vec![MessagePart::Text {
                        text: "No native call.".into(),
                    }],
                    tool_calls: Vec::new(),
                    provider_replay: None,
                    media: Vec::new(),
                }],
                usage: None,
                finish_reason: lettuce_conversations::FinishReason::Stop,
                provider_finish_reason: Some("stop".into()),
                provider_request_id: Some("fallback-primary".into()),
                warning_codes: Vec::new(),
            },
            InferenceOutcome {
                provider_response_id: Some("gen-entry-fallback".into()),
                candidates: vec![InferenceCandidate {
                    ordinal: 0,
                    parts: vec![MessagePart::Text {
                        text: serde_json::json!({
                            "result": {
                                "name": "write_lorebook_entry",
                                "arguments": {
                                    "title": "Fallback Key",
                                    "keywords": ["key"],
                                    "content": "The key opens the harbour gate.",
                                    "alwaysActive": false
                                }
                            }
                        })
                        .to_string(),
                    }],
                    tool_calls: Vec::new(),
                    provider_replay: None,
                    media: Vec::new(),
                }],
                usage: Some(InferenceUsage {
                    image_tokens: None,
                    audio_tokens: None,
                    total_tokens: None,
                    provider_reported_cost: None,
                    cache_write_tokens: None,
                    web_search_requests: None,
                    cached_input_tokens: None,
                    reasoning_tokens: None,
                    input_tokens: 25,
                    output_tokens: 10,
                }),
                finish_reason: lettuce_conversations::FinishReason::Stop,
                provider_finish_reason: Some("stop".into()),
                provider_request_id: Some("fallback-structured".into()),
                warning_codes: Vec::new(),
            },
        ])),
        requests: Mutex::new(Vec::new()),
    };
    let valid_fallback = fallback_inference
        .outcomes
        .lock()
        .expect("fallback fixture")
        .back()
        .expect("fallback response")
        .clone();
    let fallback_work = dispatcher
        .claim(
            fallback_admitted.run.request_id,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 9),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .expect("claim fallback entry")
        .expect("fallback entry work");
    let fallback_handle = fallback_work.handle.clone();
    let fallback_executor =
        crate::LorebookEntryExecutionCoordinator::new(&database, &fallback_inference);
    let fallback_result = fallback_executor
        .run(
            fallback_request_id,
            &prompt,
            &fallback_handle,
            None,
            TimestampMillis::new(NOW.get() + 10),
        )
        .await
        .expect("execute structured fallback");
    use lettuce_usage::{JobInferenceUsageResult, JobUsageLedger};
    let evidence = database
        .job_usage(fallback_admitted.job.id)
        .expect("entry dispatch evidence");
    assert_eq!(evidence.len(), 3);
    for id in ["gen-entry-primary", "gen-entry-fallback"] {
        assert!(evidence.iter().any(|event| matches!(&event.result,
            Some(JobInferenceUsageResult::Response { provider_response_id: Some(value), .. }) if value == id)));
    }
    let replay = crate::LorebookEntryExecutionCoordinator::new(&database, &fallback_inference)
        .run(
            fallback_request_id,
            &prompt,
            &fallback_handle,
            None,
            TimestampMillis::new(NOW.get() + 10),
        )
        .await
        .expect("fallback checkpoint replay");
    assert!(replay.replayed);
    assert_eq!(
        database
            .job_usage(fallback_admitted.job.id)
            .expect("replayed evidence"),
        evidence
    );
    assert_eq!(fallback_result.attempts, 2);
    assert!(matches!(
        &fallback_result.result,
        lettuce_creation::LorebookEntryGenerationResult::Entry { draft }
            if draft.title == "Fallback Key"
    ));
    {
        let fallback_requests = fallback_inference
            .requests
            .lock()
            .expect("fallback requests");
        assert_eq!(fallback_requests.len(), 2);
        assert!(fallback_requests[0].tools.is_some());
        assert!(fallback_requests[1].tools.is_none());
        assert!(
            fallback_requests[1]
                .context
                .messages
                .last()
                .is_some_and(|message| matches!(
                    message.parts.as_slice(),
                    [ProviderContextPart::Text { text }]
                        if text == r#"Return only JSON. Format: {"result":{"name":"write_lorebook_entry","arguments":{"title":"...","keywords":["..."],"content":"...","alwaysActive":false}}}. If no durable entry should be created, return {"result":{"name":"no_entry","arguments":{"reason":"..."}}}. Do not use markdown."#
                ))
        );
    }
    assert!(matches!(
        dispatcher
            .settle(
                fallback_work,
                Ok(fallback_result),
                CancellationReason::User,
                TimestampMillis::new(NOW.get() + 11),
            )
            .expect("settle fallback entry"),
        crate::LorebookEntrySettledWork::Succeeded { .. }
    ));

    for error in [PortError::Unavailable, PortError::Cancelled] {
        let failed_id = RequestId::new();
        let admitted = coordinator
            .prepare_and_admit(make_request(failed_id, vec![selected_message_id]))
            .expect("admit failed provider");
        let inference = FallibleScriptedInference {
            outcomes: Mutex::new(VecDeque::from([
                Err(error.clone()),
                Ok(valid_fallback.clone()),
            ])),
            requests: Mutex::new(Vec::new()),
        };
        let result = crate::LorebookEntryExecutionCoordinator::new(&database, &inference)
            .run(
                failed_id,
                &prompt,
                &JobHandle::new(admitted.job.id),
                None,
                NOW,
            )
            .await;
        let evidence = database
            .job_usage(admitted.job.id)
            .expect("failed provider evidence");
        if matches!(error, PortError::Cancelled) {
            assert!(matches!(
                result,
                Err(crate::LorebookEntryExecutionError::Cancelled)
            ));
            assert_eq!(evidence.len(), 1);
            assert!(
                matches!(&evidence[0].result, Some(JobInferenceUsageResult::Failure { cancelled: true, snapshot }) if snapshot.character_id == Some(character_id) && snapshot.operation_kind.as_deref() == Some("lorebook_entry_generator") && snapshot.finish_reason.as_deref() == Some("aborted") && snapshot.error_message.as_deref() == Some("conversation operation was cancelled"))
            );
            assert_eq!(inference.requests.lock().expect("requests").len(), 1);
        } else {
            assert_eq!(result.expect("provider error fallback").attempts, 2);
            assert_eq!(evidence.len(), 2);
            assert!(
                evidence
                    .iter()
                    .any(|event| matches!(&event.result, Some(JobInferenceUsageResult::Failure { cancelled: false, snapshot }) if snapshot.character_id == Some(character_id) && snapshot.operation_kind.as_deref() == Some("lorebook_entry_generator") && snapshot.error_message.as_deref() == Some("conversation dependency is unavailable")))
            );
            assert!(evidence.iter().any(|event| matches!(
                event.result,
                Some(JobInferenceUsageResult::Response { .. })
            )));
        }
    }

    let cancelled_request_id = RequestId::new();
    let cancelled_admitted = coordinator
        .prepare_and_admit(make_request(
            cancelled_request_id,
            vec![selected_message_id],
        ))
        .expect("admit cancelled run");
    let cancelled_work = dispatcher
        .claim(
            cancelled_admitted.run.request_id,
            WorkerId::new(),
            TimestampMillis::new(NOW.get() + 12),
            Duration::from_secs(30),
            &ResourceAvailability::all(),
        )
        .expect("claim cancelled entry")
        .expect("cancelled entry work");
    cancelled_work.handle.request_cancel();
    let cancelled_inference = ScriptedInference {
        outcomes: Mutex::new(VecDeque::new()),
        requests: Mutex::new(Vec::new()),
    };
    let cancellation_error =
        crate::LorebookEntryExecutionCoordinator::new(&database, &cancelled_inference)
            .run(
                cancelled_request_id,
                &prompt,
                &cancelled_work.handle,
                None,
                TimestampMillis::new(NOW.get() + 13),
            )
            .await
            .expect_err("cancel before dispatch");
    assert!(matches!(
        &cancellation_error,
        crate::LorebookEntryExecutionError::Cancelled
    ));
    assert!(
        cancelled_inference
            .requests
            .lock()
            .expect("cancelled requests")
            .is_empty()
    );
    assert!(matches!(
        dispatcher
            .settle(
                cancelled_work,
                Err(cancellation_error),
                CancellationReason::User,
                TimestampMillis::new(NOW.get() + 14),
            )
            .expect("settle cancelled entry"),
        crate::LorebookEntrySettledWork::Cancelled { .. }
    ));
    assert_eq!(
        LorebookRepository::get(&database, lorebook_id)
            .expect("lorebook")
            .expect("lorebook exists")
            .entries,
        Vec::new()
    );
}

#[test]
fn reusing_a_key_after_a_source_edit_conflicts() {
    let database = database();
    let character_id = plain_character(&database);
    let launch = request(character_id, "conflicting");
    let planner = ConversationLaunchPlanner::new(&database);
    planner.launch_direct(&launch, NOW).expect("first launch");
    CharacterRepository::revise_profile(
        &database,
        character_id,
        Revision::INITIAL,
        CharacterProfile {
            name: "Ada Lovelace".into(),
            nickname: Some("Addy".into()),
            description: Some("A meticulous engineer".into()),
            definition: None,
            design_description: None,
            scenario: None,
        },
        NOW,
    )
    .expect("revise character");
    assert_eq!(
        planner
            .launch_direct(&launch, TimestampMillis::new(2_000))
            .expect_err("conflict"),
        ConversationLaunchError::CreateConflict
    );
}

#[test]
fn a_different_operation_key_creates_a_second_conversation() {
    let database = database();
    let character_id = plain_character(&database);
    let planner = ConversationLaunchPlanner::new(&database);
    let first = planner
        .launch_direct(&request(character_id, "first-key"), NOW)
        .expect("first launch");
    let second = planner
        .launch_direct(&request(character_id, "second-key"), NOW)
        .expect("second launch");
    assert_ne!(first.value.conversation.id, second.value.conversation.id);
    assert_eq!(
        ConversationReader::page(
            &database,
            &lettuce_conversations::ConversationQuery::default()
        )
        .expect("page")
        .items
        .len(),
        2
    );
}

#[test]
fn the_app_backend_exposes_the_direct_launch() {
    let backend = crate::AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
    let character_id = plain_character(backend.database());
    let result = backend
        .launch_direct_conversation(&request(character_id, "backend-launch"), NOW)
        .expect("launch");
    result.value.validate().expect("aggregate validates");
    assert_eq!(
        result.value.conversation.id,
        super::identity::launch_conversation_id(&key("backend-launch"))
    );
}

#[test]
fn delete_after_without_memory_history_only_tombstones_the_suffix() {
    let database = database();
    let model_id = seed_model(
        &database,
        ProviderProtocol::Ollama,
        "delete-after-no-memory",
    );
    set_application_default_model(&database, model_id);
    let character_id = plain_character(&database);
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "delete-after-no-memory-launch"), NOW)
        .expect("launch");
    let conversation = launched.value.conversation;
    let ConversationKind::Direct(details) = &conversation.kind else {
        panic!("direct conversation");
    };
    let model = match &details.model {
        SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => model.clone(),
        SnapshotSelection::Disabled => panic!("resolved model"),
    };
    let sent = database
        .begin_send(
            &direct_send_command(&conversation, "delete-after-no-memory-send", "Keep this."),
            TimestampMillis::new(NOW.get() + 1),
        )
        .expect("send");
    let user_message_id = match sent.value.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        _ => panic!("user message"),
    };
    let finalized = finalize_started_turn(
        &database,
        &sent.value,
        model,
        "delete-after-no-memory",
        NOW.get() + 2,
    );
    let current = ConversationReader::get(&database, conversation.id)
        .expect("conversation")
        .conversation;
    let deleted = crate::DynamicMemoryDeleteAfterCoordinator::new(&database)
        .delete_after(
            &crate::DeleteAfterMessages {
                conversation_id: conversation.id,
                after_message_id: user_message_id,
                expected_revision: current.revision,
                operation: OperationToken {
                    key: key("delete-after-no-memory"),
                    request_digest: ContentHash::parse("fa".repeat(32)).expect("digest"),
                },
                summary_message_interval: 20,
            },
            TimestampMillis::new(NOW.get() + 20),
        )
        .expect("delete suffix");
    assert_eq!(
        deleted
            .tombstone
            .as_ref()
            .expect("tombstone")
            .value
            .message
            .id,
        finalized.value.assistant_message.id
    );
    assert!(deleted.rewind.is_none());
}

#[test]
fn group_delete_after_keeps_the_scene_anchor_and_tombstones_the_reply() {
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "group-delete-after");
    let first = seed_named_character_with(&database, "Ada", |defaults| {
        defaults.model_profile_id = Some(model_id);
    });
    let second = seed_named_character(&database, "Bea");
    let group_id = seed_group(
        &database,
        vec![member(first, 0), member(second, 1)],
        Some(group_starting_scene("Keep this scene.")),
        |_| {},
    );
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_group(&group_request(group_id, "group-delete-after-launch"), NOW)
        .expect("launch group");
    let conversation = launched.value.conversation;
    let anchor = ConversationReader::timeline_page(
        &database,
        conversation.id,
        conversation.active_branch_id,
        &PageRequest::default(),
    )
    .expect("group timeline")
    .items
    .into_iter()
    .next()
    .expect("scene anchor")
    .message;
    let speaker = conversation
        .participants
        .iter()
        .find(|participant| {
            participant.source == lettuce_conversations::ParticipantSource::Character(first)
        })
        .expect("group speaker");
    let model = match &speaker.model_selection {
        SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => model.clone(),
        SnapshotSelection::Disabled => panic!("resolved model"),
    };
    let continued = database
        .begin_continue(
            &ContinueConversation {
                conversation_id: conversation.id,
                branch_id: conversation.active_branch_id,
                expected_revision: conversation.revision,
                forced_speaker: Some(speaker.id),
                swap_roles: false,
                operation: OperationToken {
                    key: key("group-delete-after-continue"),
                    request_digest: ContentHash::parse("fb".repeat(32)).expect("digest"),
                },
            },
            TimestampMillis::new(NOW.get() + 1),
        )
        .expect("continue group");
    let finalized = finalize_started_turn(
        &database,
        &continued.value,
        model,
        "group-delete-after",
        NOW.get() + 2,
    );
    let current = ConversationReader::get(&database, conversation.id)
        .expect("group conversation")
        .conversation;
    let deleted = crate::DynamicMemoryDeleteAfterCoordinator::new(&database)
        .delete_after(
            &crate::DeleteAfterMessages {
                conversation_id: conversation.id,
                after_message_id: anchor.id,
                expected_revision: current.revision,
                operation: OperationToken {
                    key: key("group-delete-after"),
                    request_digest: ContentHash::parse("fc".repeat(32)).expect("digest"),
                },
                summary_message_interval: 20,
            },
            TimestampMillis::new(NOW.get() + 20),
        )
        .expect("delete group suffix");
    assert_eq!(
        deleted
            .tombstone
            .as_ref()
            .expect("tombstone")
            .value
            .message
            .id,
        finalized.value.assistant_message.id
    );
    let timeline = ConversationReader::timeline_page(
        &database,
        conversation.id,
        conversation.active_branch_id,
        &PageRequest::default(),
    )
    .expect("retained group timeline");
    assert_eq!(
        timeline
            .items
            .iter()
            .map(|item| (item.message.id, item.message.visibility))
            .collect::<Vec<_>>(),
        vec![(anchor.id, MessageVisibility::Visible)],
        "the head returns to the anchor like legacy group rewind truncation"
    );
    assert!(deleted.rewind.is_none());
}

#[tokio::test]
async fn companion_memory_loop_replays_two_round_checkpoint_without_duplicate_work() {
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "ollama");
    set_application_default_model(&database, model_id);
    let character_id = plain_character(&database);
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_direct(&request(character_id, "background-memory-loop"), NOW)
        .expect("launch");
    let conversation_id = launched.value.conversation.id;
    let branch_id = launched.value.conversation.active_branch_id;
    let user_id = launched
        .value
        .conversation
        .participants
        .iter()
        .find(|participant| participant.role == ParticipantRole::User)
        .expect("user")
        .id;
    database
        .begin_send(
            &SendConversation {
                conversation_id,
                branch_id,
                expected_revision: launched.value.conversation.revision,
                operation: OperationToken {
                    key: IdempotencyKey::new("background-memory-source").expect("key"),
                    request_digest: ContentHash::parse("ef".repeat(32)).expect("digest"),
                },
                message: MessageDraft {
                    role: MessageRole::User,
                    author_participant_id: Some(user_id),
                    parts: vec![MessagePart::Text {
                        text: "I prefer tea.".into(),
                    }],
                    visibility: MessageVisibility::Visible,
                    pinned: false,
                    scene_edited: false,
                },
                swap_roles: false,
            },
            TimestampMillis::new(1_005),
        )
        .expect("source message");
    let source = ConversationReader::timeline_page(
        &database,
        conversation_id,
        branch_id,
        &PageRequest {
            cursor: None,
            limit: PageLimit::new(20),
        },
    )
    .expect("timeline")
    .items
    .into_iter()
    .find(|item| item.message.visibility == MessageVisibility::Visible)
    .expect("visible source");
    let visible_counts = || {
        let timeline = ConversationReader::timeline_page(
            &database,
            conversation_id,
            branch_id,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(200),
            },
        )
        .expect("timeline");
        let turns = ConversationReader::page_turns(
            &database,
            conversation_id,
            &PageRequest {
                cursor: None,
                limit: PageLimit::new(200),
            },
        )
        .expect("turns");
        (timeline.items.len(), turns.items.len())
    };
    let before = visible_counts();

    let model = launched
        .value
        .conversation
        .participants
        .iter()
        .find(|participant| participant.role == ParticipantRole::Character)
        .and_then(|participant| match &participant.model_selection {
            SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => {
                Some(model.clone())
            }
            SnapshotSelection::Disabled => None,
        })
        .expect("model snapshot");
    let mut stored_profile = ModelProfileRepository::get(&database, model.source_id)
        .expect("profile")
        .expect("profile exists");
    stored_profile.config.chat_parameters.temperature = None;
    let account = ProviderAccountRepository::get(&database, model.provider_account_id)
        .expect("account")
        .expect("account exists");
    let profile = ResolvedInferenceProfile {
        chat_profile: lettuce_models::resolve_chat_profile(
            &model.expected_chat_identity(),
            &stored_profile,
            &account,
            &lettuce_models::ChatParameterResolutionInput::default(),
            &lettuce_models::ChatRequirements::default(),
        )
        .expect("resolve profile"),
        tool_policy: ToolPolicy::Required,
        output_policy: OutputPolicy::Plain,
        safety_policy: SafetyContext::Standard,
        correlation_id: None,
    };
    let space_id = MemoryRepository::get_for_branch(
        &database,
        conversation_id,
        lettuce_conversations::ConversationReader::get(&database, conversation_id)
            .expect("conversation branch")
            .conversation
            .active_branch_id,
    )
    .expect("memory space")
    .expect("conversation memory")
    .id;
    let run_id = DynamicMemoryRunId::new();
    let attempt_id = DynamicMemoryAttemptId::new();
    let job_id = lettuce_jobs::JobStore::create_or_get(
        &database,
        lettuce_jobs::JobSpec::new(
            lettuce_jobs::JobKind::ArtifactInstall,
            lettuce_jobs::JobSubject::new(
                lettuce_jobs::SubjectKind::ArtifactInstall,
                "memory-loop-usage",
            )
            .expect("job subject"),
            OutcomeRef::ArtifactInstallation(lettuce_types::AssetId::new()),
        )
        .with_resources(vec![ResourceClass::Network]),
    )
    .expect("durable job")
    .job
    .id;
    let admitted = database
        .admit_dynamic_memory_run_attempt(NewDynamicMemoryRunAttempt {
            run_id,
            attempt_id,
            conversation_id,
            branch_id: source.message.branch_id,
            space_id,
            cycle_start_change: None,
            starting_memory: MemoryRepository::get(&database, space_id)
                .expect("starting memory")
                .expect("memory space"),
            source_messages: vec![DynamicMemorySourceMessage {
                message_id: source.message.id,
                role: source.message.role,
                render_source: source.message.active_render_source,
                effective_time: source.message.effective_time,
            }],
            profile,
            time_awareness_enabled: false,
            supersession_enabled: false,
            group_companion_members: Vec::new(),
            structured_fallback_format: lettuce_memory::DynamicMemoryStructuredFallbackFormat::Xml,
            summary_window: lettuce_memory::DynamicMemorySummaryWindow {
                message_interval: 1,
                start: 0,
                end: 1,
            },
            tool_request: crate::companion::companion_memory_run::test_memory_tool_request(
                false, false,
            ),
            job_id,
            job_attempt: None,
            now: TimestampMillis::new(1_010),
        })
        .expect("admit run");
    database
        .transition_dynamic_memory_attempt(
            attempt_id,
            admitted.attempt.revision,
            DynamicMemoryAttemptStatus::Processing,
            None,
            TimestampMillis::new(1_011),
        )
        .expect("processing");
    let create_id = ToolExecutionId::new();
    database
        .admit_dynamic_memory_inference_round(
            run_id,
            attempt_id,
            0,
            0,
            NewDynamicMemoryInferenceRound {
                ordinal: 0,
                request_context: lettuce_conversations::ProviderNeutralContext {
                    messages: vec![lettuce_conversations::ProviderNeutralMessage {
                        role: MessageRole::User,
                        parts: vec![ProviderContextPart::Text {
                            text: "Remember this preference.".into(),
                        }],
                    }],
                    attributions: Default::default(),
                    budget: Default::default(),
                },
                parts: Vec::new(),
                provider_replay: None,
                usage: None,
                finish_reason: DynamicMemoryRoundFinishReason::Stop,
                kind: lettuce_memory::DynamicMemoryRoundKind::Manager,
                provider_request_id: Some("first".into()),
                calls: vec![NewDynamicMemoryToolCall {
                    id: create_id,
                    definition_version: 1,
                    call: ProposedToolCall {
                        provider_call_id: Some("create".into()),
                        name: "create_memory".into(),
                        arguments: serde_json::json!({
                            "text": "Mira prefers tea",
                            "category": "preference",
                            "source_message_id": source.message.id.to_string()
                        }),
                        raw_arguments: None,
                        provider_replay: None,
                    },
                }],
                admitted_at: TimestampMillis::new(1_012),
            },
        )
        .expect("first round");
    let scripted = ScriptedInference {
        outcomes: Mutex::new(VecDeque::from([InferenceOutcome {
            provider_response_id: None,
            candidates: vec![InferenceCandidate {
                ordinal: 0,
                parts: Vec::new(),
                tool_calls: vec![ProposedToolCall {
                    provider_call_id: Some("done".into()),
                    name: "done".into(),
                    arguments: serde_json::json!({"summary": "stored preference"}),
                    raw_arguments: None,
                    provider_replay: None,
                }],
                provider_replay: None,
                media: Vec::new(),
            }],
            usage: None,
            finish_reason: lettuce_conversations::FinishReason::Stop,
            provider_finish_reason: None,
            provider_request_id: Some("second".into()),
            warning_codes: Vec::new(),
        }])),
        requests: Mutex::new(Vec::new()),
    };
    let claim = Claim {
        claim: ClaimRef {
            job_id,
            worker_id: WorkerId::new(),
            attempt: AttemptNo::new(1),
            lease_id: LeaseId::new(),
        },
        lease_expires_at: TimestampMillis::new(2_000),
        input_ref: OutcomeRef::Conversation(conversation_id),
        recovery_policy: RecoveryPolicy::Restart,
        cancellation_policy: CancellationPolicy::Cooperative,
        resources: vec![
            ResourceClass::ModelLoad,
            ResourceClass::DiskRead,
            ResourceClass::Cpu,
        ],
    };
    let handle = JobHandle::new(job_id);
    let policy = DynamicMemoryPolicy {
        max_entries: 10,
        hot_token_budget: 100,
        cold_threshold: Score::from_basis_points(2_000).expect("score"),
        delete_confidence_default: Score::from_basis_points(5_000).expect("score"),
        max_hard_delete_ratio_per_cycle: Score::from_basis_points(5_000).expect("score"),
        decay_rate: Score::from_basis_points(800).expect("score"),
        model_pinning_enabled: true,
    };
    let memory_id = MemoryId::new();
    let coordinator =
        crate::CompanionMemoryLoopCoordinator::new(&ScenarioEmbeddingEngine, &database, &scripted);
    let mut seeded_rounds = Vec::new();
    let first = coordinator
        .run_until_done(
            run_id,
            attempt_id,
            &policy,
            crate::CompanionMemoryLoopPolicy {
                recursive: true,
                hard_cap: 20,
            },
            Some(Score::from_basis_points(9_000).expect("score")),
            &claim,
            &handle,
            None,
            TimestampMillis::new(1_013),
            |round| {
                seeded_rounds.push(round.ordinal);
                if round.ordinal == 0 {
                    vec![crate::MemoryCreateSeed {
                        execution_id: create_id,
                        id: memory_id,
                        token_count: Some(4),
                        created_at: TimestampMillis::new(1_013),
                    }]
                } else {
                    Vec::new()
                }
            },
        )
        .await
        .expect("complete loop");
    assert_eq!(first.summary.as_deref(), Some("stored preference"));
    assert_eq!(first.completed_rounds, 2);
    assert_eq!(seeded_rounds, vec![0, 1]);

    seeded_rounds.clear();
    let replay = coordinator
        .run_until_done(
            run_id,
            attempt_id,
            &policy,
            crate::CompanionMemoryLoopPolicy {
                recursive: true,
                hard_cap: 20,
            },
            Some(Score::from_basis_points(9_000).expect("score")),
            &claim,
            &handle,
            None,
            TimestampMillis::new(1_099),
            |round| {
                seeded_rounds.push(round.ordinal);
                Vec::new()
            },
        )
        .await
        .expect("replay loop");
    assert_eq!(replay.summary, first.summary);
    assert!(seeded_rounds.is_empty());
    assert_eq!(scripted.requests.lock().expect("requests").len(), 1);
    let stored = MemoryRepository::get(&database, space_id)
        .expect("memory")
        .expect("space");
    assert_eq!(stored.revision, Revision::new(2));
    assert_eq!(stored.items.len(), 1);
    assert_eq!(stored.items[0].id, memory_id);
    assert_eq!(visible_counts(), before);

    let repair_create_id = ToolExecutionId::new();
    let repaired_memory_id = MemoryId::new();
    database
        .admit_dynamic_memory_inference_round(
            run_id,
            attempt_id,
            2,
            2,
            NewDynamicMemoryInferenceRound {
                ordinal: 2,
                request_context: lettuce_conversations::ProviderNeutralContext {
                    messages: vec![lettuce_conversations::ProviderNeutralMessage {
                        role: MessageRole::User,
                        parts: vec![ProviderContextPart::Text {
                            text: "Classify each memory text.".into(),
                        }],
                    }],
                    attributions: Default::default(),
                    budget: Default::default(),
                },
                parts: Vec::new(),
                provider_replay: None,
                usage: None,
                finish_reason: DynamicMemoryRoundFinishReason::Stop,
                kind: lettuce_memory::DynamicMemoryRoundKind::Repair,
                provider_request_id: Some("repair".into()),
                calls: vec![NewDynamicMemoryToolCall {
                    id: repair_create_id,
                    definition_version: 1,
                    call: ProposedToolCall {
                        provider_call_id: Some("repair_create_1".into()),
                        name: "create_memory".into(),
                        arguments: serde_json::json!({
                            "text": "Mira dislikes coffee",
                            "category": "preference",
                            "important": false,
                            "source_message_id": source.message.id.to_string()
                        }),
                        raw_arguments: None,
                        provider_replay: None,
                    },
                }],
                admitted_at: TimestampMillis::new(1_100),
            },
        )
        .expect("repair round");
    let resumed = coordinator
        .run_until_done(
            run_id,
            attempt_id,
            &policy,
            crate::CompanionMemoryLoopPolicy {
                recursive: true,
                hard_cap: 20,
            },
            Some(Score::from_basis_points(9_000).expect("score")),
            &claim,
            &handle,
            None,
            TimestampMillis::new(1_101),
            |round| {
                seeded_rounds.push(round.ordinal);
                if round.ordinal == 2 {
                    vec![crate::MemoryCreateSeed {
                        execution_id: repair_create_id,
                        id: repaired_memory_id,
                        token_count: Some(4),
                        created_at: TimestampMillis::new(1_101),
                    }]
                } else {
                    Vec::new()
                }
            },
        )
        .await
        .expect("resume after repair round");
    assert_eq!(resumed.summary, None);
    assert_eq!(resumed.completed_rounds, 3);
    assert_eq!(seeded_rounds, vec![2]);
    assert_eq!(scripted.requests.lock().expect("requests").len(), 1);
    let settled = database
        .load_dynamic_memory_round_settlement(run_id, attempt_id, 2)
        .expect("settlement")
        .expect("repair round settled");
    assert_eq!(settled.results.len(), 1);
    assert_eq!(settled.results[0].execution_id, repair_create_id);
    assert!(
        crate::CompanionMemoryRepairCoordinator::new(&database, &scripted)
            .repair_round(
                &database.load_dynamic_memory_run(run_id).expect("run"),
                attempt_id,
                &handle,
                None,
                TimestampMillis::new(1_102),
            )
            .await
            .expect("repair pass")
            .is_none()
    );

    let unseeded_create_id = ToolExecutionId::new();
    database
        .admit_dynamic_memory_inference_round(
            run_id,
            attempt_id,
            3,
            3,
            NewDynamicMemoryInferenceRound {
                ordinal: 3,
                request_context: lettuce_conversations::ProviderNeutralContext {
                    messages: vec![lettuce_conversations::ProviderNeutralMessage {
                        role: MessageRole::User,
                        parts: vec![ProviderContextPart::Text {
                            text: "Classify each memory text.".into(),
                        }],
                    }],
                    attributions: Default::default(),
                    budget: Default::default(),
                },
                parts: Vec::new(),
                provider_replay: None,
                usage: None,
                finish_reason: DynamicMemoryRoundFinishReason::Stop,
                kind: lettuce_memory::DynamicMemoryRoundKind::Repair,
                provider_request_id: Some("repair-again".into()),
                calls: vec![NewDynamicMemoryToolCall {
                    id: unseeded_create_id,
                    definition_version: 1,
                    call: ProposedToolCall {
                        provider_call_id: Some("repair_create_2".into()),
                        name: "create_memory".into(),
                        arguments: serde_json::json!({
                            "text": "Mira collects sea glass",
                            "category": "preference",
                            "important": false,
                            "source_message_id": source.message.id.to_string()
                        }),
                        raw_arguments: None,
                        provider_replay: None,
                    },
                }],
                admitted_at: TimestampMillis::new(1_103),
            },
        )
        .expect("second repair round");
    let kept = coordinator
        .run_until_done(
            run_id,
            attempt_id,
            &policy,
            crate::CompanionMemoryLoopPolicy {
                recursive: true,
                hard_cap: 20,
            },
            Some(Score::from_basis_points(9_000).expect("score")),
            &claim,
            &handle,
            None,
            TimestampMillis::new(1_104),
            |_| Vec::new(),
        )
        .await
        .expect("a failed repair round keeps the cycle");
    assert_eq!(kept.completed_rounds, 3);
    assert!(
        database
            .load_dynamic_memory_round_settlement(run_id, attempt_id, 3)
            .expect("settlement")
            .is_none()
    );
    assert_eq!(scripted.requests.lock().expect("requests").len(), 1);
}

#[test]
fn scene_inherit_uses_the_default_then_the_lowest_ordinal_active_scene() {
    let database = database();
    let first = text_scene(CharacterId::new(), 0, "First scene.");
    let second = text_scene(CharacterId::new(), 1, "Second scene.");
    let second_id = second.id;
    let chosen = seed_character(
        &database,
        vec![first, second],
        Vec::new(),
        Vec::new(),
        |defaults| {
            defaults.default_scene_id = Some(second_id);
        },
    );
    match &direct_details(&plan_for(&database, &request(chosen, "scene-tier-default"))).scene {
        SnapshotSelection::Inherited(scene) => assert_eq!(scene.source_id, second_id),
        other => panic!("expected the character default scene, got {other:?}"),
    }

    let third = text_scene(CharacterId::new(), 0, "First scene.");
    let fourth = text_scene(CharacterId::new(), 1, "Second scene.");
    let third_id = third.id;
    let fallback = seed_character(
        &database,
        vec![third, fourth],
        Vec::new(),
        Vec::new(),
        |_| {},
    );
    match &direct_details(&plan_for(
        &database,
        &request(fallback, "scene-tier-lowest"),
    ))
    .scene
    {
        SnapshotSelection::Inherited(scene) => assert_eq!(scene.source_id, third_id),
        other => panic!("expected the lowest-ordinal scene, got {other:?}"),
    }
}

#[test]
fn an_inherited_scene_pointer_degrades_when_archived_and_errors_when_dangling() {
    let character_id = CharacterId::new();
    let mut archived = text_scene(character_id, 0, "A quiet harbour.");
    archived.status = LifecycleStatus::Archived;
    let archived_id = archived.id;
    let active = text_scene(character_id, 1, "A busy market.");
    let scenes = vec![archived, active];

    assert_eq!(
        policy::inherited_scene(&scenes, Some(archived_id)),
        policy::InheritedScene::None
    );
    match policy::inherited_scene(&scenes, None) {
        policy::InheritedScene::Resolved(scene) => assert_eq!(scene.ordinal, 1),
        other => panic!("expected the lowest-ordinal active scene, got {other:?}"),
    }

    let dangling = SceneId::new();
    assert_eq!(
        policy::inherited_scene(&scenes, Some(dangling)),
        policy::InheritedScene::Dangling(dangling)
    );
    assert_eq!(
        policy::inherited_scene(&[], None),
        policy::InheritedScene::None
    );
}

#[test]
fn a_default_starter_is_never_applied_without_an_explicit_request() {
    let database = database();
    let starter = starter_with(
        CharacterId::new(),
        0,
        "Greeting",
        vec![message(StarterRole::Assistant, "Welcome.")],
    );
    let starter_id = starter.id;
    let character_id = seed_character(
        &database,
        Vec::new(),
        Vec::new(),
        vec![starter],
        |defaults| {
            defaults.default_starter_id = Some(starter_id);
        },
    );
    let plan = plan_for(&database, &request(character_id, "default-starter-ignored"));
    assert_eq!(direct_details(&plan).starter, SnapshotSelection::Disabled);
    assert!(plan.initial_timeline.entries.is_empty());

    let explicit = plan_for(
        &database,
        &request_with_starter(character_id, "default-starter-explicit", starter_id),
    );
    assert!(matches!(
        direct_details(&explicit).starter,
        SnapshotSelection::Explicit(_)
    ));
}

#[test]
fn launching_without_a_default_persona_snapshots_no_persona() {
    let database = database();
    let character_id = plain_character(&database);
    let persona_id = seed_persona(&database, "Traveller");
    let launch = request(character_id, "persona-absence-frozen");
    let first = plan_for(&database, &launch);
    assert_eq!(direct_details(&first).persona, SnapshotSelection::Disabled);

    let default_revision = PersonaRepository::get_default_snapshot(&database)
        .expect("default snapshot")
        .state
        .revision;
    PersonaRepository::set_default(&database, persona_id, default_revision, NOW)
        .expect("set default");
    let second = plan_for(&database, &request(character_id, "persona-absence-later"));
    assert!(matches!(
        direct_details(&second).persona,
        SnapshotSelection::Inherited(_)
    ));
}

#[test]
fn an_inherited_archived_prompt_degrades_while_an_authored_one_errors() {
    let database = database();
    let prompt_id = seed_prompt(&database, "Character prompt", PromptPurpose::DirectChat);
    let mut starter = starter_with(CharacterId::new(), 0, "Greeting", Vec::new());
    starter.prompt_id = Some(prompt_id);
    let starter_id = starter.id;
    let character_id = seed_character(
        &database,
        Vec::new(),
        Vec::new(),
        vec![starter],
        |defaults| {
            defaults.direct_prompt_id = Some(prompt_id);
        },
    );
    PromptRepository::archive(&database, prompt_id, Revision::INITIAL, NOW).expect("archive");

    let inherited = plan_for(
        &database,
        &request(character_id, "prompt-archived-inherited"),
    );
    assert_eq!(
        direct_details(&inherited).prompt,
        SnapshotSelection::Disabled
    );

    assert_eq!(
        ConversationLaunchPlanner::new(&database)
            .prepare_direct(&request_with_starter(
                character_id,
                "prompt-archived-authored",
                starter_id
            ))
            .expect_err("archived starter prompt"),
        ConversationLaunchError::PromptArchived { prompt_id }
    );
}

#[test]
fn an_archived_bound_lorebook_is_skipped_but_an_authored_one_errors() {
    let database = database();
    let kept = seed_lorebook(&database, "Kept");
    let archived = seed_lorebook(&database, "Archived");
    let mut starter = starter_with(CharacterId::new(), 0, "Greeting", Vec::new());
    starter.lorebooks = Selection::Explicit(vec![archived]);
    let starter_id = starter.id;
    let character_id = seed_character(&database, Vec::new(), Vec::new(), vec![starter], |_| {});
    let bound = CharacterLorebookBindingRepository::bind_character_lorebook(
        &database,
        character_id,
        Revision::INITIAL,
        LorebookBindingCreate {
            lorebook_id: kept,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind kept");
    CharacterLorebookBindingRepository::bind_character_lorebook(
        &database,
        character_id,
        bound.owner_revision,
        LorebookBindingCreate {
            lorebook_id: archived,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind archived");
    LorebookRepository::archive(&database, archived, Revision::INITIAL, NOW).expect("archive book");

    let inherited = plan_for(
        &database,
        &request(character_id, "lorebook-archived-skipped"),
    );
    assert_eq!(
        lorebook_names(&direct_details(&inherited).lorebooks),
        Some(vec!["Kept".to_owned()])
    );

    assert_eq!(
        ConversationLaunchPlanner::new(&database)
            .prepare_direct(&request_with_starter(
                character_id,
                "lorebook-archived-authored",
                starter_id
            ))
            .expect_err("authored archived lorebook"),
        ConversationLaunchError::LorebookArchived {
            lorebook_id: archived
        }
    );
}

#[test]
fn a_non_chat_model_or_disabled_provider_is_rejected() {
    let database = database();
    let image = seed_model_with(
        &database,
        ProviderProtocol::OpenAiCompatible,
        "openai",
        ModelKind::Image,
        true,
    );
    let character_id = seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.model_profile_id = Some(image);
    });
    assert_eq!(
        ConversationLaunchPlanner::new(&database)
            .prepare_direct(&request(character_id, "model-non-chat"))
            .expect_err("non chat model"),
        ConversationLaunchError::NonChatModel {
            model_profile_id: image
        }
    );

    let disabled = seed_model_with(
        &database,
        ProviderProtocol::Anthropic,
        "anthropic",
        ModelKind::Chat,
        false,
    );
    let disabled_character =
        seed_character(&database, Vec::new(), Vec::new(), Vec::new(), |defaults| {
            defaults.model_profile_id = Some(disabled);
        });
    let account = ModelProfileRepository::get(&database, disabled)
        .expect("profile")
        .expect("profile exists")
        .provider_account_id;
    assert_eq!(
        ConversationLaunchPlanner::new(&database)
            .prepare_direct(&request(disabled_character, "model-disabled-provider"))
            .expect_err("disabled provider"),
        ConversationLaunchError::ProviderDisabled {
            provider_account_id: account
        }
    );
}

#[test]
fn an_image_application_default_model_is_rejected() {
    let database = database();
    let image = seed_model_with(
        &database,
        ProviderProtocol::OpenAiCompatible,
        "openai",
        ModelKind::Image,
        true,
    );
    set_application_default_model(&database, image);
    let character_id = plain_character(&database);
    assert_eq!(
        ConversationLaunchPlanner::new(&database)
            .prepare_direct(&request(character_id, "application-default-image"))
            .expect_err("image application default"),
        ConversationLaunchError::NonChatModel {
            model_profile_id: image
        }
    );
}

#[test]
fn a_launch_resolves_any_number_of_lorebooks_like_legacy() {
    let database = database();
    let character_id = plain_character(&database);
    let mut revision = Revision::INITIAL;
    for index in 0..129 {
        let book = seed_lorebook(&database, &format!("Book {index}"));
        revision = CharacterLorebookBindingRepository::bind_character_lorebook(
            &database,
            character_id,
            revision,
            LorebookBindingCreate {
                lorebook_id: book,
                target: BindingInsertionTarget::Append,
            },
            NOW,
        )
        .expect("bind")
        .owner_revision;
    }
    ConversationLaunchPlanner::new(&database)
        .prepare_direct(&request(character_id, "lorebooks-past-old-bound"))
        .expect("more than 128 lorebooks launch");
}

#[test]
fn a_starter_opens_with_any_number_of_messages_like_legacy() {
    let database = database();
    let long = starter_with(
        CharacterId::new(),
        0,
        "Long",
        (0..513)
            .map(|_| message(StarterRole::Assistant, "Line."))
            .collect(),
    );
    let long_id = long.id;
    let character_id = seed_character(&database, Vec::new(), Vec::new(), vec![long], |_| {});
    let plan = plan_for(
        &database,
        &request_with_starter(character_id, "timeline-past-old-bound", long_id),
    );
    assert_eq!(plan.initial_timeline.entries.len(), 513);
}

#[test]
fn retrying_after_a_source_is_archived_reports_the_existing_conversation() {
    let database = database();
    let character_id = plain_character(&database);
    let launch = request(character_id, "already-launched");
    let planner = ConversationLaunchPlanner::new(&database);
    let created = planner.launch_direct(&launch, NOW).expect("first launch");
    CharacterRepository::archive(&database, character_id, Revision::INITIAL, NOW)
        .expect("archive character");
    assert_eq!(
        planner
            .launch_direct(&launch, TimestampMillis::new(2_000))
            .expect_err("already launched"),
        ConversationLaunchError::AlreadyLaunched {
            conversation_id: created.value.conversation.id
        }
    );
}

#[test]
fn source_drift_between_the_two_reads_is_detected() {
    let character_id = CharacterId::new();
    let persona_id = PersonaId::new();
    assert_eq!(
        policy::detect_source_drift(
            (character_id, Revision::INITIAL, Revision::INITIAL),
            Some((persona_id, Revision::INITIAL, Revision::INITIAL)),
        ),
        None
    );
    assert_eq!(
        policy::detect_source_drift((character_id, Revision::INITIAL, Revision::new(2)), None,),
        Some(SnapshotSource::Character(character_id))
    );
    assert_eq!(
        policy::detect_source_drift(
            (character_id, Revision::INITIAL, Revision::INITIAL),
            Some((persona_id, Revision::INITIAL, Revision::new(3))),
        ),
        Some(SnapshotSource::Persona(persona_id))
    );
}

#[test]
fn a_variant_belonging_to_another_scene_is_ignored() {
    let character_id = CharacterId::new();
    let mut scene = text_scene(character_id, 0, "Base body.");
    let variant_id = SceneVariantId::new();
    scene.selected_variant_id = Some(variant_id);
    let foreign = SceneVariant {
        id: variant_id,
        scene_id: SceneId::new(),
        ordinal: 0,
        content: SceneDocumentV1::new(vec![ScenePart::Text {
            text: "Foreign body.".into(),
        }])
        .expect("variant document"),
        direction: None,
        revision: Revision::INITIAL,
        created_at: TimestampMillis::new(1),
        updated_at: TimestampMillis::new(1),
    };
    assert_eq!(
        policy::resolve_scene_text(&scene, std::slice::from_ref(&foreign)),
        Some("Base body.".to_owned())
    );
}

#[test]
fn generated_operation_keys_are_unique() {
    let first = DirectConversationLaunchRequest::new_operation_key();
    let second = DirectConversationLaunchRequest::new_operation_key();
    assert_ne!(first, second);
    assert_ne!(
        super::identity::launch_conversation_id(&first),
        super::identity::launch_conversation_id(&second)
    );
}

fn backend() -> AppBackend {
    AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend")
}

pub(crate) fn seed_named_character(database: &Database, name: &str) -> CharacterId {
    seed_named_character_with(database, name, |_| {})
}

pub(crate) fn seed_named_character_with(
    database: &Database,
    name: &str,
    mutate: impl FnOnce(&mut CharacterDefaults),
) -> CharacterId {
    let id = CharacterId::new();
    let mut defaults = CharacterDefaults::default();
    mutate(&mut defaults);
    let character = Character::new(
        id,
        CharacterProfile {
            name: name.into(),
            nickname: None,
            description: Some("A member of the cast".into()),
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

pub(crate) fn member(character_id: CharacterId, ordinal: u32) -> GroupMember {
    GroupMember {
        character_id,
        ordinal,
        muted: false,
        model_profile_override: None,
    }
}

pub(crate) fn group_starting_scene(text: &str) -> GroupStartingScene {
    GroupStartingScene {
        scene: Scene::new(
            SceneId::new(),
            SceneOwner::Group(GroupId::new()),
            0,
            SceneDocumentV1::new(vec![ScenePart::Text { text: text.into() }]).expect("document"),
            TimestampMillis::new(1),
        )
        .expect("scene"),
        variants: Vec::new(),
    }
}

pub(crate) fn seed_group(
    database: &Database,
    members: Vec<GroupMember>,
    starting_scene: Option<GroupStartingScene>,
    mutate: impl FnOnce(&mut GroupProfile),
) -> GroupId {
    let id = GroupId::new();
    let starting_scene = starting_scene.map(|mut starting| {
        starting.scene.owner = SceneOwner::Group(id);
        for variant in &mut starting.variants {
            variant.scene_id = starting.scene.id;
        }
        starting
    });
    let mut group =
        GroupProfile::new(id, "Cast".into(), members, TimestampMillis::new(1)).expect("group");
    group.starting_scene_id = starting_scene.as_ref().map(|starting| starting.scene.id);
    mutate(&mut group);
    GroupRepository::create(
        database,
        CreateGroupPlan {
            group,
            starting_scene,
        },
    )
    .expect("create group");
    id
}

pub(crate) fn two_member_group(database: &Database) -> GroupId {
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    )
}

fn group_request(group_id: GroupId, operation_key: &str) -> GroupConversationLaunchRequest {
    GroupConversationLaunchRequest {
        format_version: 1,
        title: "Session".into(),
        user: DirectUserParticipant {
            display_name: "Traveller".into(),
            authored_description: None,
        },
        group_id,
        persona: LaunchSelection::Inherit,
        operation_key: key(operation_key),
    }
}

fn group_plan_for(
    database: &Database,
    request: &GroupConversationLaunchRequest,
) -> CreateConversationPlan {
    ConversationLaunchPlanner::new(database)
        .prepare_group(request, NOW)
        .expect("prepare group launch")
        .into_parts()
        .0
}

fn group_details(plan: &CreateConversationPlan) -> &GroupConversationDetails {
    match &plan.kind {
        ConversationKind::Group(details) => details,
        ConversationKind::Direct(_) => panic!("group launch produced a direct conversation"),
    }
}

fn character_participants(
    plan: &CreateConversationPlan,
) -> Vec<&lettuce_conversations::ConversationParticipantDraft> {
    plan.participants
        .iter()
        .filter(|participant| participant.role == ParticipantRole::Character)
        .collect()
}

fn model_source_id(
    selection: &SnapshotSelection<lettuce_conversations::ModelSelectionSnapshot>,
) -> Option<ModelProfileId> {
    match selection {
        SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => {
            Some(model.source_id)
        }
        SnapshotSelection::Disabled => None,
    }
}

#[test]
fn a_group_with_a_starting_scene_materializes_it() {
    let backend = backend();
    let database = backend.database();
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        Some(group_starting_scene("A quiet harbour at dawn.")),
        |_| {},
    );
    let plan = group_plan_for(database, &group_request(group_id, "group-starting-scene"));
    let details = group_details(&plan);
    assert_eq!(details.group.chat_mode, GroupChatModeSnapshot::Roleplay);
    assert!(matches!(
        details.group.scene,
        SnapshotSelection::Inherited(_)
    ));
    assert_eq!(plan.initial_timeline.entries.len(), 1);
    assert_eq!(
        message_text(&plan.initial_timeline.entries[0].parts[0]),
        "A quiet harbour at dawn."
    );
    match &details.group.prompt {
        SnapshotSelection::Inherited(prompt) => {
            assert_eq!(prompt.purpose, PromptPurposeSnapshot::GroupRoleplay);
        }
        other => panic!("expected the roleplay group prompt, got {other:?}"),
    }
}

#[test]
fn a_roleplay_group_materializes_one_trimmed_scene_message_from_the_selected_variant() {
    let backend = backend();
    let database = backend.database();
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    let mut starting = group_starting_scene("  Base body.  ");
    let variant_id = SceneVariantId::new();
    starting.variants = vec![SceneVariant {
        id: variant_id,
        scene_id: starting.scene.id,
        ordinal: 0,
        content: SceneDocumentV1::new(vec![ScenePart::Text {
            text: "  Variant body.  ".into(),
        }])
        .expect("variant document"),
        direction: None,
        revision: Revision::INITIAL,
        created_at: TimestampMillis::new(1),
        updated_at: TimestampMillis::new(1),
    }];
    starting.scene.selected_variant_id = Some(variant_id);
    starting.scene.direction = Some("Keep it slow.".into());
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        Some(starting),
        |_| {},
    );
    let plan = group_plan_for(database, &group_request(group_id, "group-roleplay-scene"));
    let details = group_details(&plan);
    assert!(matches!(
        details.group.scene,
        SnapshotSelection::Inherited(_)
    ));
    assert_eq!(plan.initial_timeline.entries.len(), 1);
    let entry = &plan.initial_timeline.entries[0];
    assert_eq!(entry.role, MessageRole::Scene);
    assert_eq!(entry.author_participant_id, None);
    assert_eq!(entry.parts.len(), 1);
    assert_eq!(message_text(&entry.parts[0]), "Variant body.");
    assert!(matches!(
        entry.origin,
        InitialMessageOrigin::SelectedScene { .. }
    ));

    let launched = ConversationLaunchPlanner::new(database)
        .launch_group(&group_request(group_id, "group-roleplay-scene-launch"), NOW)
        .expect("launch");
    launched.value.validate().expect("aggregate validates");
    let timeline = ConversationReader::timeline_page(
        database,
        launched.value.conversation.id,
        launched.value.conversation.active_branch_id,
        &lettuce_types::PageRequest::default(),
    )
    .expect("timeline");
    assert_eq!(timeline.items.len(), 1);
    assert_eq!(timeline.items[0].message.role, MessageRole::Scene);
    assert!(matches!(
        timeline.items[0].initial_origin,
        Some(InitialMessageOrigin::SelectedScene { .. })
    ));
}

#[test]
fn a_group_launch_override_replaces_or_clears_the_group_starting_scene() {
    let backend = backend();
    let database = backend.database();
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        Some(group_starting_scene("A quiet harbour at dawn.")),
        |_| {},
    );
    let mut own = group_starting_scene("A rainy library.");
    own.scene.owner = SceneOwner::Group(group_id);
    let own_id = own.scene.id;
    let prepare = |key: &str, starting_scene| {
        ConversationLaunchPlanner::new(database)
            .prepare_group_with(
                &group_request(group_id, key),
                &crate::launch::GroupLaunchOverrides {
                    starting_scene,
                    ..Default::default()
                },
                NOW,
            )
            .expect("prepare group launch")
            .into_parts()
            .0
    };
    let plan = prepare("group-own-scene", Some(Some(own)));
    match &group_details(&plan).group.scene {
        SnapshotSelection::Inherited(scene) => assert_eq!(scene.source_id, own_id),
        other => panic!("expected the conversation's own scene, got {other:?}"),
    }
    assert_eq!(plan.initial_timeline.entries.len(), 1);
    assert_eq!(
        message_text(&plan.initial_timeline.entries[0].parts[0]),
        "A rainy library."
    );
    let plan = prepare("group-no-scene", Some(None));
    assert_eq!(
        group_details(&plan).group.scene,
        SnapshotSelection::Disabled
    );
    assert!(plan.initial_timeline.entries.is_empty());
}

#[test]
fn a_blank_group_scene_is_selected_without_a_timeline_entry() {
    let backend = backend();
    let database = backend.database();
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        Some(group_starting_scene("   ")),
        |_| {},
    );
    let plan = group_plan_for(database, &group_request(group_id, "group-blank-scene"));
    match &group_details(&plan).group.scene {
        SnapshotSelection::Inherited(scene) => assert_eq!(scene.title, "Scene 1"),
        other => panic!("expected an inherited scene, got {other:?}"),
    }
    assert!(plan.initial_timeline.entries.is_empty());
}

#[test]
fn an_archived_group_scene_degrades_to_no_scene() {
    let backend = backend();
    let database = backend.database();
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    let mut starting = group_starting_scene("A quiet harbour at dawn.");
    starting.scene.status = LifecycleStatus::Archived;
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        Some(starting),
        |_| {},
    );
    let plan = group_plan_for(database, &group_request(group_id, "group-archived-scene"));
    assert_eq!(
        group_details(&plan).group.scene,
        SnapshotSelection::Disabled
    );
    assert!(plan.initial_timeline.entries.is_empty());
}

#[test]
fn a_group_prompt_never_falls_back_to_a_member_direct_prompt() {
    let backend = backend();
    let database = backend.database();
    let direct_prompt = seed_prompt(database, "Member prompt", PromptPurpose::DirectChat);
    let first = seed_named_character_with(database, "Ada", |defaults| {
        defaults.direct_prompt_id = Some(direct_prompt);
    });
    let second = seed_named_character_with(database, "Bea", |defaults| {
        defaults.direct_prompt_id = Some(direct_prompt);
    });
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    );
    let plan = group_plan_for(
        database,
        &group_request(group_id, "group-prompt-tier-three"),
    );
    let details = group_details(&plan);
    match &details.group.prompt {
        SnapshotSelection::Inherited(prompt) => {
            assert_eq!(
                prompt.source_id,
                backend
                    .built_in_prompt_ids()
                    .get(BuiltInPromptId::GroupChatRoleplay)
            );
            assert_eq!(prompt.purpose, PromptPurposeSnapshot::GroupRoleplay);
        }
        other => panic!("expected the built-in group prompt, got {other:?}"),
    }
    for snapshot in &details.group.members {
        assert_eq!(snapshot.prompt, SnapshotSelection::Disabled);
    }
}

#[test]
fn the_roleplay_built_in_prompt_is_used_when_the_group_sets_none() {
    let backend = backend();
    let database = backend.database();
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    );
    let plan = group_plan_for(database, &group_request(group_id, "group-prompt-roleplay"));
    match &group_details(&plan).group.prompt {
        SnapshotSelection::Inherited(prompt) => {
            assert_eq!(
                prompt.source_id,
                backend
                    .built_in_prompt_ids()
                    .get(BuiltInPromptId::GroupChatRoleplay)
            );
            assert_eq!(prompt.purpose, PromptPurposeSnapshot::GroupRoleplay);
        }
        other => panic!("expected the built-in roleplay prompt, got {other:?}"),
    }
}

#[test]
fn legacy_group_prompt_defaults_are_ignored_even_when_active() {
    let backend = backend();
    let database = backend.database();
    let authored = seed_prompt(database, "Group prompt", PromptPurpose::GroupChatRoleplay);
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| group.group_roleplay_prompt_id = Some(authored),
    );
    let plan = group_plan_for(database, &group_request(group_id, "group-prompt-authored"));
    match &group_details(&plan).group.prompt {
        SnapshotSelection::Inherited(prompt) => assert_eq!(
            prompt.source_id,
            backend
                .built_in_prompt_ids()
                .get(BuiltInPromptId::GroupChatRoleplay)
        ),
        other => panic!("expected the built-in fallback, got {other:?}"),
    }

    PromptRepository::archive(database, authored, Revision::INITIAL, NOW).expect("archive prompt");
    let degraded = group_plan_for(database, &group_request(group_id, "group-prompt-archived"));
    match &group_details(&degraded).group.prompt {
        SnapshotSelection::Inherited(prompt) => assert_eq!(
            prompt.source_id,
            backend
                .built_in_prompt_ids()
                .get(BuiltInPromptId::GroupChatRoleplay)
        ),
        other => panic!("expected the built-in group prompt, got {other:?}"),
    }
}

#[test]
fn a_legacy_group_prompt_with_the_wrong_purpose_is_ignored() {
    let backend = backend();
    let database = backend.database();
    let wrong = seed_prompt(database, "Direct prompt", PromptPurpose::DirectChat);
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| group.group_roleplay_prompt_id = Some(wrong),
    );
    ConversationLaunchPlanner::new(database)
        .prepare_group(&group_request(group_id, "group-prompt-wrong"), NOW)
        .expect("unused legacy group prompt must not prevent launch");
}

#[test]
fn member_ordinals_are_reindexed_from_gapped_authored_ordinals() {
    let first = CharacterId::new();
    let second = CharacterId::new();
    let reindexed = policy::ordered_members(&[member(first, 7), member(second, 3)]);
    assert_eq!(
        reindexed
            .iter()
            .map(|value| (value.character_id, value.ordinal))
            .collect::<Vec<_>>(),
        vec![(second, 0), (first, 1)]
    );
}

#[test]
fn a_group_needs_two_members_and_one_unmuted_member() {
    let first = CharacterId::new();
    let second = CharacterId::new();
    assert_eq!(
        policy::member_shape(&[member(first, 0)]),
        policy::MemberShape::TooFew
    );
    let mut muted_first = member(first, 0);
    muted_first.muted = true;
    let mut muted_second = member(second, 1);
    muted_second.muted = true;
    assert_eq!(
        policy::member_shape(&[muted_first.clone(), muted_second]),
        policy::MemberShape::AllMuted
    );
    assert_eq!(
        policy::member_shape(&[muted_first, member(second, 1)]),
        policy::MemberShape::Launchable
    );
    let large_cast: Vec<GroupMember> = (0..300)
        .map(|ordinal| member(CharacterId::new(), ordinal as u32))
        .collect();
    assert_eq!(
        policy::member_shape(&large_cast),
        policy::MemberShape::Launchable
    );
}

#[test]
fn a_muted_member_stays_muted_and_enabled_in_the_launch() {
    let backend = backend();
    let database = backend.database();
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    let mut muted = member(second, 1);
    muted.muted = true;
    let group_id = seed_group(database, vec![member(first, 0), muted], None, |_| {});
    let plan = group_plan_for(database, &group_request(group_id, "group-muted-member"));
    let details = group_details(&plan);
    assert_eq!(
        details
            .group
            .members
            .iter()
            .map(|value| (value.ordinal, value.enabled, value.muted))
            .collect::<Vec<_>>(),
        vec![(0, true, false), (1, true, true)]
    );
    assert_eq!(
        character_participants(&plan)
            .iter()
            .map(|participant| (participant.ordinal, participant.enabled, participant.muted))
            .collect::<Vec<_>>(),
        vec![(1, true, false), (2, true, true)]
    );
}

#[test]
fn an_archived_group_or_member_character_is_rejected() {
    let backend = backend();
    let database = backend.database();
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    );
    CharacterRepository::archive(database, second, Revision::INITIAL, NOW)
        .expect("archive member character");
    assert_eq!(
        ConversationLaunchPlanner::new(database)
            .prepare_group(&group_request(group_id, "group-archived-member"), NOW)
            .expect_err("archived member"),
        ConversationLaunchError::MemberCharacterArchived {
            character_id: second
        }
    );

    let archived_group = two_member_group(database);
    GroupRepository::archive(database, archived_group, Revision::INITIAL, NOW).expect("archive");
    assert_eq!(
        ConversationLaunchPlanner::new(database)
            .prepare_group(&group_request(archived_group, "group-archived"), NOW)
            .expect_err("archived group"),
        ConversationLaunchError::GroupArchived {
            group_id: archived_group
        }
    );

    let missing = GroupId::new();
    assert_eq!(
        ConversationLaunchPlanner::new(database)
            .prepare_group(&group_request(missing, "group-missing"), NOW)
            .expect_err("missing group"),
        ConversationLaunchError::GroupNotFound { group_id: missing }
    );
}

#[test]
fn member_models_prefer_the_override_then_the_character_default_and_never_the_app_default() {
    let backend = backend();
    let database = backend.database();
    let application = seed_model(database, ProviderProtocol::OpenAiCompatible, "openrouter");
    let character_model = seed_model(database, ProviderProtocol::Gemini, "gemini");
    let override_model = seed_model(database, ProviderProtocol::Anthropic, "anthropic");
    set_application_default_model(database, application);
    let first = seed_named_character_with(database, "Ada", |defaults| {
        defaults.model_profile_id = Some(character_model);
    });
    let second = seed_named_character(database, "Bea");
    let third = seed_named_character(database, "Cai");
    let mut overridden = member(second, 1);
    overridden.model_profile_override = Some(override_model);
    let group_id = seed_group(
        database,
        vec![member(first, 0), overridden, member(third, 2)],
        None,
        |_| {},
    );
    let plan = group_plan_for(database, &group_request(group_id, "group-member-models"));
    let details = group_details(&plan);
    match &details.group.members[0].model_override {
        SnapshotSelection::Inherited(model) => assert_eq!(model.source_id, character_model),
        other => panic!("expected the character default model, got {other:?}"),
    }
    match &details.group.members[1].model_override {
        SnapshotSelection::Explicit(model) => {
            assert_eq!(model.source_id, override_model);
            assert_eq!(model.provider_protocol, ProviderProtocol::Anthropic);
        }
        other => panic!("expected the member override model, got {other:?}"),
    }
    assert_eq!(
        details.group.members[2].model_override,
        SnapshotSelection::Disabled
    );
    match &details.group.model {
        SnapshotSelection::Inherited(model) => assert_eq!(model.source_id, application),
        other => panic!("expected the application default model, got {other:?}"),
    }
    assert_eq!(
        character_participants(&plan)
            .iter()
            .map(|participant| participant.model_selection.clone())
            .collect::<Vec<_>>(),
        details
            .group
            .members
            .iter()
            .map(|value| value.model_override.clone())
            .collect::<Vec<_>>()
    );
    let sources: Vec<SnapshotSource> = ConversationLaunchPlanner::new(database)
        .prepare_group(&group_request(group_id, "group-member-models"), NOW)
        .expect("prepare")
        .into_parts()
        .1
        .iter()
        .map(|draft| draft.source)
        .collect();
    assert_eq!(
        sources
            .iter()
            .filter(|source| matches!(source, SnapshotSource::Model(_)))
            .count(),
        3
    );
}

#[test]
fn a_group_without_an_application_default_model_has_no_group_model() {
    let backend = backend();
    let database = backend.database();
    let group_id = two_member_group(database);
    let plan = group_plan_for(database, &group_request(group_id, "group-model-disabled"));
    assert_eq!(
        group_details(&plan).group.model,
        SnapshotSelection::Disabled
    );
}

#[test]
fn a_shared_member_model_is_staged_once() {
    let backend = backend();
    let database = backend.database();
    let shared = seed_model(database, ProviderProtocol::Gemini, "gemini");
    let first = seed_named_character_with(database, "Ada", |defaults| {
        defaults.model_profile_id = Some(shared);
    });
    let second = seed_named_character_with(database, "Bea", |defaults| {
        defaults.model_profile_id = Some(shared);
    });
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    );
    let drafts = ConversationLaunchPlanner::new(database)
        .prepare_group(&group_request(group_id, "group-shared-model"), NOW)
        .expect("prepare")
        .into_parts()
        .1;
    assert_eq!(
        drafts
            .iter()
            .filter(|draft| matches!(draft.source, SnapshotSource::Model(_)))
            .count(),
        1
    );
}

#[test]
fn disabling_character_lorebooks_empties_member_scopes_but_keeps_the_group_and_persona_scopes() {
    let backend = backend();
    let database = backend.database();
    let group_book = seed_lorebook(database, "Group");
    let member_book = seed_lorebook(database, "Member");
    let persona_book = seed_lorebook(database, "Persona");
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    CharacterLorebookBindingRepository::bind_character_lorebook(
        database,
        first,
        Revision::INITIAL,
        LorebookBindingCreate {
            lorebook_id: member_book,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind member book");
    let persona_id = seed_persona(database, "Traveller");
    PersonaLorebookBindingRepository::bind_persona_lorebook(
        database,
        persona_id,
        Revision::INITIAL,
        LorebookBindingCreate {
            lorebook_id: persona_book,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind persona book");

    let live = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    );
    GroupLorebookBindingRepository::bind_group_lorebook(
        database,
        live,
        Revision::INITIAL,
        LorebookBindingCreate {
            lorebook_id: group_book,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind group book");
    let mut request = group_request(live, "group-books-live");
    request.persona = LaunchSelection::Explicit(persona_id);
    let plan = group_plan_for(database, &request);
    let details = group_details(&plan);
    assert_eq!(
        lorebook_names(&details.group.lorebooks),
        Some(vec!["Group".to_owned()])
    );
    assert!(details.group.lorebooks.is_explicit());
    assert_eq!(
        lorebook_names(&details.group.members[0].lorebooks),
        Some(vec!["Member".to_owned()])
    );
    assert_eq!(
        lorebook_names(&details.group.members[1].lorebooks),
        Some(Vec::new())
    );
    match &details.group.persona {
        SnapshotSelection::Explicit(persona) => assert_eq!(
            lorebook_names(&persona.lorebooks),
            Some(vec!["Persona".to_owned()])
        ),
        other => panic!("expected an explicit persona, got {other:?}"),
    }

    let disabled = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| group.disable_character_lorebooks = true,
    );
    GroupLorebookBindingRepository::bind_group_lorebook(
        database,
        disabled,
        Revision::INITIAL,
        LorebookBindingCreate {
            lorebook_id: group_book,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind group book");
    let mut request = group_request(disabled, "group-books-disabled");
    request.persona = LaunchSelection::Explicit(persona_id);
    let plan = group_plan_for(database, &request);
    let details = group_details(&plan);
    assert!(details.group.disable_character_lorebook);
    for snapshot in &details.group.members {
        assert_eq!(snapshot.lorebooks, SnapshotSelection::Disabled);
    }
    assert_eq!(
        lorebook_names(&details.group.lorebooks),
        Some(vec!["Group".to_owned()])
    );
    match &details.group.persona {
        SnapshotSelection::Explicit(persona) => assert_eq!(
            lorebook_names(&persona.lorebooks),
            Some(vec!["Persona".to_owned()])
        ),
        other => panic!("expected an explicit persona, got {other:?}"),
    }
}

#[test]
fn an_archived_group_bound_lorebook_is_skipped() {
    let backend = backend();
    let database = backend.database();
    let kept = seed_lorebook(database, "Kept");
    let archived = seed_lorebook(database, "Archived");
    let group_id = two_member_group(database);
    let bound = GroupLorebookBindingRepository::bind_group_lorebook(
        database,
        group_id,
        Revision::INITIAL,
        LorebookBindingCreate {
            lorebook_id: kept,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind kept");
    GroupLorebookBindingRepository::bind_group_lorebook(
        database,
        group_id,
        bound.owner_revision,
        LorebookBindingCreate {
            lorebook_id: archived,
            target: BindingInsertionTarget::Append,
        },
        NOW,
    )
    .expect("bind archived");
    LorebookRepository::archive(database, archived, Revision::INITIAL, NOW).expect("archive book");
    let plan = group_plan_for(database, &group_request(group_id, "group-archived-book"));
    assert_eq!(
        lorebook_names(&group_details(&plan).group.lorebooks),
        Some(vec!["Kept".to_owned()])
    );
}

#[test]
fn group_persona_resolution_covers_explicit_inherited_and_disabled() {
    let backend = backend();
    let database = backend.database();
    let group_id = two_member_group(database);
    let persona_id = seed_persona(database, "Traveller");

    let mut explicit = group_request(group_id, "group-persona-explicit");
    explicit.persona = LaunchSelection::Explicit(persona_id);
    assert!(matches!(
        group_details(&group_plan_for(database, &explicit))
            .group
            .persona,
        SnapshotSelection::Explicit(_)
    ));

    let inherit = group_request(group_id, "group-persona-inherit-none");
    assert_eq!(
        group_details(&group_plan_for(database, &inherit))
            .group
            .persona,
        SnapshotSelection::Disabled
    );

    let default_revision = PersonaRepository::get_default_snapshot(database)
        .expect("default snapshot")
        .state
        .revision;
    PersonaRepository::set_default(database, persona_id, default_revision, NOW)
        .expect("set default");
    let inherited = group_request(group_id, "group-persona-inherited");
    assert!(matches!(
        group_details(&group_plan_for(database, &inherited))
            .group
            .persona,
        SnapshotSelection::Inherited(_)
    ));

    let mut disabled = group_request(group_id, "group-persona-disabled");
    disabled.persona = LaunchSelection::Disabled;
    assert_eq!(
        group_details(&group_plan_for(database, &disabled))
            .group
            .persona,
        SnapshotSelection::Disabled
    );
}

#[test]
fn a_blank_title_derivation_matches_the_legacy_cast_naming() {
    assert_eq!(
        policy::derive_group_title(&["Ada".into(), "Bea".into()], 1024),
        "Ada, Bea"
    );
    assert_eq!(
        policy::derive_group_title(&["Ada".into(), "Bea".into(), "Cai".into()], 1024),
        "Ada, Bea, Cai"
    );
    assert_eq!(
        policy::derive_group_title(
            &["Ada".into(), "Bea".into(), "Cai".into(), "Dee".into()],
            1024
        ),
        "Ada, Bea & 2 others"
    );
    assert!(policy::derive_group_title(&["x".repeat(4_000)], 1024).len() <= 1024);
}

#[test]
fn a_blank_group_title_falls_back_to_the_group_name() {
    let backend = backend();
    let database = backend.database();
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| group.name = "Harbour Crew".into(),
    );
    let mut blank = group_request(group_id, "group-title-blank");
    blank.title = "   ".into();
    assert_eq!(group_plan_for(database, &blank).title, "Harbour Crew");

    let mut empty = group_request(group_id, "group-title-empty");
    empty.title = String::new();
    assert_eq!(group_plan_for(database, &empty).title, "Harbour Crew");

    let authored = group_request(group_id, "group-title-authored");
    assert_eq!(group_plan_for(database, &authored).title, "Session");
}

#[test]
fn the_participant_policy_document_mirrors_the_character_participants() {
    let backend = backend();
    let database = backend.database();
    let model = seed_model(database, ProviderProtocol::Gemini, "gemini");
    let first = seed_named_character_with(database, "Ada", |defaults| {
        defaults.model_profile_id = Some(model);
    });
    let second = seed_named_character(database, "Bea");
    let mut muted = member(second, 1);
    muted.muted = true;
    let group_id = seed_group(database, vec![member(first, 0), muted], None, |_| {});
    let plan = group_plan_for(database, &group_request(group_id, "group-policy-mirror"));
    let details = group_details(&plan);
    let policy_members = &details.initial_participant_policy.members;
    let participants = character_participants(&plan);
    assert_eq!(policy_members.len(), participants.len());
    for (policy, participant) in policy_members.iter().zip(participants) {
        assert_eq!(policy.participant_id, participant.id);
        assert_eq!(policy.enabled, participant.enabled);
        assert_eq!(policy.muted, participant.muted);
        assert_eq!(policy.model_override, participant.model_selection);
    }
    assert_eq!(
        details.initial_participant_policy.revision,
        Revision::INITIAL
    );
    assert_eq!(details.initial_participant_policy.created_at, NOW);
    assert_eq!(details.initial_participant_policy.updated_at, NOW);
    assert_eq!(
        model_source_id(&details.group.members[0].model_override),
        Some(model)
    );
}

#[test]
fn the_group_memory_policy_lands_in_the_frozen_snapshot() {
    let backend = backend();
    let database = backend.database();
    let stored_settings = GlobalSettingsStore::load(database).expect("settings");
    let mut settings = stored_settings.settings.clone();
    settings.dynamic_memory.max_entries = 17;
    settings.dynamic_memory.retrieval_limit = 3;
    let inherited_settings = GlobalSettingsStore::save(
        database,
        settings,
        stored_settings.default_model_profile_id,
        stored_settings.revision,
    )
    .expect("save group dynamic policy");
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| group.memory_policy = MemoryPolicy::Dynamic,
    );
    let plan = group_plan_for(database, &group_request(group_id, "group-memory"));
    match &group_details(&plan).group.memory {
        SnapshotSelection::Inherited(memory) => {
            assert_eq!(memory.mode, MemoryModeSnapshot::Dynamic);
            assert!(memory.selected_revision_ids.is_empty());
            assert!(memory.policy_ref.is_none());
            let policy = memory.dynamic_policy.as_ref().expect("dynamic policy");
            assert_eq!(policy.max_entries, 17);
            assert_eq!(policy.retrieval_limit, 3);
        }
        other => panic!("expected inherited memory, got {other:?}"),
    }

    let mut settings = inherited_settings.settings;
    let mut group_policy = settings.dynamic_memory.clone();
    group_policy.max_entries = 29;
    group_policy.retrieval_limit = 7;
    settings.group_dynamic_memory = Some(group_policy);
    let override_settings = GlobalSettingsStore::save(
        database,
        settings,
        inherited_settings.default_model_profile_id,
        inherited_settings.revision,
    )
    .expect("save group override");
    let created = ConversationLaunchPlanner::new(database)
        .launch_group(
            &group_request(group_id, "group-memory-override"),
            TimestampMillis::new(NOW.get() + 1),
        )
        .expect("launch group with memory override");
    let ConversationKind::Group(created_details) = &created.value.conversation.kind else {
        panic!("group launch produced a direct conversation");
    };
    let SnapshotSelection::Inherited(created_memory) = &created_details.group.memory else {
        panic!("expected inherited group memory");
    };
    let created_policy = created_memory
        .dynamic_policy
        .as_ref()
        .expect("group dynamic policy");
    assert_eq!(created_policy.max_entries, 29);
    assert_eq!(created_policy.retrieval_limit, 7);

    let mut changed_settings = override_settings.settings;
    let changed_group_policy = changed_settings
        .group_dynamic_memory
        .as_mut()
        .expect("group override");
    changed_group_policy.max_entries = 41;
    changed_group_policy.retrieval_limit = 9;
    GlobalSettingsStore::save(
        database,
        changed_settings,
        override_settings.default_model_profile_id,
        override_settings.revision,
    )
    .expect("change group override after launch");
    let hydrated = ConversationReader::get(database, created.value.conversation.id)
        .expect("hydrate launched group");
    let ConversationKind::Group(hydrated_details) = &hydrated.conversation.kind else {
        panic!("group conversation hydrated as direct");
    };
    let SnapshotSelection::Inherited(hydrated_memory) = &hydrated_details.group.memory else {
        panic!("expected hydrated group memory");
    };
    let hydrated_policy = hydrated_memory
        .dynamic_policy
        .as_ref()
        .expect("hydrated group dynamic policy");
    assert_eq!(hydrated_policy.max_entries, 29);
    assert_eq!(hydrated_policy.retrieval_limit, 7);
}

#[test]
fn two_group_planner_runs_on_identical_state_are_byte_identical() {
    let backend = backend();
    let database = backend.database();
    let group_id = two_member_group(database);
    let launch = group_request(group_id, "group-determinism");
    assert_eq!(
        group_plan_for(database, &launch),
        group_plan_for(database, &launch)
    );
}

#[test]
fn an_identical_group_retry_replays_a_single_conversation() {
    let backend = backend();
    let database = backend.database();
    let group_id = two_member_group(database);
    let launch = group_request(group_id, "group-idempotent");
    let planner = ConversationLaunchPlanner::new(database);
    let first = planner.launch_group(&launch, NOW).expect("first launch");
    let second = planner
        .launch_group(&launch, TimestampMillis::new(2_000))
        .expect("replayed launch");
    assert_eq!(first.value.conversation.id, second.value.conversation.id);
    assert_eq!(first.operation.id, second.operation.id);
    assert_eq!(
        ConversationReader::page(
            database,
            &lettuce_conversations::ConversationQuery::default()
        )
        .expect("page")
        .items
        .len(),
        1
    );
}

#[test]
fn reusing_a_group_key_after_a_source_edit_conflicts() {
    let backend = backend();
    let database = backend.database();
    let group_id = two_member_group(database);
    let launch = group_request(group_id, "group-conflicting");
    let planner = ConversationLaunchPlanner::new(database);
    planner.launch_group(&launch, NOW).expect("first launch");
    GroupRepository::rename(
        database,
        group_id,
        Revision::INITIAL,
        "Renamed cast".into(),
        NOW,
    )
    .expect("rename group");
    assert_eq!(
        planner
            .launch_group(&launch, TimestampMillis::new(2_000))
            .expect_err("conflict"),
        ConversationLaunchError::CreateConflict
    );
}

#[test]
fn retrying_a_group_launch_after_the_group_is_archived_reports_the_existing_conversation() {
    let backend = backend();
    let database = backend.database();
    let group_id = two_member_group(database);
    let launch = group_request(group_id, "group-already-launched");
    let planner = ConversationLaunchPlanner::new(database);
    let created = planner.launch_group(&launch, NOW).expect("first launch");
    GroupRepository::archive(database, group_id, Revision::INITIAL, NOW).expect("archive group");
    assert_eq!(
        planner
            .launch_group(&launch, TimestampMillis::new(2_000))
            .expect_err("already launched"),
        ConversationLaunchError::AlreadyLaunched {
            conversation_id: created.value.conversation.id
        }
    );
}

#[test]
fn group_source_drift_between_the_two_reads_is_detected() {
    let group_id = GroupId::new();
    let character_id = CharacterId::new();
    let persona_id = PersonaId::new();
    assert_eq!(
        policy::detect_group_source_drift(
            (group_id, Revision::INITIAL, Revision::INITIAL),
            &[(character_id, Revision::INITIAL, Revision::INITIAL)],
            Some((persona_id, Revision::INITIAL, Revision::INITIAL)),
        ),
        None
    );
    assert_eq!(
        policy::detect_group_source_drift(
            (group_id, Revision::INITIAL, Revision::new(2)),
            &[],
            None,
        ),
        Some(SnapshotSource::Group(group_id))
    );
    assert_eq!(
        policy::detect_group_source_drift(
            (group_id, Revision::INITIAL, Revision::INITIAL),
            &[(character_id, Revision::INITIAL, Revision::new(4))],
            None,
        ),
        Some(SnapshotSource::Character(character_id))
    );
    assert_eq!(
        policy::detect_group_source_drift(
            (group_id, Revision::INITIAL, Revision::INITIAL),
            &[],
            Some((persona_id, Revision::INITIAL, Revision::new(3))),
        ),
        Some(SnapshotSource::Persona(persona_id))
    );
}

#[test]
fn a_companion_member_character_joins_as_a_normal_member() {
    let backend = backend();
    let database = backend.database();
    let first = seed_named_character(database, "Ada");
    let companion = seed_named_character_with(database, "Bea", |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
    });
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(companion, 1)],
        None,
        |_| {},
    );
    let launch = ConversationLaunchPlanner::new(database)
        .prepare_group(&group_request(group_id, "group-companion-member"), NOW)
        .expect("companion member launches like any member");
    assert!(launch.plan().participants.iter().any(|participant| {
        participant.source == lettuce_conversations::ParticipantSource::Character(companion)
    }));
}

#[test]
fn member_lorebook_scopes_have_no_aggregate_count_limit() {
    let backend = backend();
    let database = backend.database();
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    let per_member = 65;
    for (slot, character_id) in [first, second].into_iter().enumerate() {
        let mut revision = Revision::INITIAL;
        for index in 0..per_member {
            let book = seed_lorebook(database, &format!("Book {slot}-{index}"));
            revision = CharacterLorebookBindingRepository::bind_character_lorebook(
                database,
                character_id,
                revision,
                LorebookBindingCreate {
                    lorebook_id: book,
                    target: BindingInsertionTarget::Append,
                },
                NOW,
            )
            .expect("bind")
            .owner_revision;
        }
    }
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    );
    ConversationLaunchPlanner::new(database)
        .prepare_group(&group_request(group_id, "group-books-aggregate"), NOW)
        .expect("130 member lorebooks launch");
}

#[test]
fn a_missing_built_in_group_prompt_is_reported_instead_of_being_skipped() {
    let database = database();
    let first = seed_named_character(&database, "Ada");
    let second = seed_named_character(&database, "Bea");
    let group_id = seed_group(
        &database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    );
    assert_eq!(
        ConversationLaunchPlanner::new(&database)
            .prepare_group(
                &group_request(group_id, "group-prompt-missing-built-in"),
                NOW
            )
            .expect_err("missing built-in prompt"),
        ConversationLaunchError::BuiltInPromptMissing {
            purpose: PromptPurpose::GroupChatRoleplay
        }
    );
}

#[test]
fn a_member_without_any_model_falls_back_to_the_group_model() {
    let backend = backend();
    let database = backend.database();
    let application = seed_model(database, ProviderProtocol::OpenAiCompatible, "openrouter");
    set_application_default_model(database, application);
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    );
    let plan = group_plan_for(database, &group_request(group_id, "group-model-fallback"));
    let details = group_details(&plan);
    for snapshot in &details.group.members {
        assert_eq!(snapshot.model_override, SnapshotSelection::Disabled);
    }
    match &details.group.model {
        SnapshotSelection::Inherited(model) => assert_eq!(model.source_id, application),
        other => panic!("expected the application default model, got {other:?}"),
    }
}

#[test]
fn a_broken_application_default_is_untouched_when_no_group_operation_needs_it() {
    let backend = backend();
    let database = backend.database();
    let broken = seed_model_with(
        database,
        ProviderProtocol::Anthropic,
        "anthropic",
        ModelKind::Chat,
        false,
    );
    set_application_default_model(database, broken);
    let usable = seed_model(database, ProviderProtocol::Gemini, "gemini");
    let first = seed_named_character_with(database, "Ada", |defaults| {
        defaults.model_profile_id = Some(usable);
    });
    let second = seed_named_character(database, "Bea");
    let mut overridden = member(second, 1);
    overridden.model_profile_override = Some(usable);
    let group_id = seed_group(
        database,
        vec![member(first, 0), overridden],
        None,
        |group| group.speaker_selection = lettuce_characters::SpeakerSelection::RoundRobin,
    );
    let plan = group_plan_for(database, &group_request(group_id, "group-model-unneeded"));
    assert_eq!(
        group_details(&plan).group.model,
        SnapshotSelection::Disabled
    );
}

#[test]
fn a_broken_application_default_is_rejected_when_llm_speaker_selection_needs_it() {
    let backend = backend();
    let database = backend.database();
    let broken = seed_model_with(
        database,
        ProviderProtocol::Anthropic,
        "anthropic",
        ModelKind::Chat,
        false,
    );
    set_application_default_model(database, broken);
    let usable = seed_model(database, ProviderProtocol::Gemini, "gemini");
    let first = seed_named_character_with(database, "Ada", |defaults| {
        defaults.model_profile_id = Some(usable);
    });
    let second = seed_named_character(database, "Bea");
    let mut overridden = member(second, 1);
    overridden.model_profile_override = Some(usable);
    let group_id = seed_group(database, vec![member(first, 0), overridden], None, |_| {});
    let provider_account_id = ModelProfileRepository::get(database, broken)
        .expect("profile")
        .expect("profile exists")
        .provider_account_id;
    assert_eq!(
        ConversationLaunchPlanner::new(database)
            .prepare_group(&group_request(group_id, "group-speaker-model-needed"), NOW)
            .expect_err("disabled speaker-selection provider"),
        ConversationLaunchError::ProviderDisabled {
            provider_account_id
        }
    );
}

#[test]
fn a_broken_application_default_is_rejected_when_a_member_needs_it() {
    let backend = backend();
    let database = backend.database();
    let broken = seed_model_with(
        database,
        ProviderProtocol::Anthropic,
        "anthropic",
        ModelKind::Chat,
        false,
    );
    set_application_default_model(database, broken);
    let usable = seed_model(database, ProviderProtocol::Gemini, "gemini");
    let first = seed_named_character_with(database, "Ada", |defaults| {
        defaults.model_profile_id = Some(usable);
    });
    let second = seed_named_character(database, "Bea");
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    );
    let provider_account_id = ModelProfileRepository::get(database, broken)
        .expect("profile")
        .expect("profile exists")
        .provider_account_id;
    assert_eq!(
        ConversationLaunchPlanner::new(database)
            .prepare_group(&group_request(group_id, "group-model-needed"), NOW)
            .expect_err("disabled provider"),
        ConversationLaunchError::ProviderDisabled {
            provider_account_id
        }
    );
}

#[test]
fn a_group_scene_never_speaks_its_direction() {
    let mut scene = text_scene(CharacterId::new(), 0, "   ");
    scene.direction = Some("  Keep it slow.  ".into());
    assert_eq!(
        policy::resolve_scene_text(&scene, &[]),
        Some("Keep it slow.".to_owned())
    );
    assert_eq!(policy::resolve_group_scene_text(&scene, &[]), None);

    let backend = backend();
    let database = backend.database();
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    let mut starting = group_starting_scene("   ");
    starting.scene.direction = Some("Keep it slow.".into());
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        Some(starting),
        |_| {},
    );
    let plan = group_plan_for(database, &group_request(group_id, "group-scene-direction"));
    assert!(plan.initial_timeline.entries.is_empty());
    match &group_details(&plan).group.scene {
        SnapshotSelection::Inherited(scene) => assert_eq!(scene.title, "Scene 1"),
        other => panic!("expected an inherited scene, got {other:?}"),
    }
}

#[test]
fn the_group_profile_persona_sits_between_the_request_and_the_application_default() {
    let backend = backend();
    let database = backend.database();
    let authored = seed_persona(database, "Cartographer");
    let application = seed_persona(database, "Traveller");
    let default_revision = PersonaRepository::get_default_snapshot(database)
        .expect("default snapshot")
        .state
        .revision;
    PersonaRepository::set_default(database, application, default_revision, NOW)
        .expect("set default");
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");

    let explicit = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| group.persona = Selection::Explicit(authored),
    );
    match &group_details(&group_plan_for(
        database,
        &group_request(explicit, "group-persona-profile"),
    ))
    .group
    .persona
    {
        SnapshotSelection::Inherited(persona) => assert_eq!(persona.source_id, authored),
        other => panic!("expected the group profile persona, got {other:?}"),
    }

    let mut overridden = group_request(explicit, "group-persona-request-wins");
    overridden.persona = LaunchSelection::Explicit(application);
    match &group_details(&group_plan_for(database, &overridden))
        .group
        .persona
    {
        SnapshotSelection::Explicit(persona) => assert_eq!(persona.source_id, application),
        other => panic!("expected the requested persona, got {other:?}"),
    }

    let disabled = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| group.persona = Selection::Disabled,
    );
    assert_eq!(
        group_details(&group_plan_for(
            database,
            &group_request(disabled, "group-persona-profile-off")
        ))
        .group
        .persona,
        SnapshotSelection::Disabled
    );
}

#[test]
fn a_member_carries_its_own_group_prompt() {
    let backend = backend();
    let database = backend.database();
    let roleplay = seed_prompt(
        database,
        "Member roleplay",
        PromptPurpose::GroupChatRoleplay,
    );
    let first = seed_named_character_with(database, "Ada", |defaults| {
        defaults.group_roleplay_prompt_id = Some(roleplay);
    });
    let second = seed_named_character(database, "Bea");
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    );
    let plan = group_plan_for(database, &group_request(group_id, "group-member-prompt"));
    let details = group_details(&plan);
    match &details.group.members[0].prompt {
        SnapshotSelection::Inherited(prompt) => {
            assert_eq!(prompt.source_id, roleplay);
            assert_eq!(prompt.purpose, PromptPurposeSnapshot::GroupRoleplay);
        }
        other => panic!("expected the member group prompt, got {other:?}"),
    }
    assert_eq!(details.group.members[1].prompt, SnapshotSelection::Disabled);

    let roleplay_group = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    );
    let plan = group_plan_for(
        database,
        &group_request(roleplay_group, "group-member-prompt-roleplay"),
    );
    match &group_details(&plan).group.members[0].prompt {
        SnapshotSelection::Inherited(prompt) => {
            assert_eq!(prompt.source_id, roleplay);
            assert_eq!(prompt.purpose, PromptPurposeSnapshot::GroupRoleplay);
        }
        other => panic!("expected the member roleplay prompt, got {other:?}"),
    }
}

#[test]
fn an_archived_member_prompt_degrades_while_dangling_and_mismatched_ones_error() {
    let backend = backend();
    let database = backend.database();
    let archived = seed_prompt(
        database,
        "Member archived",
        PromptPurpose::GroupChatRoleplay,
    );
    let first = seed_named_character_with(database, "Ada", |defaults| {
        defaults.group_roleplay_prompt_id = Some(archived);
    });
    let second = seed_named_character(database, "Bea");
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    );
    PromptRepository::archive(database, archived, Revision::INITIAL, NOW).expect("archive prompt");
    let plan = group_plan_for(
        database,
        &group_request(group_id, "group-member-prompt-archived"),
    );
    assert_eq!(
        group_details(&plan).group.members[0].prompt,
        SnapshotSelection::Disabled
    );

    let dangling = lettuce_types::PromptDocumentId::new();
    let third = seed_named_character_with(database, "Cai", |defaults| {
        defaults.group_roleplay_prompt_id = Some(dangling);
    });
    let dangling_group = seed_group(
        database,
        vec![member(second, 0), member(third, 1)],
        None,
        |_| {},
    );
    assert_eq!(
        ConversationLaunchPlanner::new(database)
            .prepare_group(
                &group_request(dangling_group, "group-member-prompt-dangling"),
                NOW
            )
            .expect_err("dangling member prompt"),
        ConversationLaunchError::PromptNotFound {
            prompt_id: dangling
        }
    );

    let wrong = seed_prompt(database, "Member direct", PromptPurpose::DirectChat);
    let fourth = seed_named_character_with(database, "Dee", |defaults| {
        defaults.group_roleplay_prompt_id = Some(wrong);
    });
    let wrong_group = seed_group(
        database,
        vec![member(second, 0), member(fourth, 1)],
        None,
        |_| {},
    );
    assert_eq!(
        ConversationLaunchPlanner::new(database)
            .prepare_group(
                &group_request(wrong_group, "group-member-prompt-wrong"),
                NOW
            )
            .expect_err("mismatched member prompt"),
        ConversationLaunchError::PromptWrongPurpose { prompt_id: wrong }
    );
}

#[test]
fn one_prompt_document_shared_by_members_and_the_group_is_staged_once() {
    let backend = backend();
    let database = backend.database();
    let shared = seed_prompt(
        database,
        "Shared group prompt",
        PromptPurpose::GroupChatRoleplay,
    );
    let first = seed_named_character_with(database, "Ada", |defaults| {
        defaults.group_roleplay_prompt_id = Some(shared);
    });
    let second = seed_named_character_with(database, "Bea", |defaults| {
        defaults.group_roleplay_prompt_id = Some(shared);
    });
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| group.group_roleplay_prompt_id = Some(shared),
    );
    let request = group_request(group_id, "group-prompt-shared");
    let plan = group_plan_for(database, &request);
    let details = group_details(&plan);
    for snapshot in &details.group.members {
        match &snapshot.prompt {
            SnapshotSelection::Inherited(prompt) => assert_eq!(prompt.source_id, shared),
            other => panic!("expected the shared member prompt, got {other:?}"),
        }
    }
    let drafts = ConversationLaunchPlanner::new(database)
        .prepare_group(&request, NOW)
        .expect("prepare")
        .into_parts()
        .1;
    assert_eq!(
        drafts
            .iter()
            .filter(|draft| draft.source == SnapshotSource::Prompt(shared))
            .count(),
        1
    );
}

#[test]
fn changing_a_member_prompt_conflicts_on_the_same_operation_key() {
    let backend = backend();
    let database = backend.database();
    let prompt_id = seed_prompt(
        database,
        "Member conversational",
        PromptPurpose::GroupChatRoleplay,
    );
    let first = seed_named_character(database, "Ada");
    let second = seed_named_character(database, "Bea");
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    );
    let launch = group_request(group_id, "group-member-prompt-digest");
    let planner = ConversationLaunchPlanner::new(database);
    planner.launch_group(&launch, NOW).expect("first launch");

    let mut defaults = CharacterRepository::get(database, first)
        .expect("character")
        .expect("character exists")
        .character
        .defaults;
    defaults.group_roleplay_prompt_id = Some(prompt_id);
    CharacterRepository::update_defaults(database, first, Revision::INITIAL, defaults, NOW)
        .expect("update defaults");
    assert_eq!(
        planner
            .launch_group(&launch, TimestampMillis::new(2_000))
            .expect_err("conflict"),
        ConversationLaunchError::CreateConflict
    );
}

#[test]
fn a_group_conversation_with_member_prompts_hydrates_from_the_database() {
    let backend = backend();
    let database = backend.database();
    let member_prompt = seed_prompt(
        database,
        "Member conversational",
        PromptPurpose::GroupChatRoleplay,
    );
    let group_prompt = seed_prompt(
        database,
        "Group conversational",
        PromptPurpose::GroupChatRoleplay,
    );
    let first = seed_named_character_with(database, "Ada", |defaults| {
        defaults.group_roleplay_prompt_id = Some(member_prompt);
    });
    let second = seed_named_character(database, "Bea");
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| group.group_roleplay_prompt_id = Some(group_prompt),
    );
    let created = ConversationLaunchPlanner::new(database)
        .launch_group(&group_request(group_id, "group-member-prompt-hydrate"), NOW)
        .expect("launch");
    created.value.validate().expect("aggregate validates");
    let hydrated = ConversationReader::get(database, created.value.conversation.id)
        .expect("hydrate conversation");
    let details = match &hydrated.conversation.kind {
        ConversationKind::Group(details) => details,
        ConversationKind::Direct(_) => panic!("group launch hydrated as a direct conversation"),
    };
    match &details.group.members[0].prompt {
        SnapshotSelection::Inherited(prompt) => assert_eq!(prompt.source_id, member_prompt),
        other => panic!("expected the member prompt to survive hydration, got {other:?}"),
    }
    assert_eq!(details.group.members[1].prompt, SnapshotSelection::Disabled);
    match &details.group.prompt {
        SnapshotSelection::Inherited(prompt) => assert_eq!(
            prompt.source_id,
            backend
                .built_in_prompt_ids()
                .get(BuiltInPromptId::GroupChatRoleplay)
        ),
        other => panic!("expected the built-in fallback, got {other:?}"),
    }
}

#[test]
fn the_app_backend_exposes_the_group_launch() {
    let backend = backend();
    let group_id = two_member_group(backend.database());
    let result = backend
        .launch_group_conversation(&group_request(group_id, "backend-group-launch"), NOW)
        .expect("launch");
    result.value.validate().expect("aggregate validates");
    assert_eq!(result.value.conversation.participants.len(), 3);
    assert_eq!(
        result.value.conversation.id,
        super::identity::launch_conversation_id(&key("backend-group-launch"))
    );
}
use std::collections::VecDeque;
use std::sync::Mutex;

pub(crate) fn sync_prompts(from: &Database, to: &Database, at: i64) {
    use lettuce_sync::{IncomingBatchState, IncomingChangeRepository, LocalChangeJournal};
    from.journal_current_state(TimestampMillis::new(at))
        .expect("scan source");
    to.journal_current_state(TimestampMillis::new(at))
        .expect("scan target");
    let batch = from
        .outbound_changes(
            &to.local_frontier().expect("frontier"),
            lettuce_sync::MAX_OUTBOUND_CHANGES,
            lettuce_sync::MAX_OUTBOUND_PAYLOAD_BYTES,
        )
        .expect("outbound");
    if batch.changes.is_empty() {
        return;
    }
    let id = lettuce_types::OperationId::new();
    to.stage_incoming_batch(
        lettuce_sync::SyncDeviceId::new(),
        id,
        &lettuce_sync::canonical_batch_hash(&batch.changes),
        &batch.changes,
        TimestampMillis::new(at),
    )
    .expect("stage");
    assert_eq!(
        to.apply_incoming_batch(id, TimestampMillis::new(at))
            .expect("apply")
            .state,
        IncomingBatchState::Committed
    );
}

#[test]
fn built_in_prompts_share_ids_across_devices_and_prompts_sync_both_ways() {
    let a = database();
    let b = database();
    let ids_a = BuiltInPromptService::new(&a)
        .expect("prompt service")
        .bootstrap(TimestampMillis::new(1))
        .expect("seed a");
    let ids_b = BuiltInPromptService::new(&b)
        .expect("prompt service")
        .bootstrap(TimestampMillis::new(2))
        .expect("seed b");
    assert_eq!(ids_a, ids_b);
    let user = PromptRepository::create_user_draft(
        &a,
        PromptMetadataDraft {
            name: "Mine".into(),
            purpose: PromptPurpose::DirectChat,
            condense: false,
            behavior_version: PromptBehaviorVersion::default(),
        },
        Vec::new(),
        TimestampMillis::new(10),
    )
    .expect("user prompt");

    sync_prompts(&a, &b, 100);
    assert_eq!(
        PromptRepository::get(&b, user.id).expect("b prompt"),
        Some(user)
    );

    let built_in = PromptRepository::get(&b, ids_b.app_default)
        .expect("b built-in")
        .expect("present");
    let renamed = PromptRepository::revise_metadata(
        &b,
        built_in.id,
        built_in.revision,
        PromptMetadataDraft {
            name: "Edited default".into(),
            purpose: built_in.purpose,
            condense: built_in.condense,
            behavior_version: built_in.behavior_version,
        },
        TimestampMillis::new(200),
    )
    .expect("edit built-in")
    .document;
    sync_prompts(&b, &a, 300);
    assert_eq!(
        PromptRepository::get(&a, built_in.id).expect("a built-in"),
        Some(renamed)
    );
}

#[test]
fn direct_conversations_sync_their_root_with_initial_messages() {
    let a = database_with_builtins();
    let b = database_with_builtins();
    let starter = starter_with(
        CharacterId::new(),
        0,
        "Greeting",
        vec![
            message(StarterRole::User, "Hello"),
            message(StarterRole::Assistant, "Welcome."),
        ],
    );
    let starter_id = starter.id;
    let character_id = seed_character(&a, Vec::new(), Vec::new(), vec![starter], |_| {});
    let launched = ConversationLaunchPlanner::new(&a)
        .launch_direct(
            &request_with_starter(character_id, "synced-launch", starter_id),
            NOW,
        )
        .expect("launch");
    let conversation_id = launched.value.conversation.id;

    sync_prompts(&a, &b, 100);

    let on_a = ConversationReader::get(&a, conversation_id).expect("a conversation");
    let on_b = ConversationReader::get(&b, conversation_id).expect("b conversation");
    assert_eq!(on_b, on_a);
    let timeline = |database: &Database| {
        ConversationReader::timeline_page(
            database,
            conversation_id,
            on_a.conversation.active_branch_id,
            &lettuce_types::PageRequest::default(),
        )
        .expect("timeline")
        .items
    };
    assert_eq!(timeline(&b), timeline(&a));

    lettuce_conversations::ConversationRepository::rename(
        &b,
        &lettuce_conversations::RenameConversation {
            conversation_id,
            expected_revision: on_b.conversation.revision,
            operation: lettuce_conversations::OperationToken {
                key: key("synced-rename"),
                request_digest: lettuce_types::ContentHash::parse("cd".repeat(32)).expect("digest"),
            },
            title: "Renamed on b".into(),
        },
        TimestampMillis::new(NOW.get() + 10),
    )
    .expect("rename on b");
    sync_prompts(&b, &a, 160);
    assert_eq!(
        ConversationReader::get(&a, conversation_id)
            .expect("a conversation")
            .conversation
            .title,
        "Renamed on b"
    );
    {
        use lettuce_sync::LocalChangeJournal;
        assert_eq!(
            a.journal_current_state(TimestampMillis::new(200))
                .expect("a rescan"),
            0
        );
        assert_eq!(
            b.journal_current_state(TimestampMillis::new(200))
                .expect("b rescan"),
            0
        );
    }
}

#[test]
fn companion_state_soul_and_notes_sync_with_the_conversation() {
    let a = database_with_builtins();
    let b = database_with_builtins();
    let character_id = seed_character(&a, Vec::new(), Vec::new(), Vec::new(), |defaults| {
        defaults.interaction_mode = InteractionMode::Companion;
        defaults.companion_soul = Some(lettuce_companions::CompanionSoulConfig::default());
    });
    let launched = ConversationLaunchPlanner::new(&a)
        .launch_direct(&request(character_id, "synced-companion"), NOW)
        .expect("launch companion");
    let owner = CompanionStateOwner {
        conversation_id: launched.value.conversation.id,
        character_id,
        persona_id: None,
    };
    let state = CompanionStateRepository::get(&a, owner)
        .expect("state")
        .expect("present");
    let mut evolved = state.state.clone();
    evolved.relationship_state.trust = 0.9;
    evolved.emotional_state.felt.warmth = 0.2;
    evolved.active_signals = vec!["emotion:love".into()];
    send_with_companion_state(&a, owner, evolved.clone(), "evolve-b", TimestampMillis::new(NOW.get() + 1));
    let note = CompanionScheduledNoteRepository::upsert_scheduled_note(
        &a,
        lettuce_companions::CompanionScheduledNote {
            id: uuid::Uuid::new_v4(),
            character_id,
            label: "Birthday".into(),
            content: "Remember the user's birthday.".into(),
            available_at: TimestampMillis::new(NOW.get() + 100),
            expires_at: None,
            recurrence: lettuce_companions::ScheduledNoteRecurrence::Yearly,
            recurrence_window_ms: Some(86_400_000),
            enabled: true,
            created_at: NOW,
            updated_at: NOW,
        },
    )
    .expect("note");
    let soul_owner = lettuce_companions::SoulOwner::Character(character_id);
    let initial_soul = SoulRepository::get(&a, soul_owner)
        .expect("soul")
        .expect("initial soul");
    let growth = lettuce_companions::prepare_growth_change_set(
        &initial_soul,
        initial_soul.revision,
        vec![lettuce_companions::ProposedSoulFact {
            id: "grown-fact".to_owned(),
            category: lettuce_companions::SoulCategory::Likes,
            value: "Rainy evenings".to_owned(),
            kind: lettuce_companions::SoulFactKind::Add,
            policy: lettuce_companions::SoulFactPolicy::Adaptive,
            slot: "weather".to_owned(),
            confidence: 0.75,
            weight: 0.8,
            valid_until: None,
            locked: false,
            source_memory_ids: vec!["memory-a".to_owned()],
            supersedes: Vec::new(),
        }],
        TimestampMillis::new(NOW.get() + 5),
    )
    .expect("growth");
    SoulRepository::apply(&a, soul_owner, OperationRecordId::new(), growth).expect("grow soul");

    sync_prompts(&a, &b, NOW.get() + 1_000);

    let on_b = CompanionStateRepository::get(&b, owner)
        .expect("b state")
        .expect("b present");
    // The message log syncs with the chat, so B reads the same state as A.
    assert_eq!(on_b.state, evolved);
    assert_eq!(
        CompanionStateRepository::get_continuity_episode(&b, owner.conversation_id)
            .expect("b episode")
            .map(|episode| (episode.episode_index, episode.started_at)),
        CompanionStateRepository::get_continuity_episode(&a, owner.conversation_id)
            .expect("a episode")
            .map(|episode| (episode.episode_index, episode.started_at)),
    );
    assert_eq!(
        CompanionScheduledNoteRepository::list_scheduled_notes(&b, character_id).expect("b notes"),
        vec![note]
    );
    let soul_a = SoulRepository::get(&a, soul_owner)
        .expect("a soul")
        .map(|soul| soul.facts);
    assert!(
        soul_a
            .as_ref()
            .is_some_and(|facts| facts.iter().any(|fact| fact.id == "grown-fact"))
    );
    assert_eq!(
        SoulRepository::get(&b, soul_owner)
            .expect("b soul")
            .map(|soul| soul.facts),
        soul_a
    );

    let mut on_b_evolved = on_b.state.clone();
    on_b_evolved.relationship_state.trust = 0.3;
    send_with_companion_state(&b, owner, on_b_evolved.clone(), "evolve-c", TimestampMillis::new(NOW.get() + 2_000));
    CompanionScheduledNoteRepository::delete_scheduled_note(&b, note_id(&b, character_id))
        .expect("delete note on b");
    sync_prompts(&b, &a, NOW.get() + 3_000);
    assert_eq!(
        CompanionStateRepository::get(&a, owner)
            .expect("a state")
            .expect("a present")
            .state,
        on_b_evolved
    );
    assert!(
        CompanionScheduledNoteRepository::list_scheduled_notes(&a, character_id)
            .expect("a notes")
            .is_empty()
    );

    ConversationLaunchPlanner::new(&b)
        .launch_direct(
            &request(character_id, "companion-on-b"),
            TimestampMillis::new(NOW.get() + 5_000),
        )
        .expect("b session");
    ConversationLaunchPlanner::new(&a)
        .launch_direct(
            &request(character_id, "companion-on-a"),
            TimestampMillis::new(NOW.get() + 4_500),
        )
        .expect("a session");
    sync_prompts(&a, &b, NOW.get() + 6_000);
    ConversationLaunchPlanner::new(&b)
        .launch_direct(
            &request(character_id, "companion-after-sync"),
            TimestampMillis::new(NOW.get() + 7_000),
        )
        .expect("b launches after receiving a concurrent session");
    sync_prompts(&b, &a, NOW.get() + 7_500);
    sync_prompts(&a, &b, NOW.get() + 7_600);
    {
        use lettuce_sync::LocalChangeJournal;
        for database in [&a, &b] {
            assert_eq!(
                database
                    .journal_current_state(TimestampMillis::new(NOW.get() + 8_000))
                    .expect("rescan"),
                0
            );
        }
    }
}

#[test]
fn group_flags_and_notes_sync_with_the_group() {
    let a = database_with_builtins();
    let b = database_with_builtins();
    let first = seed_named_character(&a, "Ada");
    let second = seed_named_character(&a, "Bea");
    let group_id = seed_group(
        &a,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| {
            group.time_awareness = true;
            group.disable_character_notes = true;
            group.companion_mode = true;
            group.companion_personal_memories = false;
            group.companion_memory_write_back = false;
        },
    );
    let note = a
        .upsert_group_note(group_note(group_id, vec![second], "Bea knows the way."))
        .expect("group note");

    sync_prompts(&a, &b, NOW.get() + 1_000);

    let on_b = GroupRepository::get(&b, group_id)
        .expect("b group")
        .expect("b has the group");
    assert!(
        on_b.group.time_awareness
            && on_b.group.disable_character_notes
            && on_b.group.companion_mode
    );
    assert!(
        !on_b.group.companion_personal_memories && !on_b.group.companion_memory_write_back
    );
    assert_eq!(
        b.list_group_notes(group_id).expect("b notes"),
        vec![note.clone()]
    );

    b.delete_group_note(note.id).expect("delete on b");
    sync_prompts(&b, &a, NOW.get() + 2_000);
    assert!(a.list_group_notes(group_id).expect("a notes").is_empty());
    {
        use lettuce_sync::LocalChangeJournal;
        for database in [&a, &b] {
            assert_eq!(
                database
                    .journal_current_state(TimestampMillis::new(NOW.get() + 3_000))
                    .expect("rescan"),
                0
            );
        }
    }
}

#[test]
fn a_time_aware_group_starts_its_chats_with_the_clock_on() {
    let database = database_with_builtins();
    let first = seed_named_character(&database, "Ada");
    let second = seed_named_character(&database, "Bea");
    let aware = seed_group(
        &database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| {
            group.time_awareness = true;
        },
    );
    let plain = seed_group(
        &database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    );
    let clock_of = |group_id, key: &str| {
        let launched = ConversationLaunchPlanner::new(&database)
            .launch_group(&group_request(group_id, key), NOW)
            .expect("launch group");
        ConversationReader::get(&database, launched.value.conversation.id)
            .expect("conversation")
            .conversation
            .current_settings
            .and_then(|settings| settings.companion_clock)
    };
    assert_eq!(
        clock_of(aware, "aware-group-chat"),
        Some(lettuce_conversations::ConversationClockSettings {
            time_awareness_enabled: true,
            time_override: lettuce_conversations::ConversationTimeOverride::Live,
        })
    );
    assert_eq!(clock_of(plain, "plain-group-chat"), None);
}

fn note_id(database: &Database, character_id: CharacterId) -> uuid::Uuid {
    CompanionScheduledNoteRepository::list_scheduled_notes(database, character_id).expect("notes")
        [0]
    .id
}

#[test]
fn audio_providers_voices_and_asr_learning_sync_row_by_row() {
    use lettuce_speech::{
        AsrIgnoredSuggestion, AsrLearningRepository, AsrVocabularyTerm, AudioProvider,
        AudioProviderConfig, TtsConfigurationRepository, UserVoice,
    };
    let a = database();
    let b = database();
    let provider = TtsConfigurationRepository::upsert_audio_provider(
        &a,
        AudioProvider {
            id: lettuce_types::AudioProviderId::new(),
            secret_owner_id: lettuce_settings::SecretOwnerId::new(),
            label: "ElevenLabs".to_owned(),
            api_key_ref: Some(lettuce_settings::SecretRef::new()),
            config: AudioProviderConfig::Elevenlabs,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(3),
            updated_at: TimestampMillis::new(3),
        },
        None,
    )
    .expect("provider");
    let voice = TtsConfigurationRepository::upsert_user_voice(
        &a,
        UserVoice {
            id: lettuce_types::VoiceProfileId::new(),
            provider_id: provider.id,
            name: "Narrator".to_owned(),
            model_id: "eleven_multilingual_v2".to_owned(),
            voice_id: "voice-1".to_owned(),
            prompt: None,
            revision: Revision::INITIAL,
            created_at: TimestampMillis::new(4),
            updated_at: TimestampMillis::new(4),
        },
        None,
    )
    .expect("voice");
    let term = AsrLearningRepository::save_vocabulary(
        &a,
        AsrVocabularyTerm::new("Lettuce", None, None, None, 5, TimestampMillis::new(5))
            .expect("term"),
    )
    .expect("save term");
    let ignored = |id: &str, at: i64| AsrIgnoredSuggestion {
        id: id.parse().expect("id"),
        wrong: "letus".into(),
        normalized_wrong: "letus".into(),
        correct: "lettuce".into(),
        normalized_correct: "lettuce".into(),
        language: None,
        scope: "global".into(),
        ignored_count: 1,
        last_ignored_at: TimestampMillis::new(at),
        created_at: TimestampMillis::new(at),
        updated_at: TimestampMillis::new(at),
    };
    AsrLearningRepository::save_ignored_suggestion(
        &a,
        ignored("00000000-0000-4000-8000-00000000000b", 6),
    )
    .expect("ignored on a");
    AsrLearningRepository::save_ignored_suggestion(
        &b,
        ignored("00000000-0000-4000-8000-00000000000a", 7),
    )
    .expect("same ignored on b");

    sync_prompts(&a, &b, 100);
    sync_prompts(&b, &a, 200);
    sync_prompts(&a, &b, 300);

    let on_b = TtsConfigurationRepository::get_audio_provider(&b, provider.id)
        .expect("b provider")
        .expect("present");
    assert_eq!(on_b.label, provider.label);
    assert_eq!(on_b.api_key_ref, provider.api_key_ref);
    assert_eq!(
        TtsConfigurationRepository::get_user_voice(&b, voice.id)
            .expect("b voice")
            .map(|stored| stored.voice_id),
        Some(voice.voice_id.clone())
    );
    assert_eq!(
        AsrLearningRepository::get_vocabulary(&b, term.id).expect("b term"),
        Some(term)
    );
    for database in [&a, &b] {
        let kept =
            AsrLearningRepository::list_ignored_suggestions(database, None, &["global".to_owned()])
                .expect("ignored");
        assert_eq!(
            kept.iter()
                .map(|value| value.id.to_string())
                .collect::<Vec<_>>(),
            vec!["00000000-0000-4000-8000-00000000000a".to_owned()]
        );
    }

    TtsConfigurationRepository::delete_user_voice(&b, voice.id, TimestampMillis::new(2)).expect("delete on b");
    sync_prompts(&b, &a, 400);
    assert_eq!(
        TtsConfigurationRepository::get_user_voice(&a, voice.id).expect("a voice"),
        None
    );
    {
        use lettuce_sync::LocalChangeJournal;
        for database in [&a, &b] {
            assert_eq!(
                database
                    .journal_current_state(TimestampMillis::new(500))
                    .expect("rescan"),
                0
            );
        }
    }
}

#[test]
fn local_model_files_stay_on_their_device_while_the_profile_syncs() {
    let a = database();
    let b = database();
    let id = seed_model(&a, ProviderProtocol::LlamaCpp, "llamacpp");
    let mut on_a = ModelProfileRepository::get(&a, id)
        .expect("profile")
        .expect("present");
    let revision = on_a.revision;
    on_a.external_model_id = "/home/a/models/mira-8b.Q4_K_M.gguf".into();
    on_a.config.llama_cpp.mmproj_path = Some("/home/a/models/mira-mmproj.gguf".into());
    let on_a = ModelProfileRepository::upsert(&a, on_a, Some(revision)).expect("paths on a");

    sync_prompts(&a, &b, 100);

    let mut on_b = ModelProfileRepository::get(&b, id)
        .expect("b profile")
        .expect("present");
    assert_eq!(
        on_b.external_model_id,
        lettuce_models::UNPICKED_LOCAL_MODEL_FILE
    );
    assert_eq!(on_b.config.llama_cpp.mmproj_path, None);
    assert_eq!(on_b.display_name, on_a.display_name);

    let revision = on_b.revision;
    on_b.external_model_id = "C:\\Models\\mira-8b.gguf".into();
    on_b.display_name = "Mira 8B".into();
    ModelProfileRepository::upsert(&b, on_b, Some(revision)).expect("pick file on b");
    sync_prompts(&b, &a, 200);

    let after = ModelProfileRepository::get(&a, id)
        .expect("a profile")
        .expect("present");
    assert_eq!(after.display_name, "Mira 8B");
    assert_eq!(after.external_model_id, on_a.external_model_id);
    assert_eq!(
        after.config.llama_cpp.mmproj_path,
        on_a.config.llama_cpp.mmproj_path
    );
    assert_eq!(
        ModelProfileRepository::get(&b, id)
            .expect("b profile")
            .expect("present")
            .external_model_id,
        "C:\\Models\\mira-8b.gguf"
    );
    {
        use lettuce_sync::LocalChangeJournal;
        for database in [&a, &b] {
            assert_eq!(
                database
                    .journal_current_state(TimestampMillis::new(300))
                    .expect("rescan"),
                0
            );
        }
    }
}

struct SceneImageProvider {
    outcomes: Mutex<
        VecDeque<
            Result<
                Vec<lettuce_image_generation::ProviderImage>,
                lettuce_image_generation::ImageProviderError,
            >,
        >,
    >,
    prompts: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl lettuce_image_generation::ImageProviderPort for SceneImageProvider {
    async fn generate(
        &self,
        request: lettuce_image_generation::ProviderImageRequest,
    ) -> Result<
        lettuce_image_generation::ProviderImageOutput,
        lettuce_image_generation::ImageProviderError,
    > {
        self.prompts
            .lock()
            .expect("prompts")
            .push(request.prompt.clone());
        let images = self
            .outcomes
            .lock()
            .expect("outcomes")
            .pop_front()
            .expect("scripted outcome")?;
        Ok(lettuce_image_generation::ProviderImageOutput {
            images,
            usage: None,
        })
    }
}

fn scene_png() -> lettuce_image_generation::ProviderImage {
    let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    bytes.extend_from_slice(&2_u32.to_be_bytes());
    bytes.extend_from_slice(&3_u32.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
    bytes.extend_from_slice(b"generated image bytes");
    lettuce_image_generation::ProviderImage {
        bytes,
        declared_mime_type: Some("image/png".into()),
        text: None,
    }
}

async fn run_scene_job<M, P>(
    database: &Database,
    media: &M,
    provider: &P,
    job_id: lettuce_types::JobId,
    now: i64,
) where
    M: lettuce_image_generation::ImageMedia + ?Sized,
    P: lettuce_image_generation::ImageProviderPort + ?Sized,
{
    let at = TimestampMillis::new(now);
    let coordinator = crate::ImageGenerationCoordinator::new(database, database);
    let work = coordinator
        .claim(
            job_id,
            lettuce_jobs::WorkerId::new(),
            at,
            std::time::Duration::from_secs(60),
            &lettuce_jobs::ResourceAvailability::all(),
        )
        .expect("claim")
        .expect("claimed image job");
    let (crate::ImageGenerationRunResult::Succeeded { record, .. }
    | crate::ImageGenerationRunResult::Failed { record, .. }
    | crate::ImageGenerationRunResult::Cancelled { record, .. }) = coordinator
        .run(
            work,
            database,
            media,
            provider,
            crate::ImageRun {
                progress: None,
                cancellation_reason: lettuce_jobs::CancellationReason::User,
                now: at,
            },
        )
        .await
        .expect("run");
    crate::SceneFollowUps::new(database, media)
        .settle(&record, false, at)
        .expect("settle");
}

#[tokio::test]
async fn scene_images_retry_a_missing_image_and_attach_to_the_rendered_message() {
    starter_scene_image(false).await;
}

#[tokio::test]
async fn a_starter_scene_image_does_not_overwrite_a_later_edit() {
    starter_scene_image(true).await;
}

async fn starter_scene_image(edit_after_admission: bool) {
    use lettuce_media::LocalMediaBlobStore;
    use lettuce_models::CapabilityStatus;
    use lettuce_platform::{DirectorySnapshot, FilesystemAuthority, ManagedRoot};
    let root = std::env::temp_dir().join(format!("lettuce-scene-image-{}", RequestId::new()));
    let snapshot = DirectorySnapshot::new(&root).expect("directories");
    let authority = FilesystemAuthority::new(&snapshot).expect("authority");
    let catalog = root.join("catalog.sqlite");
    let database = Database::open(&catalog).expect("database");
    BuiltInPromptService::new(&database)
        .expect("prompt service")
        .bootstrap(NOW)
        .expect("builtins");
    let model_id = seed_model(
        &database,
        ProviderProtocol::OpenAiCompatible,
        "scene-images",
    );
    let mut model = ModelProfileRepository::get(&database, model_id)
        .expect("model")
        .expect("model exists");
    let revision = model.revision;
    model.config.capabilities.output_modalities.image = CapabilityStatus::Supported;
    ModelProfileRepository::upsert(&database, model, Some(revision)).expect("image output");
    let stored = lettuce_settings::GlobalSettingsStore::load(&database).expect("settings");
    let mut settings = stored.settings;
    settings.image_generation.scene_enabled = true;
    settings.image_generation.scene_model_profile_id = Some(model_id);
    lettuce_settings::GlobalSettingsStore::save(&database, settings, None, stored.revision)
        .expect("scene settings");
    let starter = starter_with(
        CharacterId::new(),
        0,
        "Greeting",
        vec![message(StarterRole::Assistant, "Welcome.")],
    );
    let starter_id = starter.id;
    let character_id = seed_character(&database, Vec::new(), Vec::new(), vec![starter], |_| {});
    let conversation = ConversationLaunchPlanner::new(&database)
        .launch_direct(
            &request_with_starter(character_id, "scene-image", starter_id),
            NOW,
        )
        .expect("launch")
        .value
        .conversation;
    let timeline = ConversationReader::timeline_page(
        &database,
        conversation.id,
        conversation.active_branch_id,
        &lettuce_types::PageRequest::default(),
    )
    .expect("timeline");
    let welcome = timeline.items.last().expect("welcome message");
    let target = lettuce_conversations::SceneFollowUpTarget::StarterRevision(
        welcome
            .active_revision
            .as_ref()
            .expect("starter revision")
            .id,
    );
    let store = LocalMediaBlobStore::new(
        authority.managed_files(),
        authority
            .read_capability(ManagedRoot::MediaBlobs)
            .expect("read authority"),
        authority
            .write_capability(ManagedRoot::MediaBlobs)
            .expect("write authority"),
        Database::open(&catalog).expect("blob catalog"),
        Database::open(&catalog).expect("asset catalog"),
    );
    let provider = SceneImageProvider {
        outcomes: Mutex::new(VecDeque::from([Ok(Vec::new()), Ok(vec![scene_png()])])),
        prompts: Mutex::new(Vec::new()),
    };
    let follow_ups = crate::SceneFollowUps::new(&database, &store);
    lettuce_conversations::SceneFollowUpRepository::ensure_follow_up(
        &database,
        lettuce_conversations::EnsureSceneFollowUp {
            conversation_id: conversation.id,
            message_id: welcome.message.id,
            target,
            prompt: "  A harbor at dusk ",
            mode: lettuce_conversations::SceneFollowUpMode::Manual,
            cast: None,
            now: TimestampMillis::new(NOW.get() + 9),
        },
    )
    .expect("follow-up");
    let (first, job) = follow_ups
        .start(
            conversation.id,
            target,
            &[lettuce_conversations::SceneFollowUpState::Pending],
            crate::SceneFollowUpOverrides::default(),
            TimestampMillis::new(NOW.get() + 10),
        )
        .expect("start");
    assert_eq!(first.attempt, 1);
    if edit_after_admission {
        lettuce_conversations::ConversationRepository::edit_message(
            &database,
            &lettuce_conversations::EditMessage {
                conversation_id: conversation.id,
                message_id: welcome.message.id,
                expected_revision: ConversationReader::get(&database, conversation.id)
                    .expect("conversation")
                    .conversation
                    .revision,
                operation: crate::conversation::edit_operation(
                    "starter-later-edit".into(),
                    &[b"edit"],
                )
                .expect("token"),
                draft: lettuce_conversations::MessageEditDraft {
                    parts: vec![MessagePart::Text {
                        text: "Later edit".into(),
                    }],
                    visibility: lettuce_conversations::MessageVisibility::Visible,
                    pinned: false,
                    scene_edited: false,
                },
            },
            TimestampMillis::new(NOW.get() + 10),
        )
        .expect("edit while image queued");
    }

    run_scene_job(&database, &store, &provider, job.id, NOW.get() + 11).await;
    let retried = lettuce_conversations::SceneFollowUpRepository::get_follow_up(
        &database,
        conversation.id,
        target,
    )
    .expect("follow-up")
    .expect("exists");
    assert_eq!(
        (retried.state, retried.attempt),
        (lettuce_conversations::SceneFollowUpState::Approved, 2)
    );
    let second = crate::job_of_scene_image_request(&database, retried.request_id.expect("request"))
        .expect("job lookup")
        .expect("the next attempt's job");
    run_scene_job(&database, &store, &provider, second.id, NOW.get() + 12).await;
    let done = lettuce_conversations::SceneFollowUpRepository::get_follow_up(
        &database,
        conversation.id,
        target,
    )
    .expect("follow-up")
    .expect("exists");
    assert_eq!(done.state, lettuce_conversations::SceneFollowUpState::Done);
    {
        let prompts = provider.prompts.lock().expect("prompts");
        assert_eq!(prompts.len(), 2);
        if edit_after_admission {
            assert!(prompts[0].contains("Recent Messages:\nWelcome."));
            assert!(prompts[1].contains("Recent Messages:\nLater edit"));
        } else {
            assert_eq!(prompts[0], prompts[1]);
        }
        for prompt in prompts.iter() {
            assert_eq!(
                prompt.matches("# Scene Request\nA harbor at dusk").count(),
                1,
                "{prompt}"
            );
        }
    }
    let edited = ConversationReader::timeline_page(
        &database,
        conversation.id,
        conversation.active_branch_id,
        &lettuce_types::PageRequest::default(),
    )
    .expect("timeline")
    .items
    .into_iter()
    .find(|item| item.message.id == welcome.message.id)
    .expect("welcome message");
    if edit_after_admission {
        assert_eq!(
            edited.active_revision.as_ref().expect("active edit").parts,
            vec![MessagePart::Text {
                text: "Later edit".into()
            }]
        );
        let revisions = ConversationReader::page_message_revisions(
            &database,
            welcome.message.id,
            &lettuce_types::PageRequest::default(),
        )
        .expect("revision history");
        let media = revisions
            .items
            .iter()
            .flat_map(|revision| &revision.parts)
            .filter(|part| matches!(part, MessagePart::MediaAsset { .. }))
            .count();
        assert_eq!(media, 1);
    } else {
        let parts = &edited.active_revision.as_ref().expect("revision").parts;
        assert_eq!(
            parts[..parts.len() - 1],
            welcome.active_revision.as_ref().expect("revision").parts[..]
        );
        assert!(matches!(
            parts.last(),
            Some(MessagePart::MediaAsset {
                role: lettuce_conversations::MediaAssetRole::Attachment,
                ..
            })
        ));
    }
    let record = lettuce_image_generation::ImageGenerationRepository::get(&database, second.id)
        .expect("second record");
    follow_ups
        .settle(&record, false, TimestampMillis::new(NOW.get() + 13))
        .expect("repeat settlement");

    let refused = SceneImageProvider {
        outcomes: Mutex::new(VecDeque::from([Err(
            lettuce_image_generation::ImageProviderError::Failed("Quota exceeded".into()),
        )])),
        prompts: Mutex::new(Vec::new()),
    };
    let (_, job) = follow_ups
        .start(
            conversation.id,
            target,
            &[lettuce_conversations::SceneFollowUpState::Done],
            crate::SceneFollowUpOverrides {
                prompt: Some("Rain"),
                ..Default::default()
            },
            TimestampMillis::new(NOW.get() + 20),
        )
        .expect("start again");
    run_scene_job(&database, &store, &refused, job.id, NOW.get() + 21).await;
    let failed = lettuce_conversations::SceneFollowUpRepository::get_follow_up(
        &database,
        conversation.id,
        target,
    )
    .expect("follow-up")
    .expect("exists");
    assert_eq!(
        failed.state,
        lettuce_conversations::SceneFollowUpState::Failed
    );
    assert_eq!(
        failed.failure.as_deref(),
        Some(crate::jobs::failure_labels::SCENE_IMAGE_FAILED)
    );
    assert_eq!(refused.prompts.lock().expect("prompts").len(), 1);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn missing_and_archived_group_personas_follow_the_default() {
    let backend = backend();
    let database = backend.database();
    let authored = seed_persona(database, "Authored");
    let fallback = seed_persona(database, "Default");
    let revision = PersonaRepository::get_default_snapshot(database)
        .expect("default")
        .state
        .revision;
    PersonaRepository::set_default(database, fallback, revision, NOW).expect("default");
    let first = seed_named_character(database, "First");
    let second = seed_named_character(database, "Second");
    let id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| group.persona = Selection::Explicit(authored),
    );
    let conversation = ConversationLaunchPlanner::new(database)
        .launch_group(&group_request(id, "fallback-group"), NOW)
        .expect("launch")
        .value
        .conversation;
    let mut group = GroupRepository::get(database, id)
        .expect("group")
        .expect("exists")
        .group;
    let persona = PersonaRepository::get(database, authored)
        .expect("persona")
        .expect("exists");
    PersonaRepository::archive(
        database,
        lettuce_characters::PersonaArchiveRequest {
            persona_id: authored,
            expected_persona_revision: persona.revision,
            expected_default_revision: None,
            now: NOW,
        },
    )
    .expect("archive");
    let selected =
        crate::generation::live_sources::live_persona(database, &conversation, Some(&group))
            .expect("resolve")
            .expect("default");
    assert_eq!(selected.id, fallback);
    group.persona = Selection::Explicit(lettuce_types::PersonaId::new());
    let selected =
        crate::generation::live_sources::live_persona(database, &conversation, Some(&group))
            .expect("resolve missing")
            .expect("default");
    assert_eq!(selected.id, fallback);
}

#[test]
fn live_companion_mode_resolves_override_then_group_then_false() {
    let backend = backend();
    let database = backend.database();
    let first = seed_named_character(database, "First");
    let second = seed_named_character(database, "Second");
    let companion_group = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| group.companion_mode = true,
    );
    let mut group_conversation = ConversationLaunchPlanner::new(database)
        .launch_group(&group_request(companion_group, "companion-mode-live"), NOW)
        .expect("launch group")
        .value
        .conversation;
    assert!(
        crate::generation::live_sources::live_companion_mode(database, &group_conversation)
            .expect("group mode")
    );
    group_conversation.current_settings = Some(
        lettuce_conversations::CurrentConversationSettingsPatch {
            companion_mode: lettuce_conversations::PatchValue::Set(false),
            ..lettuce_conversations::CurrentConversationSettingsPatch::default()
        }
        .apply(None, None)
        .expect("override"),
    );
    assert!(
        !crate::generation::live_sources::live_companion_mode(database, &group_conversation)
            .expect("override mode")
    );
    let plain_group = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    );
    let plain_conversation = ConversationLaunchPlanner::new(database)
        .launch_group(&group_request(plain_group, "companion-mode-off-live"), NOW)
        .expect("launch plain group")
        .value
        .conversation;
    assert!(
        !crate::generation::live_sources::live_companion_mode(database, &plain_conversation)
            .expect("plain group mode")
    );
    let direct_conversation = ConversationLaunchPlanner::new(database)
        .launch_direct(&request(first, "companion-mode-direct-live"), NOW)
        .expect("launch direct")
        .value
        .conversation;
    assert!(
        !crate::generation::live_sources::live_companion_mode(database, &direct_conversation)
            .expect("direct mode")
    );
}

#[test]
fn live_companion_personal_memories_resolves_override_then_group() {
    let backend = backend();
    let database = backend.database();
    let first = seed_named_character(database, "First");
    let second = seed_named_character(database, "Second");
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| group.companion_personal_memories = true,
    );
    let mut group_conversation = ConversationLaunchPlanner::new(database)
        .launch_group(&group_request(group_id, "personal-memories-live"), NOW)
        .expect("launch group")
        .value
        .conversation;
    assert!(
        crate::generation::live_sources::live_companion_personal_memories(
            database,
            &group_conversation
        )
        .expect("group personal memories")
    );
    group_conversation.current_settings = Some(
        lettuce_conversations::CurrentConversationSettingsPatch {
            companion_personal_memories: lettuce_conversations::PatchValue::Set(false),
            ..lettuce_conversations::CurrentConversationSettingsPatch::default()
        }
        .apply(None, None)
        .expect("override"),
    );
    assert!(
        !crate::generation::live_sources::live_companion_personal_memories(
            database,
            &group_conversation
        )
        .expect("override personal memories")
    );
    let plain_group = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    );
    let plain_conversation = ConversationLaunchPlanner::new(database)
        .launch_group(&group_request(plain_group, "personal-memories-default-live"), NOW)
        .expect("launch plain group")
        .value
        .conversation;
    assert!(
        crate::generation::live_sources::live_companion_personal_memories(
            database,
            &plain_conversation
        )
        .expect("plain group personal memories")
    );
    let direct_conversation = ConversationLaunchPlanner::new(database)
        .launch_direct(&request(first, "personal-memories-direct-live"), NOW)
        .expect("launch direct")
        .value
        .conversation;
    assert!(
        !crate::generation::live_sources::live_companion_personal_memories(
            database,
            &direct_conversation
        )
        .expect("direct personal memories")
    );
}

#[test]
fn live_companion_memory_write_back_resolves_override_then_group() {
    let backend = backend();
    let database = backend.database();
    let first = seed_named_character(database, "First");
    let second = seed_named_character(database, "Second");
    let group_id = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| group.companion_memory_write_back = true,
    );
    let mut group_conversation = ConversationLaunchPlanner::new(database)
        .launch_group(&group_request(group_id, "memory-write-back-live"), NOW)
        .expect("launch group")
        .value
        .conversation;
    assert!(
        crate::generation::live_sources::live_companion_memory_write_back(
            database,
            &group_conversation
        )
        .expect("group write back")
    );
    group_conversation.current_settings = Some(
        lettuce_conversations::CurrentConversationSettingsPatch {
            companion_memory_write_back: lettuce_conversations::PatchValue::Set(false),
            ..lettuce_conversations::CurrentConversationSettingsPatch::default()
        }
        .apply(None, None)
        .expect("override"),
    );
    assert!(
        !crate::generation::live_sources::live_companion_memory_write_back(
            database,
            &group_conversation
        )
        .expect("override write back")
    );
    let plain_group = seed_group(
        database,
        vec![member(first, 0), member(second, 1)],
        None,
        |_| {},
    );
    let plain_conversation = ConversationLaunchPlanner::new(database)
        .launch_group(&group_request(plain_group, "memory-write-back-default-live"), NOW)
        .expect("launch plain group")
        .value
        .conversation;
    assert!(
        crate::generation::live_sources::live_companion_memory_write_back(
            database,
            &plain_conversation
        )
        .expect("plain group write back")
    );
    let direct_conversation = ConversationLaunchPlanner::new(database)
        .launch_direct(&request(first, "memory-write-back-direct-live"), NOW)
        .expect("launch direct")
        .value
        .conversation;
    assert!(
        !crate::generation::live_sources::live_companion_memory_write_back(
            database,
            &direct_conversation
        )
        .expect("direct write back")
    );
}

fn group_companion_engine() -> ScenarioEmotionEngine {
    ScenarioEmotionEngine::new(Ok(Some(EmotionClassification {
        labels: vec![EmotionLabelScore {
            label: "love".into(),
            score: 1.0,
            threshold: 0.0,
        }],
        confidence: 1.0,
    })))
}

fn launch_group_companion(
    operation_key: &str,
    companion_mode: bool,
) -> (
    Database,
    lettuce_conversations::Conversation,
    CharacterId,
    CharacterId,
) {
    let database = database_with_builtins();
    let model_id = seed_model(&database, ProviderProtocol::Ollama, "group-companion-model");
    set_application_default_model(&database, model_id);
    let first = seed_named_character_with(&database, "Ada", |defaults| {
        defaults.model_profile_id = Some(model_id);
    });
    let second = seed_named_character_with(&database, "Bea", |defaults| {
        defaults.model_profile_id = Some(model_id);
    });
    let group_id = seed_group(
        &database,
        vec![member(first, 0), member(second, 1)],
        None,
        |group| group.companion_mode = true,
    );
    let launched = ConversationLaunchPlanner::new(&database)
        .launch_group(&group_request(group_id, operation_key), NOW)
        .expect("launch group companion")
        .value
        .conversation;
    let conversation = if companion_mode {
        launched
    } else {
        database
            .update_settings(
                lettuce_conversations::PreparedConversationSettingsUpdate::new(
                    lettuce_conversations::UpdateConversationSettings {
                        conversation_id: launched.id,
                        expected_settings_revision: None,
                        operation: OperationToken {
                            key: key(&format!("{operation_key}-mode-off")),
                            request_digest: ContentHash::parse("ba".repeat(32)).expect("digest"),
                        },
                        patch: lettuce_conversations::CurrentConversationSettingsPatch {
                            companion_mode: lettuce_conversations::PatchValue::Set(false),
                            ..lettuce_conversations::CurrentConversationSettingsPatch::default()
                        },
                    },
                    Vec::new(),
                )
                .expect("prepared settings override"),
                TimestampMillis::new(NOW.get() + 1),
            )
            .expect("override companion mode")
            .value
    };
    (database, conversation, first, second)
}

fn set_group_companion_mode(
    database: &Database,
    conversation_id: lettuce_types::ConversationId,
    enabled: bool,
    operation_key: &str,
    now: i64,
) -> lettuce_conversations::Conversation {
    let current = ConversationReader::get(database, conversation_id)
        .expect("conversation before mode change")
        .conversation;
    database
        .update_settings(
            lettuce_conversations::PreparedConversationSettingsUpdate::new(
                lettuce_conversations::UpdateConversationSettings {
                    conversation_id,
                    expected_settings_revision: current
                        .current_settings
                        .as_ref()
                        .map(|settings| settings.revision),
                    operation: OperationToken {
                        key: key(operation_key),
                        request_digest: ContentHash::parse("bb".repeat(32)).expect("digest"),
                    },
                    patch: lettuce_conversations::CurrentConversationSettingsPatch {
                        companion_mode: lettuce_conversations::PatchValue::Set(enabled),
                        ..lettuce_conversations::CurrentConversationSettingsPatch::default()
                    },
                },
                Vec::new(),
            )
            .expect("prepared companion mode"),
            TimestampMillis::new(now),
        )
        .expect("set companion mode")
        .value
}

fn group_companion_participant(
    conversation: &lettuce_conversations::Conversation,
    character_id: CharacterId,
) -> ConversationParticipantId {
    conversation
        .participants
        .iter()
        .find(|participant| participant.source == ParticipantSource::Character(character_id))
        .expect("character participant")
        .id
}

fn group_companion_continue_command(
    conversation: &lettuce_conversations::Conversation,
    speaker: ConversationParticipantId,
    operation_key: &str,
) -> ContinueConversation {
    ContinueConversation {
        conversation_id: conversation.id,
        branch_id: conversation.active_branch_id,
        expected_revision: conversation.revision,
        forced_speaker: Some(speaker),
        swap_roles: false,
        operation: OperationToken {
            key: key(operation_key),
            request_digest: ContentHash::parse("ab".repeat(32)).expect("digest"),
        },
    }
}

fn group_companion_participant_model(
    conversation: &lettuce_conversations::Conversation,
    participant_id: ConversationParticipantId,
) -> lettuce_conversations::ModelSelectionSnapshot {
    let participant = conversation
        .participants
        .iter()
        .find(|participant| participant.id == participant_id)
        .expect("character participant");
    match &participant.model_selection {
        SnapshotSelection::Inherited(model) | SnapshotSelection::Explicit(model) => model.clone(),
        SnapshotSelection::Disabled => panic!("expected a resolved model"),
    }
}

fn group_companion_user_message_id(result: &lettuce_conversations::BeginGeneration) -> MessageId {
    match result.turn.input {
        GenerationInput::UserMessage { message_id } => message_id,
        _ => panic!("expected a user message"),
    }
}

fn cancel_started_group_turn(
    database: &Database,
    started: &lettuce_conversations::BeginGeneration,
    operation_key: &str,
    now: i64,
) {
    let attempt_id = started.attempt.id;
    let current = ConversationReader::get(database, started.conversation.id)
        .expect("conversation before cancel")
        .conversation;
    let requested = database
        .request_cancellation(
            &CancelGeneration {
                conversation_id: started.conversation.id,
                turn_id: started.turn.id,
                attempt_id,
                expected_revision: current.revision,
                expected_turn_revision: started.turn.revision,
                operation: OperationToken {
                    key: key(&format!("{operation_key}-cancel")),
                    request_digest: ContentHash::parse("ae".repeat(32)).expect("digest"),
                },
            },
            TimestampMillis::new(now),
        )
        .expect("request cancellation");
    let current = ConversationReader::get(database, started.conversation.id)
        .expect("conversation after cancel request")
        .conversation;
    database
        .settle_cancellation(
            &SettleCancellation {
                conversation_id: started.conversation.id,
                turn_id: started.turn.id,
                attempt_id,
                expected_revision: current.revision,
                expected_turn_revision: requested.value.revision,
                operation: OperationToken {
                    key: key(&format!("{operation_key}-settle")),
                    request_digest: ContentHash::parse("af".repeat(32)).expect("digest"),
                },
                usage_event_id: UsageEventId::new(),
            },
            TimestampMillis::new(now + 1),
        )
        .expect("settle cancellation");
}

#[test]
fn group_companion_send_updates_only_the_addressed_member_relationship() {
    let (database, conversation, first, second) =
        launch_group_companion("group-companion-send", true);
    let database = &database;
    let engine = group_companion_engine();
    let sent = CompanionTurnCoordinator::new(database, Some(&engine))
        .begin_send(
            &direct_send_command(&conversation, "group-companion-send-user", "Hello Ada."),
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        )
        .expect("send");
    let user_message_id = group_companion_user_message_id(&sent.value);
    let checkpoints = database
        .checkpoints_for_message(conversation.id, user_message_id)
        .expect("checkpoints");
    assert_eq!(checkpoints.len(), 2);
    let first_checkpoint = checkpoints
        .iter()
        .find(|checkpoint| checkpoint.character_id == first)
        .expect("first checkpoint");
    assert_eq!(first_checkpoint.effects.len(), 1);
    assert_eq!(
        first_checkpoint.effects[0].reason,
        GroupCompanionEffectReason::Addressed
    );
    assert!(first_checkpoint.effects[0].relationship_change.is_some());
    let second_checkpoint = checkpoints
        .iter()
        .find(|checkpoint| checkpoint.character_id == second)
        .expect("second checkpoint");
    assert_eq!(
        second_checkpoint.effects[0].reason,
        GroupCompanionEffectReason::Witnessed
    );
    assert!(second_checkpoint.effects[0].relationship_change.is_none());
    let first_relationship = database
        .persona_relationship(first, None)
        .expect("first relationship");
    assert_eq!(
        first_relationship.expect("addressed relationship").0,
        Revision::INITIAL
    );
    assert!(
        database
            .persona_relationship(second, None)
            .expect("second relationship")
            .is_none()
    );
}

#[test]
fn group_companion_continue_applies_the_previous_assistant_message() {
    let (database, conversation, first, second) =
        launch_group_companion("group-companion-continue", true);
    let database = &database;
    let engine = group_companion_engine();
    let coordinator = CompanionTurnCoordinator::new(database, Some(&engine));
    let sent = coordinator
        .begin_send(
            &direct_send_command(&conversation, "group-companion-continue-user", "Hello Ada."),
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        )
        .expect("send");
    cancel_started_group_turn(
        database,
        &sent.value,
        "group-companion-continue",
        NOW.get() + 2,
    );
    let current = ConversationReader::get(database, conversation.id)
        .expect("conversation after send")
        .conversation;
    let first_speaker = group_companion_participant(&current, first);
    let continued = coordinator
        .begin_continue(
            &group_companion_continue_command(&current, first_speaker, "group-companion-reply"),
            TimestampMillis::new(NOW.get() + 4),
            &CancellationToken::new(),
        )
        .expect("continue");
    let model = group_companion_participant_model(&current, first_speaker);
    let finalized = finalize_started_turn(
        database,
        &continued.value,
        model,
        "group-companion-reply",
        NOW.get() + 5,
    );
    let assistant_message_id = finalized.value.assistant_message.id;
    let current = ConversationReader::get(database, conversation.id)
        .expect("conversation after reply")
        .conversation;
    let second_speaker = group_companion_participant(&current, second);
    let _ = coordinator
        .begin_continue(
            &group_companion_continue_command(&current, second_speaker, "group-companion-witness"),
            TimestampMillis::new(NOW.get() + 6),
            &CancellationToken::new(),
        )
        .expect("continue applies the assistant message");
    let checkpoints = database
        .checkpoints_for_message(conversation.id, assistant_message_id)
        .expect("assistant checkpoints");
    assert_eq!(checkpoints.len(), 2);
    let author_checkpoint = checkpoints
        .iter()
        .find(|checkpoint| checkpoint.character_id == first)
        .expect("author checkpoint");
    assert!(author_checkpoint.effects.is_empty());
    let witness_checkpoint = checkpoints
        .iter()
        .find(|checkpoint| checkpoint.character_id == second)
        .expect("witness checkpoint");
    assert_eq!(
        witness_checkpoint.effects[0].reason,
        GroupCompanionEffectReason::Witnessed
    );
}

#[test]
fn group_companion_edited_assistant_message_checkpoints_use_the_new_revision() {
    let (database, conversation, first, second) =
        launch_group_companion("group-companion-edit", true);
    let database = &database;
    let engine = group_companion_engine();
    let coordinator = CompanionTurnCoordinator::new(database, Some(&engine));
    let sent = coordinator
        .begin_send(
            &direct_send_command(&conversation, "group-companion-edit-user", "Hello Ada."),
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        )
        .expect("send");
    cancel_started_group_turn(database, &sent.value, "group-companion-edit", NOW.get() + 2);
    let current = ConversationReader::get(database, conversation.id)
        .expect("conversation after send")
        .conversation;
    let first_speaker = group_companion_participant(&current, first);
    let continued = coordinator
        .begin_continue(
            &group_companion_continue_command(
                &current,
                first_speaker,
                "group-companion-edit-reply",
            ),
            TimestampMillis::new(NOW.get() + 4),
            &CancellationToken::new(),
        )
        .expect("continue");
    let model = group_companion_participant_model(&current, first_speaker);
    let _ = finalize_started_turn(
        database,
        &continued.value,
        model,
        "group-companion-edit-reply",
        NOW.get() + 5,
    );
    let current = ConversationReader::get(database, conversation.id)
        .expect("conversation after reply")
        .conversation;
    let second_speaker = group_companion_participant(&current, second);
    let continued = coordinator
        .begin_continue(
            &group_companion_continue_command(
                &current,
                second_speaker,
                "group-companion-edit-apply",
            ),
            TimestampMillis::new(NOW.get() + 6),
            &CancellationToken::new(),
        )
        .expect("continue applies the assistant message");
    let model = group_companion_participant_model(&current, second_speaker);
    let applied = finalize_started_turn(
        database,
        &continued.value,
        model,
        "group-companion-edit-apply",
        NOW.get() + 7,
    );
    let assistant_message_id = applied.value.assistant_message.id;
    let current = ConversationReader::get(database, conversation.id)
        .expect("conversation after apply")
        .conversation;
    let applying = coordinator
        .begin_continue(
            &group_companion_continue_command(
                &current,
                first_speaker,
                "group-companion-edit-applied-assistant",
            ),
            TimestampMillis::new(NOW.get() + 8),
            &CancellationToken::new(),
        )
        .expect("continue applies the second assistant message");
    cancel_started_group_turn(
        database,
        &applying.value,
        "group-companion-edit-applied-assistant",
        NOW.get() + 9,
    );
    let current = ConversationReader::get(database, conversation.id)
        .expect("conversation after apply")
        .conversation;
    let edited = database
        .edit_message(
            &EditMessage {
                conversation_id: conversation.id,
                message_id: assistant_message_id,
                expected_revision: current.revision,
                operation: OperationToken {
                    key: key("group-companion-edit-message"),
                    request_digest: ContentHash::parse("ac".repeat(32)).expect("digest"),
                },
                draft: MessageEditDraft {
                    parts: vec![MessagePart::Text {
                        text: "A different reply.".into(),
                    }],
                    visibility: MessageVisibility::Visible,
                    pinned: false,
                    scene_edited: false,
                },
            },
            TimestampMillis::new(NOW.get() + 30),
        )
        .expect("edit assistant message");
    let new_revision = edited.value.revision.id;
    let current = ConversationReader::get(database, conversation.id)
        .expect("conversation after edit")
        .conversation;
    let _ = coordinator
        .begin_continue(
            &group_companion_continue_command(
                &current,
                first_speaker,
                "group-companion-edit-replace",
            ),
            TimestampMillis::new(NOW.get() + 31),
            &CancellationToken::new(),
        )
        .expect("continue replaces the checkpoints");
    let checkpoints = database
        .checkpoints_for_message(conversation.id, assistant_message_id)
        .expect("assistant checkpoints");
    assert!(
        checkpoints
            .iter()
            .all(|checkpoint| checkpoint.source.revision_id == Some(new_revision))
    );
}

#[test]
fn group_companion_persona_delta_applies_once_per_user_message() {
    let (database, conversation, first, _) = launch_group_companion("group-companion-once", true);
    let database = &database;
    let engine = group_companion_engine();
    let coordinator = CompanionTurnCoordinator::new(database, Some(&engine));
    let sent = coordinator
        .begin_send(
            &direct_send_command(&conversation, "group-companion-once-user", "Hello Ada."),
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        )
        .expect("send");
    let user_message_id = group_companion_user_message_id(&sent.value);
    cancel_started_group_turn(database, &sent.value, "group-companion-once", NOW.get() + 2);
    let current = ConversationReader::get(database, conversation.id)
        .expect("conversation after send")
        .conversation;
    let first_speaker = group_companion_participant(&current, first);
    let continued = coordinator
        .begin_continue(
            &group_companion_continue_command(
                &current,
                first_speaker,
                "group-companion-once-reply",
            ),
            TimestampMillis::new(NOW.get() + 4),
            &CancellationToken::new(),
        )
        .expect("continue");
    let model = group_companion_participant_model(&current, first_speaker);
    let _ = finalize_started_turn(
        database,
        &continued.value,
        model,
        "group-companion-once-reply",
        NOW.get() + 5,
    );
    let current = ConversationReader::get(database, conversation.id)
        .expect("conversation after reply")
        .conversation;
    let _ = database
        .edit_message(
            &EditMessage {
                conversation_id: conversation.id,
                message_id: user_message_id,
                expected_revision: current.revision,
                operation: OperationToken {
                    key: key("group-companion-once-edit"),
                    request_digest: ContentHash::parse("ad".repeat(32)).expect("digest"),
                },
                draft: MessageEditDraft {
                    parts: vec![MessagePart::Text {
                        text: "Hello Ada, again.".into(),
                    }],
                    visibility: MessageVisibility::Visible,
                    pinned: false,
                    scene_edited: false,
                },
            },
            TimestampMillis::new(NOW.get() + 6),
        )
        .expect("edit user message");
    let current = ConversationReader::get(database, conversation.id)
        .expect("conversation after edit")
        .conversation;
    let _ = coordinator
        .begin_continue(
            &group_companion_continue_command(
                &current,
                first_speaker,
                "group-companion-once-reapply",
            ),
            TimestampMillis::new(NOW.get() + 7),
            &CancellationToken::new(),
        )
        .expect("continue reapplies the pending messages");
    assert_eq!(
        database
            .persona_relationship(first, None)
            .expect("relationship")
            .expect("addressed relationship")
            .0,
        Revision::INITIAL
    );
}

#[test]
fn group_companion_edited_user_message_is_not_applied_twice() {
    let (bug_database, bug_conversation, first, _) =
        launch_group_companion("group-companion-double-bug", true);
    let bug_database = &bug_database;
    let engine = group_companion_engine();
    let coordinator = CompanionTurnCoordinator::new(bug_database, Some(&engine));
    let sent = coordinator
        .begin_send(
            &direct_send_command(
                &bug_conversation,
                "group-companion-double-seed",
                "Hello Ada.",
            ),
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        )
        .expect("seed send");
    cancel_started_group_turn(
        bug_database,
        &sent.value,
        "group-companion-double-seed",
        NOW.get() + 2,
    );
    let current = ConversationReader::get(bug_database, bug_conversation.id)
        .expect("conversation after seed")
        .conversation;
    let sent = coordinator
        .begin_send(
            &direct_send_command(&current, "group-companion-double-first", "Hello Ada."),
            TimestampMillis::new(NOW.get() + 4),
            &CancellationToken::new(),
        )
        .expect("first send");
    let user_message_id = group_companion_user_message_id(&sent.value);
    cancel_started_group_turn(
        bug_database,
        &sent.value,
        "group-companion-double-first",
        NOW.get() + 5,
    );
    let current = ConversationReader::get(bug_database, bug_conversation.id)
        .expect("conversation before edit")
        .conversation;
    let _ = bug_database
        .edit_message(
            &EditMessage {
                conversation_id: bug_conversation.id,
                message_id: user_message_id,
                expected_revision: current.revision,
                operation: OperationToken {
                    key: key("group-companion-double-edit"),
                    request_digest: ContentHash::parse("bc".repeat(32)).expect("digest"),
                },
                draft: MessageEditDraft {
                    parts: vec![MessagePart::Text {
                        text: "Hello Ada, again.".into(),
                    }],
                    visibility: MessageVisibility::Visible,
                    pinned: false,
                    scene_edited: false,
                },
            },
            TimestampMillis::new(NOW.get() + 7),
        )
        .expect("edit first message");
    let current = ConversationReader::get(bug_database, bug_conversation.id)
        .expect("conversation after edit")
        .conversation;
    let _ = coordinator
        .begin_send(
            &direct_send_command(
                &current,
                "group-companion-double-second",
                "Hello Ada again.",
            ),
            TimestampMillis::new(NOW.get() + 8),
            &CancellationToken::new(),
        )
        .expect("second send");
    let bug_relationship = bug_database
        .persona_relationship(first, None)
        .expect("bug relationship")
        .expect("addressed relationship");

    let (control_database, control_conversation, control_first, _) =
        launch_group_companion("group-companion-double-control", true);
    let control_database = &control_database;
    let control_coordinator = CompanionTurnCoordinator::new(control_database, Some(&engine));
    let sent = control_coordinator
        .begin_send(
            &direct_send_command(
                &control_conversation,
                "group-companion-double-control-seed",
                "Hello Ada.",
            ),
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        )
        .expect("control seed send");
    cancel_started_group_turn(
        control_database,
        &sent.value,
        "group-companion-double-control-seed",
        NOW.get() + 2,
    );
    let conversation_off = set_group_companion_mode(
        control_database,
        control_conversation.id,
        false,
        "group-companion-double-control-off",
        NOW.get() + 3,
    );
    let sent = control_coordinator
        .begin_send(
            &direct_send_command(
                &conversation_off,
                "group-companion-double-control-first",
                "Hello Ada.",
            ),
            TimestampMillis::new(NOW.get() + 4),
            &CancellationToken::new(),
        )
        .expect("control first send");
    let user_message_id = group_companion_user_message_id(&sent.value);
    cancel_started_group_turn(
        control_database,
        &sent.value,
        "group-companion-double-control-first",
        NOW.get() + 5,
    );
    let current = ConversationReader::get(control_database, control_conversation.id)
        .expect("control conversation before edit")
        .conversation;
    let _ = control_database
        .edit_message(
            &EditMessage {
                conversation_id: control_conversation.id,
                message_id: user_message_id,
                expected_revision: current.revision,
                operation: OperationToken {
                    key: key("group-companion-double-control-edit"),
                    request_digest: ContentHash::parse("bd".repeat(32)).expect("digest"),
                },
                draft: MessageEditDraft {
                    parts: vec![MessagePart::Text {
                        text: "Hello Ada, again.".into(),
                    }],
                    visibility: MessageVisibility::Visible,
                    pinned: false,
                    scene_edited: false,
                },
            },
            TimestampMillis::new(NOW.get() + 7),
        )
        .expect("control edit first message");
    let conversation_on = set_group_companion_mode(
        control_database,
        control_conversation.id,
        true,
        "group-companion-double-control-on",
        NOW.get() + 8,
    );
    let _ = control_coordinator
        .begin_send(
            &direct_send_command(
                &conversation_on,
                "group-companion-double-control-second",
                "Hello Ada again.",
            ),
            TimestampMillis::new(NOW.get() + 8),
            &CancellationToken::new(),
        )
        .expect("control second send");
    let control_relationship = control_database
        .persona_relationship(control_first, None)
        .expect("control relationship")
        .expect("addressed relationship");

    assert_eq!(bug_relationship.1, control_relationship.1);
}

#[test]
fn group_companion_mode_off_takes_the_plain_path() {
    let (database, conversation, _, _) = launch_group_companion("group-companion-off", false);
    let database = &database;
    let engine = group_companion_engine();
    let sent = CompanionTurnCoordinator::new(database, Some(&engine))
        .begin_send(
            &direct_send_command(&conversation, "group-companion-off-user", "Hello Ada."),
            TimestampMillis::new(NOW.get() + 1),
            &CancellationToken::new(),
        )
        .expect("send");
    let user_message_id = group_companion_user_message_id(&sent.value);
    assert!(
        database
            .checkpoints_for_message(conversation.id, user_message_id)
            .expect("checkpoints")
            .is_empty()
    );
}
