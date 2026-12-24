use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use lettuce_companions::{
    CompanionRuntimeState, CompanionStateOwner, CompanionStateRepository,
    CompanionTurnEffectRepository, EffectSource, EmotionClassification, EmotionLabelScore,
    GroupCompanionMemberState, GroupCompanionRepository, group_member_runtime_state,
};
use lettuce_contracts::RequiredModel;
use lettuce_jobs::handle::CancellationToken;
use lettuce_types::MessageId;

use super::*;
use crate::api::conversations::turns_tests::{open, regenerate_request, run_generation};
use crate::api::models::{ModelLoad, ModelLoader};
use crate::api::tests::{RecordingStream, harness_in, send};
use crate::{CompanionEmotionEngine, CompanionEmotionGenerationError, MemoryEmbeddingEngine};

/// Answers with the feeling it is set to; without one every classification fails.
#[derive(Clone)]
struct Feeling(Arc<Mutex<Option<&'static str>>>);

impl Feeling {
    fn set(&self, label: Option<&'static str>) {
        *self.0.lock().expect("feeling") = label;
    }
}

impl CompanionEmotionEngine for Feeling {
    fn classify_emotion(
        &self,
        _text: &str,
        _cancellation: &CancellationToken,
    ) -> Result<Option<EmotionClassification>, CompanionEmotionGenerationError> {
        let Some(label) = *self.0.lock().expect("feeling") else {
            return Err(CompanionEmotionGenerationError::Unavailable);
        };
        Ok(Some(EmotionClassification {
            windows: vec![vec![EmotionLabelScore {
                label: label.into(),
                score: 1.0,
                threshold: 0.0,
            }]],
        }))
    }
}

#[async_trait]
impl ModelLoader for Feeling {
    fn installed(&self, _context: &ApiContext, _model: RequiredModel) -> bool {
        true
    }

    async fn prepare(&self, _context: &ApiContext) -> bool {
        true
    }

    fn embedding(&self, _context: &ApiContext) -> ModelLoad<Arc<dyn MemoryEmbeddingEngine>> {
        ModelLoad::Loaded(Arc::new(crate::api::models::tests::FixedEmbedding))
    }

    fn emotion(&self, _context: &ApiContext) -> ModelLoad<Arc<dyn CompanionEmotionEngine>> {
        ModelLoad::Loaded(Arc::new(self.clone()))
    }
}

/// A chat with a companion, alone or in a group, that answered one message.
struct Played {
    harness: Harness,
    feeling: Feeling,
    chat: String,
    ada: CharacterId,
    group: bool,
    reply: MessageId,
}

impl Played {
    async fn new(group: bool) -> Self {
        let feeling = Feeling(Arc::new(Mutex::new(Some("love"))));
        let harness = harness_in(
            Reply::Text("A first answer."),
            Arc::new(lettuce_jobs::SystemClock),
            None,
            None,
            Arc::new(feeling.clone()),
        );
        crate::api::models::tests::enable_dynamic_memory(&harness);
        let database = harness.context.backend().database();
        let ada = crate::api::tests::create_character(
            database,
            "Ada",
            lettuce_characters::CharacterDefaults {
                interaction_mode: lettuce_characters::InteractionMode::Companion,
                companion_soul: Some(lettuce_companions::CompanionSoulConfig::default()),
                ..lettuce_characters::CharacterDefaults::default()
            },
        );
        let chat = if group {
            let bea = seed_named_character(database, "Bea");
            let members = vec![member(ada, 0), member(bea, 1)];
            let group_id = seed_group(database, members, None, |group| group.companion_mode = true);
            launch_group_chat(&harness, group_id, "log-launch").await
        } else {
            launch_companion(&harness, ada, "log-launch").await
        };
        send(
            &harness,
            &chat,
            "log-send",
            "Hello Ada.",
            Arc::new(RecordingStream::default()),
        )
        .await
        .expect("send");
        feeling.set(Some("anger"));
        run_generation(&harness).await;
        let view = open(&harness, &chat).await;
        let reply = view
            .messages
            .items
            .last()
            .expect("reply")
            .id
            .parse()
            .expect("message id");
        Self {
            harness,
            feeling,
            chat,
            ada,
            group,
            reply,
        }
    }

    fn database(&self) -> &lettuce_database::Database {
        self.harness.context.backend().database()
    }

    fn id(&self) -> ConversationId {
        self.chat.parse().expect("conversation id")
    }

    fn owner(&self) -> CompanionStateOwner {
        CompanionStateOwner {
            conversation_id: self.id(),
            character_id: self.ada,
            persona_id: None,
        }
    }

    fn group_state(&self) -> GroupCompanionMemberState {
        let branch = ConversationReader::get(self.database(), self.id())
            .expect("conversation")
            .conversation
            .active_branch_id;
        self.database()
            .group_member_states(self.id(), branch)
            .expect("states")
            .remove(&self.ada)
            .expect("member")
    }

    /// How Ada stands toward the user at the end of the chat.
    fn state(&self) -> CompanionRuntimeState {
        if self.group {
            return group_member_runtime_state(
                &self.group_state(),
                None,
                None,
                &Default::default(),
            );
        }
        CompanionStateRepository::get(self.database(), self.owner())
            .expect("state")
            .expect("companion chat")
            .state
    }

    fn before(&self, message: MessageId) -> Option<CompanionRuntimeState> {
        if self.group {
            return self
                .database()
                .group_log_rows(self.id(), &[message])
                .expect("rows")
                .into_iter()
                .find(|row| row.character_id == self.ada && row.source == EffectSource::Turn)
                .map(|row| row.pre_state);
        }
        self.database()
            .companion_pre_state_for_message(self.owner(), message)
            .expect("pre-state")
    }

    async fn edit(&self, text: &str, key: &str) {
        message_edit(
            &self.harness.context,
            dto::MessageEditRequest {
                conversation_id: self.chat.clone(),
                message_id: self.reply.to_string(),
                expected_revision: open(&self.harness, &self.chat).await.revision,
                text: text.into(),
                keep_media: Vec::new(),
                client_operation_id: key.into(),
            },
        )
        .await
        .expect("an edit is always saved");
    }

    async fn regenerate(&self, text: &'static str, key: &str) {
        *self.harness.provider.response_hook.lock().expect("hook") =
            Some(Arc::new(move |_, outcome| {
                for candidate in &mut outcome.candidates {
                    candidate.parts =
                        vec![lettuce_conversations::MessagePart::Text { text: text.into() }];
                }
            }));
        let request = regenerate_request(&self.harness, &self.chat, &self.reply.to_string(), key);
        conversation_regenerate(
            &self.harness.context,
            request,
            Arc::new(RecordingStream::default()),
        )
        .await
        .expect("regenerate");
        run_generation(&self.harness).await;
    }

    async fn choose(&self, index: usize, key: &str) {
        let candidates = message_candidates(
            &self.harness.context,
            dto::MessageHistoryRequest {
                message_id: self.reply.to_string(),
                cursor: None,
            },
        )
        .await
        .expect("candidates");
        message_candidate_select(
            &self.harness.context,
            dto::MessageCandidateSelectRequest {
                conversation_id: self.chat.clone(),
                message_id: self.reply.to_string(),
                expected_revision: open(&self.harness, &self.chat).await.revision,
                candidate_id: candidates.items[index].id.clone(),
                client_operation_id: key.into(),
            },
        )
        .await
        .expect("a candidate can always be chosen");
    }

    /// Everything the last request said besides the transcript.
    fn last_instructions(&self) -> String {
        let requests = self.harness.provider.requests.lock().expect("requests");
        requests
            .last()
            .expect("request")
            .context
            .messages
            .iter()
            .filter(|message| {
                !matches!(
                    message.role,
                    lettuce_conversations::MessageRole::User
                        | lettuce_conversations::MessageRole::Assistant
                )
            })
            .flat_map(|message| &message.parts)
            .filter_map(|part| match part {
                lettuce_conversations::ProviderContextPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_text_whose_effect_is_unknown_never_keeps_the_effect_of_the_old_text() {
    for group in [false, true] {
        let played = Played::new(group).await;
        let before = played.before(played.reply).expect("the reply is logged");
        let angry = played.state();
        assert_ne!(angry, before);

        // Nothing about the text changed, so nothing about its effect is in doubt.
        played.feeling.set(None);
        played.edit("A first answer.", "log-edit-same").await;
        assert_eq!(played.state(), angry, "group {group}");

        played.edit("Something else.", "log-edit-unknown").await;
        assert_eq!(played.state(), before, "group {group}");
        assert_eq!(played.before(played.reply), None, "group {group}");
        assert!(
            open(&played.harness, &played.chat).await.messages.items.last().expect("reply").parts.iter()
                .any(|part| matches!(part, dto::MessagePartView::Text { text } if text == "Something else."))
        );

        played.feeling.set(Some("anger"));
        played
            .regenerate("A second answer.", "log-regenerate-known")
            .await;
        assert_eq!(
            played.before(played.reply).as_ref(),
            Some(&before),
            "group {group}"
        );
        assert_ne!(played.state(), before);

        played.feeling.set(None);
        played
            .regenerate("A third answer.", "log-regenerate-unknown")
            .await;
        assert_eq!(played.state(), before, "group {group}");
        assert_eq!(played.before(played.reply), None, "group {group}");

        played.feeling.set(Some("anger"));
        played.choose(1, "log-choose-known").await;
        assert_eq!(
            played.before(played.reply).as_ref(),
            Some(&before),
            "group {group}"
        );
        assert_ne!(played.state(), before);

        played.feeling.set(None);
        played.choose(2, "log-choose-unknown").await;
        assert_eq!(played.state(), before, "group {group}");
        assert_eq!(played.before(played.reply), None, "group {group}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn outside_companion_mode_a_failed_classification_takes_nothing_back() {
    let played = Played::new(true).await;
    let angry = played.state();
    let revision = open(&played.harness, &played.chat).await.revision;
    crate::launch::tests::set_group_companion_mode(
        played.database(),
        played.id(),
        false,
        "log-mode-off",
        played.harness.context.now().get(),
    );
    assert_ne!(open(&played.harness, &played.chat).await.revision, revision);
    played.feeling.set(None);
    played.edit("Something else.", "log-edit-plain").await;
    played
        .regenerate("A second answer.", "log-regenerate-plain")
        .await;
    played.choose(0, "log-choose-plain").await;
    assert_eq!(played.state(), angry);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_regenerated_reply_is_written_from_the_state_before_the_old_one() {
    for group in [false, true] {
        let played = Played::new(group).await;
        let first = played.last_instructions();
        played
            .regenerate("A second answer.", "prompt-regenerate")
            .await;
        let again = played.last_instructions();
        assert_eq!(again, first, "group {group}");
        // The state the old reply left would have read differently.
        send(
            &played.harness,
            &played.chat,
            "prompt-next",
            "And now?",
            Arc::new(RecordingStream::default()),
        )
        .await
        .expect("send");
        run_generation(&played.harness).await;
        assert_ne!(played.last_instructions(), first, "group {group}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_last_message_of_a_fresh_fork_is_calculated_again_when_it_changes() {
    for group in [false, true] {
        let played = Played::new(group).await;
        let before = played.before(played.reply).expect("the reply is logged");
        let angry = played.state();
        conversation_branch_fork(
            &played.harness.context,
            dto::ConversationBranchForkRequest {
                conversation_id: played.chat.clone(),
                message_id: played.reply.to_string(),
                expected_revision: open(&played.harness, &played.chat).await.revision,
                client_operation_id: "fork".into(),
            },
        )
        .await
        .expect("fork");
        assert_eq!(played.state(), angry);
        played.feeling.set(Some("love"));
        played.edit("How lovely.", "fork-edit").await;
        assert_eq!(
            played.before(played.reply).as_ref(),
            Some(&before),
            "group {group}"
        );
        assert_ne!(
            played.state().emotional_state.levels,
            angry.emotional_state.levels,
            "group {group}"
        );
        assert_ne!(played.state(), before);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_member_takes_its_state_into_its_own_chat_and_back_and_shares_neither() {
    let played = Played::new(true).await;
    let left = played.state();
    let in_group = played.group_state();
    let view = open(&played.harness, &played.chat).await;
    let own = conversation_branch_to_character_from_message(
        &played.harness.context,
        dto::ConversationCharacterCopyRequest {
            conversation_id: played.chat.clone(),
            message_id: played.reply.to_string(),
            character_id: played.ada.to_string(),
            expected_revision: Some(view.revision),
            client_operation_id: "own-chat".into(),
        },
    )
    .await
    .expect("copy to the member")
    .conversation_id;
    let owner = CompanionStateOwner {
        conversation_id: own.parse().expect("conversation id"),
        ..played.owner()
    };
    let state = || {
        CompanionStateRepository::get(played.database(), owner)
            .expect("state")
            .expect("companion chat")
            .state
    };
    assert_eq!(state().emotional_state, left.emotional_state);
    assert_eq!(state().relationship_state, left.relationship_state);

    played.feeling.set(Some("love"));
    send(
        &played.harness,
        &own,
        "own-send",
        "Only us now.",
        Arc::new(RecordingStream::default()),
    )
    .await
    .expect("send");
    run_generation(&played.harness).await;
    let moved = state();
    assert_ne!(moved.relationship_state, left.relationship_state);
    assert_eq!(
        played.group_state(),
        in_group,
        "the group does not notice the copy"
    );

    let view = open(&played.harness, &own).await;
    let other = seed_named_character(played.database(), "Cas");
    let group = conversation_branch_direct_to_group(
        &played.harness.context,
        dto::ConversationGroupCopyRequest {
            conversation_id: own.clone(),
            message_id: view.messages.items.last().expect("reply").id.clone(),
            character_ids: vec![played.ada.to_string(), other.to_string()],
            title: None,
            expected_revision: Some(view.revision),
            client_operation_id: "new-group".into(),
        },
    )
    .await
    .expect("copy to a group")
    .conversation_id;
    let id: ConversationId = group.parse().expect("conversation id");
    let branch = ConversationReader::get(played.database(), id)
        .expect("group")
        .conversation
        .active_branch_id;
    let states = played
        .database()
        .group_member_states(id, branch)
        .expect("states");
    let ada = group_member_runtime_state(&states[&played.ada], None, None, &Default::default());
    assert_eq!(ada.emotional_state, moved.emotional_state);
    assert_eq!(ada.relationship_state, moved.relationship_state);
    assert_eq!(
        states[&other],
        lettuce_companions::initial_group_member_state(&Default::default())
    );
    assert_eq!(state(), moved);
}

async fn talk(played: &Played, chat: &str, text: &str, key: &str) {
    send(
        &played.harness,
        chat,
        key,
        text,
        Arc::new(RecordingStream::default()),
    )
    .await
    .expect("send");
    run_generation(&played.harness).await;
}

async fn use_persona(played: &Played, chat: &str, change: dto::ChoiceChange) {
    let settings = conversation_settings_get(
        &played.harness.context,
        dto::ConversationSettingsGetRequest {
            conversation_id: chat.into(),
        },
    )
    .await
    .expect("settings");
    conversation_settings_update(
        &played.harness.context,
        dto::ConversationSettingsUpdateRequest {
            conversation_id: chat.into(),
            expected_settings_revision: settings.settings_revision,
            patch: dto::ConversationSettingsPatch {
                persona: Some(change),
                ..dto::ConversationSettingsPatch::default()
            },
        },
    )
    .await
    .expect("persona");
}

async fn delete_persona(played: &Played, persona: lettuce_types::PersonaId, key: &str) {
    persona_delete(
        &played.harness.context,
        dto::PersonaDeleteRequest {
            persona_id: persona.to_string(),
            expected_revision: 1,
            client_operation_id: key.into(),
        },
    )
    .await
    .expect("delete persona");
}

fn exists(database: &lettuce_database::Database, chat: &str) -> bool {
    match ConversationReader::get(database, chat.parse().expect("conversation id")) {
        Ok(_) => true,
        Err(lettuce_conversations::ConversationRepositoryError::NotFound) => false,
        Err(error) => panic!("conversation: {error:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_persona_takes_its_chats_and_leaves_the_ones_that_moved_on() {
    for group in [false, true] {
        let played = Played::new(group).await;
        let database = played.database();
        let robin = crate::launch::tests::seed_persona(database, "Robin");
        let sam = crate::launch::tests::seed_persona(database, "Sam");
        let set = |id: lettuce_types::PersonaId| dto::ChoiceChange::Set { id: id.to_string() };

        use_persona(&played, &played.chat, set(robin)).await;
        talk(&played, &played.chat, "Robin here.", "robin-send").await;
        let robins_message = open(&played.harness, &played.chat)
            .await
            .messages
            .items
            .last()
            .expect("reply")
            .id
            .clone();
        use_persona(&played, &played.chat, set(sam)).await;
        let mood = played.group.then(|| played.group_state());

        persona_default_set(
            &played.harness.context,
            dto::PersonaDefaultSetRequest {
                persona_id: robin.to_string(),
                expected_revision: 1,
                client_operation_id: "default".into(),
            },
        )
        .await
        .expect("default persona");
        let launched = launch_companion(&played.harness, played.ada, "robins-chat").await;
        let moved = launch_companion(&played.harness, played.ada, "moved-chat").await;
        talk(&played, &launched, "Robin here.", "launched-send").await;
        talk(&played, &moved, "Robin here.", "moved-send").await;
        use_persona(&played, &moved, set(sam)).await;

        delete_persona(&played, robin, "delete-robin").await;
        assert!(!exists(database, &launched), "group {group}");
        assert!(exists(database, &played.chat), "group {group}");
        assert!(exists(database, &moved), "group {group}");
        if let Some(mood) = mood {
            let after = played.group_state();
            assert_eq!(after.emotional_state, mood.emotional_state);
            assert_eq!(after.member_relationships, mood.member_relationships);
            assert!(
                mood.persona_relationships
                    .iter()
                    .any(|stance| stance.persona_id == Some(robin))
            );
            assert!(
                after
                    .persona_relationships
                    .iter()
                    .all(|stance| stance.persona_id != Some(robin))
            );
        } else {
            let owner = CompanionStateOwner {
                persona_id: Some(robin),
                ..played.owner()
            };
            let message = robins_message.parse().expect("message id");
            assert_eq!(
                database
                    .companion_pre_state_for_message(owner, message)
                    .expect("row"),
                None
            );
        }

        // Following the launch settings again must not bring the deleted persona back.
        use_persona(&played, &moved, dto::ChoiceChange::Reset).await;
        let conversation = ConversationReader::get(database, moved.parse().expect("id"))
            .expect("conversation")
            .conversation;
        assert_eq!(
            lettuce_conversations::effective_persona(&conversation),
            None
        );
        talk(&played, &moved, "Nobody special.", "moved-again").await;

        delete_persona(&played, sam, "delete-sam").await;
        assert!(!exists(database, &played.chat), "group {group}");
        assert!(exists(database, &moved), "group {group}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_owner_deleted_elsewhere_takes_its_chats_here_unless_they_went_on() {
    use lettuce_database::LibraryKind;
    for kind in [
        LibraryKind::Persona,
        LibraryKind::Character,
        LibraryKind::Group,
    ] {
        for went_on in [false, true] {
            let played = Played::new(kind == LibraryKind::Group).await;
            let here = played.database();
            let owner = match &ConversationReader::get(here, played.id())
                .expect("chat")
                .conversation
                .kind
            {
                lettuce_conversations::ConversationKind::Group(details) => {
                    details.group.source_id.to_string()
                }
                _ if kind == LibraryKind::Character => played.ada.to_string(),
                _ => {
                    let robin = crate::launch::tests::seed_persona(here, "Robin").to_string();
                    use_persona(
                        &played,
                        &played.chat,
                        dto::ChoiceChange::Set { id: robin.clone() },
                    )
                    .await;
                    talk(&played, &played.chat, "Robin here.", "robin-send").await;
                    robin
                }
            };
            let there = lettuce_database::Database::open_in_memory().expect("database");
            let now = played.harness.context.now().get();
            crate::launch::tests::sync_prompts(here, &there, now);
            crate::launch::tests::sync_prompts(&there, here, now + 1);
            assert!(exists(&there, &played.chat));

            there
                .purge_library_operation(
                    kind,
                    &owner,
                    lettuce_types::Revision::INITIAL,
                    "delete",
                    "digest",
                    lettuce_types::TimestampMillis::new(now + 2),
                )
                .expect("delete there");
            assert!(!exists(&there, &played.chat));
            if went_on {
                talk(&played, &played.chat, "Still here.", "later-send").await;
            }
            crate::launch::tests::sync_prompts(&there, here, now + 3);
            here.run_queued_purges(lettuce_types::TimestampMillis::new(now + 4))
                .expect("purges");
            assert_eq!(exists(here, &played.chat), went_on, "{kind:?}");
            assert_eq!(
                here.purge_notices().expect("notices").is_empty(),
                !went_on,
                "{kind:?}"
            );
            crate::launch::tests::sync_prompts(here, &there, now + 5);
            assert_eq!(exists(&there, &played.chat), went_on, "{kind:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chat_keeps_its_persona_and_relationship_when_the_default_changes() {
    let played = Played::new(false).await;
    let database = played.database();
    let robin = crate::launch::tests::seed_persona(database, "Robin");
    let sam = crate::launch::tests::seed_persona(database, "Sam");
    let mut revision = 1;
    let mut chats = Vec::new();
    for (persona, key) in [(robin, "first"), (sam, "second")] {
        revision = persona_default_set(
            &played.harness.context,
            dto::PersonaDefaultSetRequest {
                persona_id: persona.to_string(),
                expected_revision: revision,
                client_operation_id: key.into(),
            },
        )
        .await
        .expect("default persona")
        .revision;
        let chat = launch_companion(&played.harness, played.ada, key).await;
        talk(&played, &chat, "Hello Ada.", &format!("{key}-send")).await;
        chats.push(chat);
    }
    talk(&played, &chats[0], "Still me.", "first-again").await;
    let conversation = ConversationReader::get(database, chats[0].parse().expect("id"))
        .expect("conversation")
        .conversation;
    let spoken_to = crate::generation::live_sources::live_persona(database, &conversation, None)
        .expect("persona")
        .map(|persona| persona.id);
    let logged =
        lettuce_conversations::effective_persona(&conversation).map(|persona| persona.source_id);
    assert_eq!((spoken_to, logged), (Some(robin), Some(robin)));

    delete_persona(&played, robin, "delete-robin").await;
    assert!(!exists(database, &chats[0]));
    assert!(exists(database, &chats[1]));
}

fn become_companion(database: &lettuce_database::Database, character: CharacterId, essence: &str) {
    use lettuce_characters::CharacterRepository;
    let stored = CharacterRepository::get(database, character)
        .expect("read")
        .expect("character")
        .character;
    let mut defaults = stored.defaults;
    defaults.interaction_mode = lettuce_characters::InteractionMode::Companion;
    let mut config = lettuce_companions::CompanionSoulConfig::default();
    config.soul.essence = essence.into();
    defaults.companion_soul = Some(config);
    CharacterRepository::update_defaults(
        database,
        character,
        stored.revision,
        defaults,
        lettuce_types::TimestampMillis::new(stored.updated_at.get() + 1),
    )
    .expect("companion");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_roleplay_chat_goes_on_with_its_memory_when_its_character_becomes_a_companion() {
    use lettuce_memory::MemoryRepository;

    let played = Played::new(false).await;
    let database = played.database();
    let character = seed_named_character(database, "Late");
    let chat = launch_companion(&played.harness, character, "late").await;
    let conversation = ConversationReader::get(database, chat.parse().expect("id"))
        .expect("conversation")
        .conversation;
    let space = || {
        database
            .get_for_branch(conversation.id, conversation.active_branch_id)
            .expect("memory")
            .expect("every chat starts with a memory space")
            .id
    };
    let launched = space();
    talk(&played, &chat, "Hello.", "late-first").await;

    become_companion(database, character, "");
    talk(&played, &chat, "Still there?", "late-second").await;
    assert_eq!(
        open(&played.harness, &chat).await.messages.items.len(),
        4,
        "the companion answers"
    );
    memory_get(
        &played.harness.context,
        dto::ConversationRequest {
            conversation_id: chat.clone(),
        },
    )
    .await
    .expect("memory");
    assert_eq!(space(), launched);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_group_chat_that_took_its_persona_over_at_launch_goes_with_it() {
    let played = Played::new(true).await;
    let database = played.database();
    let robin = crate::launch::tests::seed_persona(database, "Robin");
    let sam = crate::launch::tests::seed_persona(database, "Sam");
    let group = match &ConversationReader::get(database, played.id())
        .expect("chat")
        .conversation
        .kind
    {
        lettuce_conversations::ConversationKind::Group(details) => details.group.source_id,
        other => panic!("expected a group, got {other:?}"),
    };
    let mut revision = 1;
    let mut chats = Vec::new();
    for (persona, key) in [(robin, "robins"), (sam, "sams")] {
        revision = persona_default_set(
            &played.harness.context,
            dto::PersonaDefaultSetRequest {
                persona_id: persona.to_string(),
                expected_revision: revision,
                client_operation_id: key.into(),
            },
        )
        .await
        .expect("default persona")
        .revision;
        let chat = launch_group_chat(&played.harness, group, key).await;
        talk(&played, &chat, "Hello all.", &format!("{key}-send")).await;
        chats.push(chat);
    }

    delete_persona(&played, robin, "delete-robin").await;
    assert!(!exists(database, &chats[0]));
    assert!(exists(database, &chats[1]), "another persona's chat stays");
    assert!(
        exists(database, &played.chat),
        "a chat without a persona stays"
    );
}

fn grown_fact(id: &str) -> lettuce_companions::SoulFact {
    lettuce_companions::SoulFact {
        id: id.into(),
        category: lettuce_companions::SoulCategory::Traits,
        value: "Dry humor".into(),
        kind: lettuce_companions::SoulFactKind::Authored,
        policy: lettuce_companions::SoulFactPolicy::Current,
        slot: "traits".into(),
        confidence: 1.0,
        evidence_count: 1,
        weight: 1.0,
        valid_from: lettuce_types::TimestampMillis::new(1),
        valid_until: None,
        locked: false,
        source_memory_ids: vec![],
        created_at: lettuce_types::TimestampMillis::new(1),
        supersedes: vec![],
        superseded_by: None,
        superseded_at: None,
    }
}

async fn soul_facts(played: &Played, chat: &str, character: CharacterId) -> Vec<(String, bool)> {
    companion_soul_get(
        &played.harness.context,
        dto::CompanionSoulGetRequest {
            character_id: character.to_string(),
            conversation_id: chat.into(),
        },
    )
    .await
    .expect("soul")
    .growth
    .facts
    .into_iter()
    .map(|fact| (fact.id, fact.locked))
    .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn soul_commands_for_a_group_member_act_on_its_soul_in_that_group_chat_only() {
    let played = Played::new(true).await;
    let database = played.database();
    let authored = |name: &str| {
        crate::api::tests::create_character(
            database,
            name,
            lettuce_characters::CharacterDefaults {
                interaction_mode: lettuce_characters::InteractionMode::Companion,
                companion_soul: Some(lettuce_companions::CompanionSoulConfig {
                    authored_facts: vec![grown_fact("authored-fact")],
                    ..lettuce_companions::CompanionSoulConfig::default()
                }),
                ..lettuce_characters::CharacterDefaults::default()
            },
        )
    };
    let (cleo, dara) = (authored("Cleo"), authored("Dara"));
    let group = seed_group(
        database,
        vec![member(cleo, 0), member(dara, 1)],
        None,
        |group| group.companion_mode = true,
    );
    let first = launch_group_chat(&played.harness, group, "soul-first").await;
    let second = launch_group_chat(&played.harness, group, "soul-second").await;
    for (chat, key) in [(&first, "soul-first-send"), (&second, "soul-second-send")] {
        talk(&played, chat, "Hello both.", key).await;
    }
    let untouched = vec![("authored-fact".to_owned(), false)];
    assert_eq!(soul_facts(&played, &first, cleo).await, untouched);

    let lock = dto::CompanionSoulGrowthLockRequest {
        character_id: cleo.to_string(),
        conversation_id: first.clone(),
        fact_id: "authored-fact".into(),
        locked: true,
        client_operation_id: "member-lock".into(),
    };
    assert!(
        companion_soul_growth_lock(&played.harness.context, lock)
            .await
            .expect("lock")
    );
    assert_eq!(
        soul_facts(&played, &first, cleo).await,
        vec![("authored-fact".to_owned(), true)]
    );

    let remove = dto::CompanionSoulGrowthRemoveRequest {
        character_id: cleo.to_string(),
        conversation_id: first.clone(),
        fact_id: "authored-fact".into(),
        client_operation_id: "member-remove".into(),
    };
    assert!(
        companion_soul_growth_remove(&played.harness.context, remove)
            .await
            .expect("remove")
    );
    assert!(soul_facts(&played, &first, cleo).await.is_empty());

    let clear = dto::CompanionSoulGrowthClearRequest {
        character_id: dara.to_string(),
        conversation_id: second.clone(),
        client_operation_id: "member-clear".into(),
    };
    assert_eq!(
        companion_soul_growth_clear(&played.harness.context, clear)
            .await
            .expect("clear"),
        1
    );
    assert!(soul_facts(&played, &second, dara).await.is_empty());

    assert_eq!(
        soul_facts(&played, &first, dara).await,
        untouched,
        "the other member"
    );
    assert_eq!(
        soul_facts(&played, &second, cleo).await,
        untouched,
        "the other chat"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_character_changed_on_another_device_leaves_the_soul_of_a_chat_alone() {
    use lettuce_characters::CharacterRepository;

    let played = Played::new(false).await;
    let here = played.database();
    let character = companion(&played.harness, "Soulful");
    let chat = launch_companion(&played.harness, character, "soul-chat").await;
    let lock = dto::CompanionSoulGrowthLockRequest {
        character_id: character.to_string(),
        conversation_id: chat.clone(),
        fact_id: "authored-fact".into(),
        locked: true,
        client_operation_id: "soul-lock".into(),
    };
    assert!(
        companion_soul_growth_lock(&played.harness.context, lock)
            .await
            .expect("lock")
    );
    let before = soul_facts(&played, &chat, character).await;
    assert_eq!(before, vec![("authored-fact".to_owned(), true)]);

    let there = lettuce_database::Database::open_in_memory().expect("database");
    let now = played.harness.context.now().get();
    crate::launch::tests::sync_prompts(here, &there, now);
    crate::launch::tests::sync_prompts(&there, here, now + 1);
    become_companion(&there, character, "Changed elsewhere");
    crate::launch::tests::sync_prompts(&there, here, now + 2);

    let synced = CharacterRepository::get(here, character)
        .expect("read")
        .expect("character")
        .character;
    let config = synced.defaults.companion_soul.expect("soul config");
    assert_eq!(config.soul.essence, "Changed elsewhere");
    assert!(config.authored_facts.is_empty());
    assert_eq!(soul_facts(&played, &chat, character).await, before);
}
