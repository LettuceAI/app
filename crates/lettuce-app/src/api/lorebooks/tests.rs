use std::sync::Arc;

use lettuce_characters::CharacterRepository;
use lettuce_context::{
    BindingInsertionTarget, CharacterLorebookBindingRepository, GroupLorebookBindingRepository,
    LorebookBindingCreate, LorebookRepository, PersonaLorebookBindingRepository,
};
use lettuce_contracts::{self as dto, ApiErrorCode};
use lettuce_conversations::{
    ArtifactTransferError, ConversationArtifactTransferPort, ConversationReader,
    TrustedArtifactDescriptor, TrustedArtifactSink,
};
use lettuce_transfer::{
    BackupConversationArtifact, ProviderBackupGraph, ProviderBackupRestoreWriter,
    ProviderBackupSource,
};
use lettuce_types::{CharacterId, ConversationId, LorebookId, TimestampMillis};

use crate::api::conversations::turns_tests::run_generation;
use crate::api::tests::{Harness, RecordingStream, Reply, harness, launch, send};
use crate::api::*;

pub(in crate::api) fn entry(
    title: &str,
    content: &str,
    keyword: Option<&str>,
) -> dto::LorebookEntryInput {
    dto::LorebookEntryInput {
        title: title.into(),
        enabled: true,
        always_active: keyword.is_none(),
        keywords: keyword
            .map(|keyword| vec![keyword.into()])
            .unwrap_or_default(),
        secondary_keywords: Vec::new(),
        secondary_logic: dto::LorebookSecondaryLogic::AndAny,
        case_sensitive: false,
        keyword_mode: dto::LorebookKeywordMode::Literal,
        content: content.into(),
        priority: 0,
    }
}

pub(in crate::api) async fn create(
    harness: &Harness,
    key: &str,
    name: &str,
    entries: Vec<dto::LorebookEntryInput>,
) -> dto::LorebookView {
    lorebook_create(
        &harness.context,
        dto::LorebookCreateRequest {
            client_operation_id: key.into(),
            metadata: dto::LorebookMetadataInput {
                name: name.into(),
                detection: dto::LorebookDetection::RecentMessages,
                icon_asset_id: None,
            },
            entries,
        },
    )
    .await
    .expect("create lorebook")
}

#[tokio::test]
async fn catalog_feed_lorebook_create_delete_and_replay_emit_only_commits() {
    let harness = harness(Reply::Text("unused"));
    let before = harness
        .events
        .events()
        .iter()
        .filter(|event| **event == dto::ApiEvent::LorebooksChanged)
        .count();
    let book = create(
        &harness,
        "feed-book",
        "Book",
        vec![entry("Entry", "Content", None)],
    )
    .await;
    create(
        &harness,
        "feed-book",
        "Book",
        vec![entry("Entry", "Content", None)],
    )
    .await;
    assert_eq!(
        harness
            .events
            .events()
            .iter()
            .filter(|event| **event == dto::ApiEvent::LorebooksChanged)
            .count(),
        before + 1
    );
    let request = dto::LorebookRevisionRequest {
        client_operation_id: "feed-delete".into(),
        lorebook_id: book.lorebook.id,
        expected_revision: book.lorebook.revision,
    };
    lorebook_delete(&harness.context, request.clone())
        .await
        .expect("delete");
    lorebook_delete(&harness.context, request)
        .await
        .expect("replay delete");
    assert_eq!(
        harness
            .events
            .events()
            .iter()
            .filter(|event| **event == dto::ApiEvent::LorebooksChanged)
            .count(),
        before + 2
    );
}

pub(super) fn bind_character(harness: &Harness, character: CharacterId, book: &str) {
    let database = harness.context.backend().database();
    let revision = CharacterRepository::get(database, character)
        .expect("character")
        .expect("exists")
        .character
        .revision;
    database
        .bind_character_lorebook(
            character,
            revision,
            LorebookBindingCreate {
                lorebook_id: book.parse().expect("id"),
                target: BindingInsertionTarget::Append,
            },
            TimestampMillis::new(2),
        )
        .expect("bind");
}

struct Collected(Vec<u8>);

impl TrustedArtifactSink for Collected {
    fn begin(&mut self, _: &TrustedArtifactDescriptor) -> Result<(), ArtifactTransferError> {
        Ok(())
    }

    fn chunk(&mut self, bytes: &[u8]) -> Result<(), ArtifactTransferError> {
        self.0.extend_from_slice(bytes);
        Ok(())
    }

    fn finish(&mut self) -> Result<(), ArtifactTransferError> {
        Ok(())
    }
}

/// Exports the database with its artifacts, restores it into an empty one
/// and returns the restored database once its graph reads back equal.
pub(in crate::api) fn backup_round_trip(
    database: &lettuce_database::Database,
) -> lettuce_database::Database {
    let mut graph: ProviderBackupGraph = database.read_provider_backup_graph().expect("export");
    lettuce_transfer::canonicalize_and_validate(&mut graph).expect("canonical graph");
    let artifacts = lettuce_transfer::provider_backup_artifact_requirements(&graph)
        .expect("artifact requirements")
        .into_iter()
        .map(|descriptor| {
            let mut sink = Collected(Vec::new());
            match &descriptor {
                TrustedArtifactDescriptor::Snapshot(reference) => {
                    database.export_snapshot(reference.artifact_id, &mut sink)
                }
                TrustedArtifactDescriptor::Replay(reference) => {
                    database.export_replay(reference.artifact_id, &mut sink)
                }
            }
            .expect("export artifact");
            BackupConversationArtifact {
                descriptor,
                bytes: zeroize::Zeroizing::new(sink.0),
            }
        })
        .collect::<Vec<_>>();
    let restored = lettuce_database::Database::open_in_memory().expect("restore target");
    restored
        .restore_provider_backup_graph(&graph, &artifacts)
        .expect("restore");
    let mut round_trip = restored.read_provider_backup_graph().expect("reread");
    lettuce_transfer::canonicalize_and_validate(&mut round_trip).expect("canonical restored");
    assert_eq!(round_trip, graph);
    restored
}

pub(super) fn turn_lorebooks(
    database: &lettuce_database::Database,
    conversation: &str,
) -> Vec<(LorebookId, String)> {
    let id = conversation.parse::<ConversationId>().expect("id");
    database
        .read_provider_backup_graph()
        .expect("graph")
        .conversation_runtime
        .conversations
        .iter()
        .filter(|runtime| runtime.conversation_id == id)
        .flat_map(|runtime| runtime.turns.iter())
        .flat_map(|turn| turn.turn.lorebooks.iter())
        .map(|book| (book.lorebook_id, book.name.clone()))
        .collect()
}

#[tokio::test]
async fn create_replays_by_key_and_writes_conflict_on_stale_revisions() {
    let harness = harness(Reply::Text("ok"));
    let created = create(
        &harness,
        "book-1",
        "World",
        vec![entry("Sea", "Salt", None)],
    )
    .await;
    assert_eq!(
        create(
            &harness,
            "book-1",
            "World",
            vec![entry("Sea", "Salt", None)]
        )
        .await,
        created
    );
    let changed = lorebook_create(
        &harness.context,
        dto::LorebookCreateRequest {
            client_operation_id: "book-1".into(),
            metadata: dto::LorebookMetadataInput {
                name: "Other".into(),
                detection: dto::LorebookDetection::RecentMessages,
                icon_asset_id: None,
            },
            entries: Vec::new(),
        },
    )
    .await
    .expect_err("changed request");
    assert_eq!(changed.code, ApiErrorCode::Conflict);
    let page = lorebooks_list(&harness.context, dto::LorebooksListRequest::default())
        .await
        .expect("list");
    assert_eq!(page.items.len(), 1);

    let mutated = lorebook_entries_mutate(
        &harness.context,
        dto::LorebookEntriesMutateRequest {
            client_operation_id: "LorebookEntriesMutateRequest-180".into(),
            lorebook_id: created.lorebook.id.clone(),
            expected_revision: created.lorebook.revision,
            mutations: vec![
                dto::LorebookEntryMutationInput::Add {
                    entry: entry("Hero", "Brave", Some("hero")),
                    index: Some(0),
                },
                dto::LorebookEntryMutationInput::Remove {
                    entry_id: created.entries[0].id.clone(),
                },
            ],
        },
    )
    .await
    .expect("mutate");
    assert_eq!(mutated.lorebook.revision, created.lorebook.revision + 1);
    assert_eq!(mutated.entries.len(), 1);
    assert_eq!(mutated.entries[0].title, "Hero");

    let stale = lorebook_update_metadata(
        &harness.context,
        dto::LorebookUpdateMetadataRequest {
            client_operation_id: "LorebookUpdateMetadataRequest-202".into(),
            lorebook_id: created.lorebook.id.clone(),
            expected_revision: created.lorebook.revision,
            metadata: dto::LorebookMetadataInput {
                name: "Renamed".into(),
                detection: dto::LorebookDetection::LatestUserMessage,
                icon_asset_id: None,
            },
        },
    )
    .await
    .expect_err("stale revision");
    assert_eq!(stale.code, ApiErrorCode::Conflict);
    let failing = lorebook_entries_mutate(
        &harness.context,
        dto::LorebookEntriesMutateRequest {
            client_operation_id: "LorebookEntriesMutateRequest-218".into(),
            lorebook_id: created.lorebook.id.clone(),
            expected_revision: mutated.lorebook.revision,
            mutations: vec![
                dto::LorebookEntryMutationInput::Add {
                    entry: entry("Kept?", "No", None),
                    index: None,
                },
                dto::LorebookEntryMutationInput::Add {
                    entry: dto::LorebookEntryInput {
                        keyword_mode: dto::LorebookKeywordMode::Regex,
                        ..entry("Bad", "Regex", Some("["))
                    },
                    index: None,
                },
            ],
        },
    )
    .await
    .expect_err("invalid regex");
    assert_eq!(failing.code, ApiErrorCode::InvalidInput);
    let current = lorebook_get(
        &harness.context,
        dto::LorebookGetRequest {
            lorebook_id: created.lorebook.id.clone(),
        },
    )
    .await
    .expect("get");
    assert_eq!(current, mutated);

    let archived = lorebook_archive(
        &harness.context,
        dto::LorebookRevisionRequest {
            client_operation_id: "LorebookRevisionRequest-253".into(),
            lorebook_id: created.lorebook.id.clone(),
            expected_revision: current.lorebook.revision,
        },
    )
    .await
    .expect("archive");
    assert_eq!(archived.lorebook.status, dto::LorebookStatus::Archived);
    assert!(
        lorebooks_list(&harness.context, dto::LorebooksListRequest::default())
            .await
            .expect("list")
            .items
            .is_empty()
    );
    let restored = lorebook_restore(
        &harness.context,
        dto::LorebookRevisionRequest {
            client_operation_id: "LorebookRevisionRequest-270".into(),
            lorebook_id: created.lorebook.id.clone(),
            expected_revision: archived.lorebook.revision,
        },
    )
    .await
    .expect("restore");
    assert_eq!(restored.lorebook.status, dto::LorebookStatus::Active);
    let named = lorebooks_list(
        &harness.context,
        dto::LorebooksListRequest {
            query: Some("wor".into()),
            ..dto::LorebooksListRequest::default()
        },
    )
    .await
    .expect("search");
    assert_eq!(named.items.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn hard_delete_cleans_live_references_and_keeps_history_through_backup_and_sync() {
    let harness = harness(Reply::Text("A reply."));
    let deleted = create(
        &harness,
        "deleted",
        "Old harbour",
        vec![entry("Port", "The old harbour.", None)],
    )
    .await;
    let kept = create(
        &harness,
        "kept",
        "Kept",
        vec![entry("Tide", "The late tide.", None)],
    )
    .await;
    bind_character(&harness, harness.character_id, &deleted.lorebook.id);
    let chat = launch(&harness, "lore-chat").await;
    send(
        &harness,
        &chat,
        "lore-send",
        "Hello",
        Arc::new(RecordingStream::default()),
    )
    .await
    .expect("send");
    run_generation(&harness).await;
    let database = harness.context.backend().database();
    assert_eq!(
        turn_lorebooks(database, &chat),
        vec![(
            deleted.lorebook.id.parse().expect("id"),
            "Old harbour".to_owned()
        )]
    );

    let override_chat = launch(&harness, "override-chat").await;
    conversation_settings_update(
        &harness.context,
        dto::ConversationSettingsUpdateRequest {
            conversation_id: override_chat.clone(),
            expected_settings_revision: None,
            patch: dto::ConversationSettingsPatch {
                lorebooks: Some(dto::LorebooksChange::Set {
                    ids: vec![deleted.lorebook.id.clone(), kept.lorebook.id.clone()],
                }),
                ..dto::ConversationSettingsPatch::default()
            },
        },
    )
    .await
    .expect("override");
    let lone_chat = launch(&harness, "lone-chat").await;
    conversation_settings_update(
        &harness.context,
        dto::ConversationSettingsUpdateRequest {
            conversation_id: lone_chat.clone(),
            expected_settings_revision: None,
            patch: dto::ConversationSettingsPatch {
                lorebooks: Some(dto::LorebooksChange::Set {
                    ids: vec![deleted.lorebook.id.clone()],
                }),
                ..dto::ConversationSettingsPatch::default()
            },
        },
    )
    .await
    .expect("lone override");
    let ada = crate::launch::tests::seed_named_character(database, "Ada");
    let bea = crate::launch::tests::seed_named_character(database, "Bea");
    let group = crate::launch::tests::seed_group(
        database,
        vec![
            crate::launch::tests::member(ada, 0),
            crate::launch::tests::member(bea, 1),
        ],
        None,
        |_| {},
    );
    database
        .bind_group_lorebook(
            group,
            lettuce_characters::GroupRepository::get(database, group)
                .expect("group")
                .expect("exists")
                .group
                .revision,
            LorebookBindingCreate {
                lorebook_id: deleted.lorebook.id.parse().expect("id"),
                target: BindingInsertionTarget::Append,
            },
            TimestampMillis::new(3),
        )
        .expect("group binding");
    let override_revision = ConversationReader::get(
        database,
        override_chat.parse::<ConversationId>().expect("id"),
    )
    .expect("chat")
    .conversation
    .revision;

    let removed = lorebook_delete(
        &harness.context,
        dto::LorebookRevisionRequest {
            client_operation_id: "LorebookRevisionRequest-375".into(),
            lorebook_id: deleted.lorebook.id.clone(),
            expected_revision: deleted.lorebook.revision,
        },
    )
    .await
    .expect("delete");
    let events = harness.events.events();
    for id in &removed.character_ids {
        assert!(events.contains(&dto::ApiEvent::CharacterChanged {
            character_id: id.clone()
        }));
    }
    for id in &removed.persona_ids {
        assert!(events.contains(&dto::ApiEvent::PersonaChanged {
            persona_id: id.clone()
        }));
    }
    for id in &removed.group_ids {
        assert!(events.contains(&dto::ApiEvent::GroupChanged {
            group_id: id.clone()
        }));
    }
    for id in &removed.conversation_ids {
        assert!(events.contains(&dto::ApiEvent::ConversationChanged {
            conversation_id: id.clone()
        }));
    }
    assert!(events.contains(&dto::ApiEvent::LorebooksChanged));
    let open = conversation_open(
        &harness.context,
        dto::ConversationOpenRequest {
            conversation_id: chat.clone(),
        },
    )
    .await
    .expect("history chat");
    let reply = open
        .messages
        .items
        .iter()
        .find(|message| message.role == dto::MessageRole::Assistant)
        .expect("reply");
    let history = message_prompt_snapshot(
        &harness.context,
        dto::MessagePromptSnapshotRequest {
            message_id: reply.id.clone(),
        },
    )
    .await
    .expect("source history");
    assert_eq!(
        history.lorebooks,
        vec![dto::HistoricalSourceView {
            id: deleted.lorebook.id.clone(),
            name: "Old harbour".into(),
            deleted: true
        }]
    );
    assert_eq!(
        removed.character_ids,
        vec![harness.character_id.to_string()]
    );
    assert_eq!(removed.group_ids, vec![group.to_string()]);
    let mut conversations = vec![override_chat.clone(), lone_chat.clone()];
    conversations.sort();
    assert_eq!(removed.conversation_ids, conversations);
    assert!(
        database
            .list_character_bindings(harness.character_id)
            .expect("bindings")
            .is_empty()
    );
    assert!(
        database
            .list_group_bindings(group)
            .expect("bindings")
            .is_empty()
    );
    let settings = |chat: &str| {
        ConversationReader::get(database, chat.parse::<ConversationId>().expect("id"))
            .expect("chat")
            .conversation
    };
    let overridden = settings(&override_chat);
    assert!(overridden.revision > override_revision);
    let own = overridden.current_settings.expect("settings");
    assert_eq!(
        own.lorebooks
            .expect("override")
            .iter()
            .map(|book| book.source_id.to_string())
            .collect::<Vec<_>>(),
        vec![kept.lorebook.id.clone()]
    );
    assert_eq!(
        settings(&lone_chat)
            .current_settings
            .expect("settings")
            .lorebooks_provenance,
        lettuce_conversations::SettingProvenance::Disabled
    );
    let missing = lorebook_get(
        &harness.context,
        dto::LorebookGetRequest {
            lorebook_id: deleted.lorebook.id.clone(),
        },
    )
    .await
    .expect_err("deleted");
    assert_eq!(missing.code, ApiErrorCode::NotFound);
    let history = vec![(
        deleted.lorebook.id.parse::<LorebookId>().expect("id"),
        "Old harbour".to_owned(),
    )];
    assert_eq!(turn_lorebooks(database, &chat), history);

    let restored = backup_round_trip(database);
    assert_eq!(turn_lorebooks(&restored, &chat), history);
    assert!(
        LorebookRepository::get(&restored, deleted.lorebook.id.parse().expect("id"))
            .expect("read")
            .is_none()
    );

    let peer = lettuce_database::Database::open_in_memory().expect("peer");
    crate::sync::sync_exchange::tests::exchange(
        database,
        &peer,
        700,
        TimestampMillis::now().expect("clock"),
    )
    .await;
    assert_eq!(turn_lorebooks(&peer, &chat), history);
}

fn turn_entries(database: &lettuce_database::Database, conversation: &str) -> Vec<String> {
    let id = conversation.parse::<ConversationId>().expect("id");
    let graph = database.read_provider_backup_graph().expect("graph");
    let runtime = graph
        .conversation_runtime
        .conversations
        .iter()
        .find(|runtime| runtime.conversation_id == id)
        .expect("runtime");
    runtime
        .turns
        .last()
        .expect("turn")
        .turn
        .lorebooks
        .iter()
        .flat_map(|book| book.activated_entry_ids.iter().map(ToString::to_string))
        .collect()
}

async fn preview(
    harness: &Harness,
    conversation: &str,
    composer: &str,
    speaker: Option<CharacterId>,
) -> dto::LorebookTriggerPreview {
    lorebook_trigger_preview(
        &harness.context,
        dto::LorebookTriggerPreviewRequest::Conversation {
            conversation_id: conversation.into(),
            composer_text: Some(composer.into()),
            speaker_character_id: speaker.map(|id| id.to_string()),
            lorebook_id: None,
        },
    )
    .await
    .expect("preview")
}

fn preview_ids(preview: &dto::LorebookTriggerPreview) -> Vec<String> {
    preview
        .entries
        .iter()
        .map(|entry| entry.entry_id.clone())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn persona_only_lorebooks_reach_direct_starter_and_group_turns_live() {
    use lettuce_characters::{PersonaRepository, Selection, StarterRepository};

    for kind in ["direct", "explicit-starter", "disabled-starter", "group"] {
        let harness = harness(Reply::Text("A reply."));
        let database = harness.context.backend().database();
        let persona = crate::launch::tests::seed_persona(database, "Traveller");
        let default = PersonaRepository::get_default_snapshot(database).expect("default persona");
        PersonaRepository::set_default(
            database,
            persona,
            default.state.revision,
            TimestampMillis::new(2),
        )
        .expect("select persona");
        let (chat, speaker) = if kind == "group" {
            let cast = crate::api::conversations::turns_tests::group_cast(&harness, kind).await;
            conversation_settings_update(
                &harness.context,
                dto::ConversationSettingsUpdateRequest {
                    conversation_id: cast.chat.clone(),
                    expected_settings_revision: None,
                    patch: dto::ConversationSettingsPatch {
                        disable_character_lorebooks: Some(dto::FlagChange::Set { value: true }),
                        ..dto::ConversationSettingsPatch::default()
                    },
                },
            )
            .await
            .expect("disable character books only");
            (cast.chat, Some(cast.ada_character))
        } else if kind == "direct" {
            (launch(&harness, kind).await, None)
        } else {
            let mut starter =
                crate::launch::tests::starter_with(harness.character_id, 0, "Greeting", Vec::new());
            starter.lorebooks = if kind == "disabled-starter" {
                Selection::Disabled
            } else {
                Selection::Explicit(Vec::new())
            };
            let starter_id = starter.id;
            let character = CharacterRepository::get(database, harness.character_id)
                .expect("character")
                .expect("exists");
            StarterRepository::add_starter(
                database,
                harness.character_id,
                character.character.revision,
                starter,
                TimestampMillis::new(3),
            )
            .expect("starter");
            let chat = conversation_launch_direct(
                &harness.context,
                dto::LaunchDirectRequest {
                    character_id: harness.character_id.to_string(),
                    title: None,
                    scene_id: None,
                    starter_id: Some(starter_id.to_string()),
                    client_operation_id: kind.into(),
                },
            )
            .await
            .expect("launch")
            .conversation_id;
            (chat, None)
        };
        let book = create(
            &harness,
            "persona-only",
            "Persona lore",
            vec![entry("Dragon", "Dragons fly.", Some("dragon"))],
        )
        .await;
        persona_lorebooks_bind(
            &harness.context,
            dto::PersonaLorebookBindRequest {
                persona_id: persona.to_string(),
                lorebook_id: book.lorebook.id.clone(),
                expected_revision: 1,
                target_ordinal: None,
                client_operation_id: "bind-persona-only".into(),
            },
        )
        .await
        .expect("bind after launching the chat");
        let settings = conversation_settings_get(
            &harness.context,
            dto::ConversationSettingsGetRequest {
                conversation_id: chat.clone(),
            },
        )
        .await
        .expect("settings");
        assert_eq!(
            settings.lorebooks.ids,
            vec![book.lorebook.id.clone()],
            "{kind}"
        );
        let shown = preview(&harness, &chat, "A dragon appears", speaker).await;
        assert_eq!(
            shown.active_lorebook_ids,
            vec![book.lorebook.id.clone()],
            "{kind}"
        );
        assert_eq!(shown.entries.len(), 1, "{kind}");
        assert_eq!(
            shown.entries[0].source,
            dto::LorebookSourceTier::Persona {
                persona_id: persona.to_string()
            },
            "{kind}",
        );
        send(
            &harness,
            &chat,
            "persona-only-send",
            "A dragon appears",
            Arc::new(RecordingStream::default()),
        )
        .await
        .expect("send");
        run_generation(&harness).await;
        assert_eq!(turn_entries(database, &chat), preview_ids(&shown), "{kind}");
        {
            let requests = harness.provider.requests.lock().expect("requests");
            let request = requests.last().expect("generation request");
            assert!(
                request
                    .context
                    .messages
                    .iter()
                    .flat_map(|message| &message.parts)
                    .any(|part| {
                        matches!(part, lettuce_conversations::ProviderContextPart::Text { text }
                    if text.contains("Dragons fly."))
                    }),
                "{kind}: persona lore must reach the provider"
            );
        }

        let current = conversation_settings_get(
            &harness.context,
            dto::ConversationSettingsGetRequest {
                conversation_id: chat.clone(),
            },
        )
        .await
        .expect("settings before override");
        let changed = conversation_settings_update(
            &harness.context,
            dto::ConversationSettingsUpdateRequest {
                conversation_id: chat.clone(),
                expected_settings_revision: current.settings_revision,
                patch: dto::ConversationSettingsPatch {
                    lorebooks: Some(dto::LorebooksChange::Set { ids: Vec::new() }),
                    ..dto::ConversationSettingsPatch::default()
                },
            },
        )
        .await
        .expect("explicit chat selection");
        assert!(changed.lorebooks.ids.is_empty(), "{kind}");
        let cleared = preview(&harness, &chat, "A dragon appears", speaker).await;
        assert!(cleared.entries.is_empty(), "{kind}");
        let reset = conversation_settings_update(
            &harness.context,
            dto::ConversationSettingsUpdateRequest {
                conversation_id: chat.clone(),
                expected_settings_revision: changed.settings_revision,
                patch: dto::ConversationSettingsPatch {
                    lorebooks: Some(dto::LorebooksChange::Reset),
                    ..dto::ConversationSettingsPatch::default()
                },
            },
        )
        .await
        .expect("restore inherited books");
        assert_eq!(
            reset.lorebooks.ids,
            vec![book.lorebook.id.clone()],
            "{kind}"
        );
        let restored = preview(&harness, &chat, "A dragon appears", speaker).await;
        assert_eq!(preview_ids(&restored), preview_ids(&shown), "{kind}");
        bind_character(
            &harness,
            speaker.unwrap_or(harness.character_id),
            &book.lorebook.id,
        );
        let overlapping = preview(&harness, &chat, "A dragon appears", speaker).await;
        assert_eq!(preview_ids(&overlapping), preview_ids(&shown), "{kind}");
        let settings = conversation_settings_get(
            &harness.context,
            dto::ConversationSettingsGetRequest {
                conversation_id: chat,
            },
        )
        .await
        .expect("settings with overlapping bindings");
        assert_eq!(settings.lorebooks.ids, vec![book.lorebook.id], "{kind}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn trigger_preview_matches_what_the_next_turn_injects() {
    let harness = harness(Reply::Text("A reply."));
    let database = harness.context.backend().database();
    let character_book = create(
        &harness,
        "c",
        "Character lore",
        vec![entry("Sea", "Salt sea.", None)],
    )
    .await;
    let persona_book = create(
        &harness,
        "p",
        "Persona lore",
        vec![
            entry("Dragon", "Dragons fly.", Some("dragon")),
            entry("Elf", "Elves sing.", Some("elf")),
        ],
    )
    .await;
    let own_book = create(
        &harness,
        "o",
        "Own lore",
        vec![dto::LorebookEntryInput {
            keyword_mode: dto::LorebookKeywordMode::Regex,
            ..entry("Moon", "Moon rises.", Some(r"\S+oon"))
        }],
    )
    .await;
    bind_character(&harness, harness.character_id, &character_book.lorebook.id);
    let persona = crate::launch::tests::seed_persona(database, "Traveller");
    database
        .bind_persona_lorebook(
            persona,
            lettuce_characters::PersonaRepository::get(database, persona)
                .expect("persona")
                .expect("exists")
                .revision,
            LorebookBindingCreate {
                lorebook_id: persona_book.lorebook.id.parse().expect("id"),
                target: BindingInsertionTarget::Append,
            },
            TimestampMillis::new(3),
        )
        .expect("persona binding");
    let chat = launch(&harness, "direct").await;
    conversation_settings_update(
        &harness.context,
        dto::ConversationSettingsUpdateRequest {
            conversation_id: chat.clone(),
            expected_settings_revision: None,
            patch: dto::ConversationSettingsPatch {
                persona: Some(dto::ChoiceChange::Set {
                    id: persona.to_string(),
                }),
                ..dto::ConversationSettingsPatch::default()
            },
        },
    )
    .await
    .expect("persona");
    let shown = preview(&harness, &chat, "A dragon appears", None).await;
    assert_eq!(
        shown
            .entries
            .iter()
            .map(|entry| (entry.title.as_str(), entry.source.clone()))
            .collect::<Vec<_>>(),
        vec![
            (
                "Sea",
                dto::LorebookSourceTier::Character {
                    character_id: harness.character_id.to_string()
                }
            ),
            (
                "Dragon",
                dto::LorebookSourceTier::Persona {
                    persona_id: persona.to_string()
                }
            ),
        ]
    );
    assert_eq!(shown.entries[1].matched_keywords, vec!["dragon".to_owned()]);
    assert!(!shown.entries[0].matched_in_composer);
    assert!(shown.entries[0].matched_message_ids.is_empty());
    assert!(shown.entries[1].matched_in_composer);
    assert_eq!(
        shown.active_lorebook_ids,
        vec![
            character_book.lorebook.id.clone(),
            persona_book.lorebook.id.clone()
        ]
    );
    assert!(shown.entries.iter().all(|entry| entry.token_count > 0));
    send(
        &harness,
        &chat,
        "direct-send",
        "A dragon appears",
        Arc::new(RecordingStream::default()),
    )
    .await
    .expect("send");
    run_generation(&harness).await;
    assert_eq!(turn_entries(database, &chat), preview_ids(&shown));

    let own_chat = launch(&harness, "own").await;
    conversation_settings_update(
        &harness.context,
        dto::ConversationSettingsUpdateRequest {
            conversation_id: own_chat.clone(),
            expected_settings_revision: None,
            patch: dto::ConversationSettingsPatch {
                lorebooks: Some(dto::LorebooksChange::Set {
                    ids: vec![own_book.lorebook.id.clone()],
                }),
                ..dto::ConversationSettingsPatch::default()
            },
        },
    )
    .await
    .expect("own books");
    let own = preview(&harness, &own_chat, "THE MOON", None).await;
    assert_eq!(own.entries.len(), 1);
    assert_eq!(own.entries[0].source, dto::LorebookSourceTier::Conversation);
    send(
        &harness,
        &own_chat,
        "own-send",
        "THE MOON",
        Arc::new(RecordingStream::default()),
    )
    .await
    .expect("send");
    run_generation(&harness).await;
    assert_eq!(turn_entries(database, &own_chat), preview_ids(&own));

    let editor = lorebook_trigger_preview(
        &harness.context,
        dto::LorebookTriggerPreviewRequest::Editor {
            lorebook_id: persona_book.lorebook.id.clone(),
            text: "an elf and a dragon".into(),
            character_id: None,
        },
    )
    .await
    .expect("editor");
    assert!(editor.scanned_message_ids.is_empty());
    assert_eq!(editor.active_lorebook_ids, vec![persona_book.lorebook.id]);
    assert!(
        editor
            .entries
            .iter()
            .all(|entry| entry.matched_in_composer && entry.matched_message_ids.is_empty())
    );
    assert_eq!(
        editor
            .entries
            .iter()
            .map(|entry| (entry.title.as_str(), entry.source.clone()))
            .collect::<Vec<_>>(),
        vec![
            ("Dragon", dto::LorebookSourceTier::Editor),
            ("Elf", dto::LorebookSourceTier::Editor)
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn group_trigger_preview_uses_the_speakers_books_unless_disabled() {
    let harness = harness(Reply::Text("A reply."));
    let database = harness.context.backend().database();
    let cast = crate::api::conversations::turns_tests::group_cast(&harness, "group").await;
    let group_book = create(
        &harness,
        "g",
        "Group lore",
        vec![entry("Hall", "The hall.", None)],
    )
    .await;
    let ada_book = create(
        &harness,
        "a",
        "Ada lore",
        vec![entry("Ada", "Ada's secret.", None)],
    )
    .await;
    database
        .bind_group_lorebook(
            cast.group_id,
            lettuce_characters::GroupRepository::get(database, cast.group_id)
                .expect("group")
                .expect("exists")
                .group
                .revision,
            LorebookBindingCreate {
                lorebook_id: group_book.lorebook.id.parse().expect("id"),
                target: BindingInsertionTarget::Append,
            },
            TimestampMillis::new(3),
        )
        .expect("group binding");
    bind_character(&harness, cast.ada_character, &ada_book.lorebook.id);
    let shown = preview(&harness, &cast.chat, "Hello all", Some(cast.ada_character)).await;
    assert_eq!(
        shown
            .entries
            .iter()
            .map(|entry| entry.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Hall", "Ada"]
    );
    send(
        &harness,
        &cast.chat,
        "group-send",
        "Hello all",
        Arc::new(RecordingStream::default()),
    )
    .await
    .expect("send");
    run_generation(&harness).await;
    assert_eq!(turn_entries(database, &cast.chat), preview_ids(&shown));

    conversation_settings_update(
        &harness.context,
        dto::ConversationSettingsUpdateRequest {
            conversation_id: cast.chat.clone(),
            expected_settings_revision: None,
            patch: dto::ConversationSettingsPatch {
                disable_character_lorebooks: Some(dto::FlagChange::Set { value: true }),
                ..dto::ConversationSettingsPatch::default()
            },
        },
    )
    .await
    .expect("disable character lorebooks");
    let disabled = preview(
        &harness,
        &cast.chat,
        "Hello again",
        Some(cast.ada_character),
    )
    .await;
    assert_eq!(
        disabled
            .entries
            .iter()
            .map(|entry| entry.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Hall"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn hard_delete_removes_the_id_from_an_explicit_launch_selection() {
    let harness = harness(Reply::Text("A reply."));
    let database = harness.context.backend().database();
    let deleted = create(
        &harness,
        "launch-deleted",
        "Old harbour",
        vec![entry("Port", "The old harbour.", None)],
    )
    .await;
    let kept = create(
        &harness,
        "launch-kept",
        "Kept",
        vec![entry("Tide", "The late tide.", None)],
    )
    .await;
    let starter = crate::launch::tests::starter_with(
        harness.character_id,
        0,
        "Harbour",
        vec![crate::launch::tests::message(
            lettuce_characters::StarterRole::Assistant,
            "Welcome.",
        )],
    );
    let starter_id = starter.id;
    let details = CharacterRepository::get(database, harness.character_id)
        .expect("character")
        .expect("exists");
    lettuce_characters::StarterRepository::add_starter(
        database,
        harness.character_id,
        details.character.revision,
        starter,
        TimestampMillis::new(2),
    )
    .expect("starter");
    let details = CharacterRepository::get(database, harness.character_id)
        .expect("character")
        .expect("exists");
    lettuce_characters::StarterRepository::update_starter(
        database,
        harness.character_id,
        details.character.revision,
        starter_id,
        lettuce_characters::ConversationStarterDraftUpdate {
            name: "Harbour".into(),
            scene_id: None,
            prompt_id: None,
            lorebooks: lettuce_characters::Selection::Explicit(vec![
                deleted.lorebook.id.parse().expect("id"),
                kept.lorebook.id.parse().expect("id"),
            ]),
        },
        TimestampMillis::new(3),
    )
    .expect("starter lorebooks");
    let chat = conversation_launch_direct(
        &harness.context,
        dto::LaunchDirectRequest {
            character_id: harness.character_id.to_string(),
            title: None,
            scene_id: None,
            starter_id: Some(starter_id.to_string()),
            client_operation_id: "explicit-launch".into(),
        },
    )
    .await
    .expect("launch")
    .conversation_id;
    let chat_id = chat.parse::<ConversationId>().expect("id");
    let launch_books =
        |database: &lettuce_database::Database| match ConversationReader::get(database, chat_id)
            .expect("chat")
            .conversation
            .kind
        {
            lettuce_conversations::ConversationKind::Direct(details) => details.lorebooks,
            _ => panic!("direct"),
        };
    assert!(matches!(
        launch_books(database),
        lettuce_conversations::SnapshotSelection::Explicit(books) if books.len() == 2
    ));
    let revision = ConversationReader::get(database, chat_id)
        .expect("chat")
        .conversation
        .revision;
    let removed = lorebook_delete(
        &harness.context,
        dto::LorebookRevisionRequest {
            client_operation_id: "explicit-delete".into(),
            lorebook_id: deleted.lorebook.id.clone(),
            expected_revision: deleted.lorebook.revision,
        },
    )
    .await
    .expect("delete");
    assert_eq!(removed.conversation_ids, vec![chat.clone()]);
    assert!(
        harness
            .events
            .events()
            .contains(&dto::ApiEvent::ConversationChanged {
                conversation_id: chat.clone()
            })
    );
    let lettuce_conversations::SnapshotSelection::Explicit(books) = launch_books(database) else {
        panic!("still explicit");
    };
    assert_eq!(
        books
            .iter()
            .map(|book| book.source_id.to_string())
            .collect::<Vec<_>>(),
        vec![kept.lorebook.id.clone()]
    );
    assert!(
        ConversationReader::get(database, chat_id)
            .expect("chat")
            .conversation
            .revision
            > revision
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn trigger_preview_attributes_only_the_runtime_scan_window() {
    let harness = harness(Reply::Text("A dragon reply."));
    let database = harness.context.backend().database();
    let mut stored = lettuce_settings::GlobalSettingsStore::load(database).expect("settings");
    stored.settings.lorebook_scan_depth = 2;
    lettuce_settings::GlobalSettingsStore::save(
        database,
        stored.settings,
        stored.default_model_profile_id,
        stored.revision,
    )
    .expect("settings saved");
    let book = create(
        &harness,
        "window",
        "Window",
        vec![
            entry("Dragon", "Dragons fly.", Some("dragon")),
            entry("Always", "Always included.", None),
            entry("Outside", "Outside window.", Some("outside")),
        ],
    )
    .await;
    bind_character(&harness, harness.character_id, &book.lorebook.id);
    let chat = launch(&harness, "window-chat").await;
    for (key, text) in [("old", "outside dragon"), ("new", "the dragon arrives")] {
        send(
            &harness,
            &chat,
            key,
            text,
            Arc::new(RecordingStream::default()),
        )
        .await
        .expect("send");
        run_generation(&harness).await;
    }
    let timeline = conversation_messages(
        &harness.context,
        dto::ConversationMessagesRequest {
            conversation_id: chat.clone(),
            before_cursor: None,
            after_cursor: None,
            limit: Some(100),
        },
    )
    .await
    .expect("messages");
    let expected = timeline
        .items
        .iter()
        .rev()
        .take(2)
        .map(|message| message.id.clone())
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>();
    let shown = lorebook_trigger_preview(
        &harness.context,
        dto::LorebookTriggerPreviewRequest::Conversation {
            conversation_id: chat.clone(),
            composer_text: None,
            speaker_character_id: None,
            lorebook_id: None,
        },
    )
    .await
    .expect("preview");
    assert_eq!(shown.scanned_message_ids, expected);
    assert_eq!(shown.entries[0].matched_message_ids, expected);
    assert!(shown.entries[1].matched_message_ids.is_empty());
    assert!(!shown.entries.iter().any(|entry| entry.title == "Outside"));
    assert!(shown.entries.iter().all(|entry| !entry.matched_in_composer));
    let composer = preview(&harness, &chat, "dragon composer", None).await;
    assert_eq!(composer.scanned_message_ids, vec![expected[1].clone()]);
    assert_eq!(
        composer.entries[0].matched_message_ids,
        composer.scanned_message_ids
    );
    assert!(composer.entries[0].matched_in_composer);
    assert!(composer.entries[1].matched_message_ids.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn trigger_preview_attributes_each_books_actual_detection_source() {
    let harness = harness(Reply::Text("A dragon reply."));
    let database = harness.context.backend().database();
    let mut stored = lettuce_settings::GlobalSettingsStore::load(database).expect("settings");
    stored.settings.lorebook_scan_depth = 1;
    lettuce_settings::GlobalSettingsStore::save(
        database,
        stored.settings,
        stored.default_model_profile_id,
        stored.revision,
    )
    .expect("settings saved");
    let latest = lorebook_create(
        &harness.context,
        dto::LorebookCreateRequest {
            client_operation_id: "latest-user-book".into(),
            metadata: dto::LorebookMetadataInput {
                name: "Latest user".into(),
                detection: dto::LorebookDetection::LatestUserMessage,
                icon_asset_id: None,
            },
            entries: vec![entry("User dragon", "User lore.", Some("dragon"))],
        },
    )
    .await
    .expect("latest user lorebook");
    bind_character(&harness, harness.character_id, &latest.lorebook.id);
    let chat = launch(&harness, "policy-chat").await;
    send(
        &harness,
        &chat,
        "user-dragon",
        "A dragon arrives",
        Arc::new(RecordingStream::default()),
    )
    .await
    .expect("send");
    run_generation(&harness).await;
    let timeline = conversation_messages(
        &harness.context,
        dto::ConversationMessagesRequest {
            conversation_id: chat.clone(),
            before_cursor: None,
            after_cursor: None,
            limit: Some(100),
        },
    )
    .await
    .expect("messages");
    let user_id = timeline
        .items
        .iter()
        .rev()
        .find(|message| message.role == dto::MessageRole::User)
        .expect("user")
        .id
        .clone();
    let assistant_id = timeline
        .items
        .iter()
        .rev()
        .find(|message| message.role == dto::MessageRole::Assistant)
        .expect("assistant")
        .id
        .clone();
    let latest_only = lorebook_trigger_preview(
        &harness.context,
        dto::LorebookTriggerPreviewRequest::Conversation {
            conversation_id: chat.clone(),
            composer_text: None,
            speaker_character_id: None,
            lorebook_id: None,
        },
    )
    .await
    .expect("latest user preview");
    assert_eq!(latest_only.entries.len(), 1);
    assert_eq!(latest_only.scanned_message_ids, vec![user_id.clone()]);
    assert_eq!(
        latest_only.entries[0].matched_message_ids,
        vec![user_id.clone()]
    );
    assert!(!latest_only.entries[0].matched_in_composer);
    let recent = create(
        &harness,
        "recent-policy-book",
        "Recent",
        vec![entry("Recent dragon", "Recent lore.", Some("dragon"))],
    )
    .await;
    bind_character(&harness, harness.character_id, &recent.lorebook.id);
    let mixed = lorebook_trigger_preview(
        &harness.context,
        dto::LorebookTriggerPreviewRequest::Conversation {
            conversation_id: chat.clone(),
            composer_text: None,
            speaker_character_id: None,
            lorebook_id: None,
        },
    )
    .await
    .expect("mixed policy preview");
    assert_eq!(
        mixed.scanned_message_ids,
        vec![user_id.clone(), assistant_id.clone()]
    );
    assert_eq!(
        mixed
            .entries
            .iter()
            .find(|entry| entry.lorebook_id == latest.lorebook.id)
            .expect("latest entry")
            .matched_message_ids,
        vec![user_id]
    );
    assert_eq!(
        mixed
            .entries
            .iter()
            .find(|entry| entry.lorebook_id == recent.lorebook.id)
            .expect("recent entry")
            .matched_message_ids,
        vec![assistant_id]
    );
    let composer = preview(&harness, &chat, "dragon composer", None).await;
    assert_eq!(composer.entries.len(), 2);
    assert!(composer.scanned_message_ids.is_empty());
    assert!(
        composer
            .entries
            .iter()
            .all(|entry| entry.matched_in_composer && entry.matched_message_ids.is_empty())
    );
    let unrelated = preview(&harness, &chat, "unrelated", None).await;
    assert!(unrelated.entries.is_empty());
    assert!(unrelated.scanned_message_ids.is_empty());
    assert_eq!(unrelated.active_lorebook_ids.len(), 2);
    let editor = lorebook_trigger_preview(
        &harness.context,
        dto::LorebookTriggerPreviewRequest::Editor {
            lorebook_id: latest.lorebook.id,
            text: "dragon".into(),
            character_id: None,
        },
    )
    .await
    .expect("latest user editor preview");
    assert_eq!(editor.entries.len(), 1);
    assert!(editor.scanned_message_ids.is_empty());
    assert!(editor.entries[0].matched_message_ids.is_empty());
    assert!(editor.entries[0].matched_in_composer);
}

#[tokio::test(flavor = "multi_thread")]
async fn editor_trigger_preview_applies_secondary_keywords_and_reports_them() {
    let harness = harness(Reply::Text("A reply."));
    let book = create(
        &harness,
        "secondary",
        "Secondary lore",
        vec![
            dto::LorebookEntryInput {
                secondary_keywords: vec!["storm".into(), "sea".into()],
                secondary_logic: dto::LorebookSecondaryLogic::AndAll,
                ..entry("Ship", "A ship.", Some("ship"))
            },
            dto::LorebookEntryInput {
                secondary_keywords: vec!["storm".into()],
                secondary_logic: dto::LorebookSecondaryLogic::NotAny,
                ..entry("Calm", "Calm waters.", Some("ship"))
            },
        ],
    )
    .await;
    assert_eq!(book.entries[0].secondary_keywords, ["storm", "sea"]);
    assert_eq!(
        book.entries[0].secondary_logic,
        dto::LorebookSecondaryLogic::AndAll
    );
    let editor = |text: &str| {
        lorebook_trigger_preview(
            &harness.context,
            dto::LorebookTriggerPreviewRequest::Editor {
                lorebook_id: book.lorebook.id.clone(),
                text: text.into(),
                character_id: None,
            },
        )
    };
    let stormy = editor("a ship in a storm on the sea")
        .await
        .expect("preview");
    assert_eq!(stormy.entries.len(), 1);
    assert_eq!(stormy.entries[0].title, "Ship");
    assert_eq!(stormy.entries[0].matched_keywords, ["ship"]);
    assert_eq!(
        stormy.entries[0].matched_secondary_keywords,
        ["storm", "sea"]
    );
    assert!(stormy.entries[0].matched_in_composer);
    let calm = editor("a ship in the harbour").await.expect("preview");
    assert_eq!(calm.entries.len(), 1);
    assert_eq!(calm.entries[0].title, "Calm");
    assert!(calm.entries[0].matched_secondary_keywords.is_empty());
}

#[tokio::test]
async fn duplicate_copies_entries_with_fresh_ids_and_leaves_bindings_behind() {
    let harness = harness(Reply::Text("unused"));
    let source = create(
        &harness,
        "src",
        "Guide",
        vec![
            entry("Alpha", "A body", Some("alpha")),
            entry("Beta", "B body", None),
        ],
    )
    .await;
    let source_id = source.lorebook.id.clone();
    let persona =
        crate::launch::tests::seed_persona(harness.context.backend().database(), "Persona")
            .to_string();
    persona_lorebooks_bind(
        &harness.context,
        dto::PersonaLorebookBindRequest {
            persona_id: persona.clone(),
            lorebook_id: source_id.clone(),
            expected_revision: 1,
            target_ordinal: None,
            client_operation_id: "bind".into(),
        },
    )
    .await
    .expect("bind");

    let copy = lorebook_duplicate(
        &harness.context,
        dto::LorebookDuplicateRequest {
            client_operation_id: "dup".into(),
            lorebook_id: source_id.clone(),
        },
    )
    .await
    .expect("duplicate");

    assert_ne!(copy.lorebook.id, source_id);
    assert_eq!(copy.lorebook.name, "Guide (Copy)");
    assert_eq!(copy.lorebook.revision, 1);
    assert_eq!(copy.lorebook.detection, source.lorebook.detection);
    assert_eq!(
        copy.entries
            .iter()
            .map(|entry| entry.title.clone())
            .collect::<Vec<_>>(),
        vec!["Alpha", "Beta"],
    );
    assert_eq!(copy.entries[0].content, "A body");
    assert_eq!(copy.entries[0].keywords, vec!["alpha".to_string()]);
    assert!(copy.entries[1].always_active);
    for (original, duplicated) in source.entries.iter().zip(&copy.entries) {
        assert_ne!(original.id, duplicated.id);
        assert_eq!(duplicated.revision, 1);
    }

    // The copy is unbound: the persona still points only at the source.
    let bindings = persona_lorebooks_list(
        &harness.context,
        dto::PersonaLorebooksListRequest {
            persona_id: persona.clone(),
        },
    )
    .await
    .expect("list bindings");
    assert_eq!(
        bindings
            .iter()
            .map(|binding| binding.lorebook_id.clone())
            .collect::<Vec<_>>(),
        vec![source_id.clone()],
    );

    // The operation key replays the first copy, but conflicts for another book.
    assert_eq!(
        lorebook_duplicate(
            &harness.context,
            dto::LorebookDuplicateRequest {
                client_operation_id: "dup".into(),
                lorebook_id: source_id.clone(),
            },
        )
        .await
        .expect("replay"),
        copy,
    );
    let other = create(&harness, "other", "Other", Vec::new())
        .await
        .lorebook
        .id;
    assert_eq!(
        lorebook_duplicate(
            &harness.context,
            dto::LorebookDuplicateRequest {
                client_operation_id: "dup".into(),
                lorebook_id: other,
            },
        )
        .await
        .expect_err("changed digest")
        .code,
        ApiErrorCode::Conflict,
    );
    assert_eq!(
        lorebook_duplicate(
            &harness.context,
            dto::LorebookDuplicateRequest {
                client_operation_id: "missing".into(),
                lorebook_id: LorebookId::new().to_string(),
            },
        )
        .await
        .expect_err("missing source")
        .code,
        ApiErrorCode::NotFound,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn editor_preview_with_a_character_also_reads_their_books() {
    let harness = harness(Reply::Text("A reply."));
    let tested = create(
        &harness,
        "tested",
        "Tested",
        vec![entry("Gate", "The northern gate.", Some("gate"))],
    )
    .await;
    let theirs = create(
        &harness,
        "theirs",
        "Theirs",
        vec![entry("Harbour", "The old harbour.", Some("harbour"))],
    )
    .await;
    bind_character(&harness, harness.character_id, &theirs.lorebook.id);
    bind_character(&harness, harness.character_id, &tested.lorebook.id);
    let shown = lorebook_trigger_preview(
        &harness.context,
        dto::LorebookTriggerPreviewRequest::Editor {
            lorebook_id: tested.lorebook.id.clone(),
            text: "past the gate to the harbour".into(),
            character_id: Some(harness.character_id.to_string()),
        },
    )
    .await
    .expect("preview");
    assert_eq!(
        shown.active_lorebook_ids,
        vec![tested.lorebook.id.clone(), theirs.lorebook.id.clone()]
    );
    assert_eq!(
        shown
            .entries
            .iter()
            .map(|entry| (entry.title.as_str(), entry.source.clone()))
            .collect::<Vec<_>>(),
        vec![
            ("Gate", dto::LorebookSourceTier::Editor),
            (
                "Harbour",
                dto::LorebookSourceTier::Character {
                    character_id: harness.character_id.to_string()
                }
            ),
        ]
    );
    assert!(shown.entries.iter().all(|entry| entry.matched_in_composer));
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_preview_also_reads_the_tested_book_the_chat_does_not_use() {
    let harness = harness(Reply::Text("A reply."));
    let tested = create(
        &harness,
        "tested-chat",
        "Tested",
        vec![entry("Gate", "The northern gate.", Some("gate"))],
    )
    .await;
    let chat = launch(&harness, "unused-chat").await;
    let request = |lorebook_id: Option<String>| dto::LorebookTriggerPreviewRequest::Conversation {
        conversation_id: chat.clone(),
        composer_text: Some("to the gate".into()),
        speaker_character_id: None,
        lorebook_id,
    };
    let without = lorebook_trigger_preview(&harness.context, request(None))
        .await
        .expect("preview without");
    assert!(without.entries.is_empty());
    let with =
        lorebook_trigger_preview(&harness.context, request(Some(tested.lorebook.id.clone())))
            .await
            .expect("preview with");
    assert_eq!(with.active_lorebook_ids, vec![tested.lorebook.id.clone()]);
    assert_eq!(with.entries.len(), 1);
    assert_eq!(with.entries[0].title, "Gate");
    assert!(with.entries[0].matched_in_composer);
}
