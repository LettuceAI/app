use std::sync::Arc;

use lettuce_conversations::ConversationReader;
use lettuce_database::Database;
use lettuce_platform::{DirectorySnapshot, FilesystemAuthority};
use lettuce_transfer::ProviderBackupSource;
use lettuce_transfer::{LegacyBackupDocument, LegacyBackupDocumentKind, LegacyBackupInventory};
use lettuce_types::{ContentHash, OperationId, TimestampMillis};

use super::turns_tests::{open, regenerate_request, run_generation};
use crate::api::tests::{NoImages, RecordingStream, Reply, harness_over};
use crate::api::*;
use crate::legacy::legacy_restore::LegacyRestoreCoordinator;

fn id(value: u128) -> String {
    uuid::Uuid::from_u128(value).to_string()
}

fn document(kind: LegacyBackupDocumentKind, value: serde_json::Value) -> LegacyBackupDocument {
    LegacyBackupDocument {
        kind,
        bytes: zeroize::Zeroizing::new(serde_json::to_vec(&value).expect("document")),
    }
}

fn message(
    message_id: &str,
    role: &str,
    parent: Option<&str>,
    content: &str,
    speaker: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "id": message_id,
        "role": role,
        "content": content,
        "speaker_character_id": speaker,
        "turn_number": 1,
        "created_at": 10,
        "effective_at": 11,
        "visible_in_chat": true,
        "scene_edited": false,
        "prompt_tokens": null,
        "completion_tokens": null,
        "total_tokens": null,
        "first_token_ms": null,
        "tokens_per_second": null,
        "mtp_stats": null,
        "model_id": null,
        "selected_variant_id": null,
        "is_pinned": false,
        "memory_refs": "[]",
        "used_lorebook_entries": "[]",
        "attachments": "[]",
        "reasoning": null,
        "parent_message_id": parent,
        "variants": []
    })
}

fn restored_harness() -> impl Future<Output = (crate::api::tests::Harness, Database)> {
    Box::pin(restore_with_history(false))
}

async fn restore_with_history(history: bool) -> (crate::api::tests::Harness, Database) {
    let root = std::env::temp_dir().join(format!("legacy-regenerate-{}", OperationId::new()));
    std::fs::create_dir_all(&root).expect("root");
    let authority = FilesystemAuthority::new(&DirectorySnapshot::new(&root).expect("snapshot"))
        .expect("authority");
    let location = crate::AppDatabaseLocation::new(root.join("private-persistent-v2"), &authority)
        .expect("location");
    let secrets = lettuce_settings::InMemorySecretStore::new();
    let workspace = root.join("workspace");
    let coordinator = LegacyRestoreCoordinator::new(&location, &authority, &workspace, &secrets);
    let (provider, model, ada, grace) = (id(1), id(2), id(3), id(4));
    let (session, group, group_session) = (id(5), id(6), id(7));
    let members = serde_json::to_string(&[&ada, &grace]).expect("members");
    let mut direct = message(&id(11), "assistant", Some(&id(10)), "Imported reply", None);
    let mut group_reply = message(&id(21), "assistant", Some(&id(20)), "Who said this", None);
    if history {
        direct["model_id"] = serde_json::json!(id(80));
        direct["prompt_tokens"] = serde_json::json!(12);
        direct["completion_tokens"] = serde_json::json!(7);
        direct["total_tokens"] = serde_json::json!(19);
        group_reply["selected_variant_id"] = serde_json::json!("gone");
        group_reply["variants"] = serde_json::json!([{
            "id": id(90), "content": "Earlier draft", "created_at": 10,
            "attachments": "[]", "speaker_character_id": grace, "model_id": id(80)
        }]);
    }
    let compatibility = lettuce_transfer::plan_legacy_backup_compatibility(LegacyBackupInventory {
        warnings: Vec::new(),
        version: 1,
        created_at: 1,
        app_version: "legacy".into(),
        source_hash: ContentHash::parse("ef".repeat(32)).expect("hash"),
        documents: vec![
            document(LegacyBackupDocumentKind::UsageRecords, serde_json::json!([{
                "id": id(70), "timestamp": 10, "session_id": session,
                "character_id": ada, "character_name": "Ada", "model_id": model,
                "model_name": "Historical model", "provider_id": "openrouter", "provider_label": "Historical Router",
                "operation_type": "chat", "finish_reason": "stop", "prompt_tokens": 12,
                "completion_tokens": 8, "total_tokens": 20, "memory_tokens": null, "summary_tokens": null,
                "reasoning_tokens": null, "image_tokens": null, "audio_tokens": null,
                "prompt_cost": 0.01, "completion_cost": -0.002, "total_cost": 0.008,
                "success": true, "error_message": null,
                "metadata": [{"key": "cached_prompt_tokens", "value": "5"}]
            }])),
            document(LegacyBackupDocumentKind::AudioProviders, serde_json::json!([{
                "id": id(8), "provider_type": "fish_speech", "label": "Local narrator",
                "base_url": "http://127.0.0.1:8080", "created_at": 1, "updated_at": 1
            }])),
            document(
                LegacyBackupDocumentKind::ProviderCredentials,
                serde_json::json!([{
                    "id": provider, "provider_id": "openrouter", "label": "Router",
                    "api_key_ref": null, "api_key": "secret",
                    "base_url": "https://openrouter.ai/api/v1", "default_model": null,
                    "headers": null, "config": null
                }]),
            ),
            document(
                LegacyBackupDocumentKind::Models,
                serde_json::json!([{
                    "id": model, "name": "gpt-6-astra", "provider_id": "openrouter",
                    "provider_credential_id": provider, "provider_label": "Router",
                    "display_name": "GPT-4o", "created_at": 1, "model_type": "chat",
                    "input_scopes": "[\"text\"]", "output_scopes": "[\"text\"]"
                }, {
                    "id": id(80), "name": "historical", "provider_id": "openrouter",
                    "provider_credential_id": provider, "provider_label": "Router",
                    "display_name": "Historical", "created_at": 1, "model_type": "chat",
                    "input_scopes": "[\"text\"]", "output_scopes": "[\"text\"]"
                }]),
            ),
            document(
                LegacyBackupDocumentKind::Settings,
                serde_json::json!({
                    "default_provider_credential_id": provider,
                    "default_model_id": model,
                    "app_state": {}, "advanced_model_settings": null,
                    "prompt_template_id": null, "system_prompt": null,
                    "migration_version": 92, "advanced_settings": null,
                    "created_at": 1, "updated_at": 1
                }),
            ),
            document(
                LegacyBackupDocumentKind::Characters,
                serde_json::json!([
                    {"id": ada, "name": "Ada", "created_at": 1, "updated_at": 1,
                     "voice_config": serde_json::to_string(&serde_json::json!({"source": "provider", "providerId": id(8), "voiceId": "legacy-narrator", "modelId": "server-default", "voiceName": "Narrator"})).expect("voice")},
                    {"id": grace, "name": if history { "Unknown" } else { "Grace" }, "created_at": 1, "updated_at": 1}
                ]),
            ),
            document(
                LegacyBackupDocumentKind::Sessions,
                serde_json::json!([{
                    "id": session, "character_id": ada, "title": "Direct",
                    "mode": "roleplay", "persona_disabled": false,
                    "lorebook_ids_override": "[]", "memories": "[]",
                    "memory_embeddings": "[]", "memory_summary_token_count": 0,
                    "memory_tool_events": "[]", "archived": false,
                    "created_at": 1, "updated_at": 20,
                    "messages": [
                        message(&id(10), "user", None, "Hello Ada", None),
                        direct
                    ]
                }]),
            ),
            document(
                LegacyBackupDocumentKind::GroupCharacters,
                serde_json::json!([{
                    "id": group, "name": "Room", "character_ids": members,
                    "muted_character_ids": "[]", "created_at": 1, "updated_at": 1,
                    "archived": false, "chat_type": "conversation",
                    "lorebook_ids": "[]", "disable_character_lorebooks": false,
                    "speaker_selection_method": "heuristic", "memory_type": "manual"
                }]),
            ),
            document(
                LegacyBackupDocumentKind::GroupSessions,
                serde_json::json!([{
                    "id": group_session, "group_character_id": group, "name": "Room chat",
                    "character_ids": members, "muted_character_ids": "[]",
                    "created_at": 1, "updated_at": 1, "archived": false,
                    "chat_type": "conversation", "lorebook_ids": "[]",
                    "disable_character_lorebooks": false, "memories": "[]",
                    "memory_embeddings": "[]", "memory_summary": "",
                    "memory_summary_token_count": 0, "memory_tool_events": "[]",
                    "speaker_selection_method": "heuristic", "memory_type": "manual",
                    "config_overrides": "{\"version\":1}", "character_model_overrides": "{}",
                    "participation": [],
                    "messages": [
                        message(&id(20), "user", None, "Hello all", None),
                        group_reply
                    ]
                }]),
            ),
        ],
        media: Vec::new(),
    })
    .expect("plan");
    let plan = compatibility.legacy_import_plan();
    let receipt = coordinator
        .replace(
            &crate::legacy::LegacyDatabaseImportPlan {
                compatibility,
                plan,
                preserved: Vec::new(),
                message_conflicts: Vec::new(),
            },
            None,
            None,
            TimestampMillis::new(1_700_000_000_100),
        )
        .await
        .expect("import");
    let backend = Arc::new(
        crate::AppBackend::open(
            &receipt.database_path,
            TimestampMillis::new(1_700_000_000_200),
        )
        .expect("backend"),
    );
    let harness = harness_over(
        backend,
        Reply::Text("Fresh reply."),
        Arc::new(lettuce_jobs::SystemClock),
        None,
        None,
        Arc::new(NoModels),
        Arc::new(NoImages),
    );
    let database = Database::open(&receipt.database_path).expect("database");
    (harness, database)
}

#[tokio::test]
async fn legacy_reply_keeps_historical_model_counts_and_speaker_across_restore() {
    let (_harness, database) = restore_with_history(true).await;
    let graph = database.read_provider_backup_graph().expect("history");
    let mut checked = 0;
    for chat in &graph.conversation_history.conversations {
        let reply = chat.messages.last().expect("reply");
        let candidate = &reply.candidates[0];
        assert_eq!(
            candidate.model.as_ref().expect("model").external_model_id,
            "historical"
        );
        if chat.aggregate.conversation.kind.is_group() {
            let speaker = chat
                .aggregate
                .conversation
                .participants
                .iter()
                .find(|p| p.id == candidate.author_participant_id)
                .expect("present");
            assert_eq!(speaker.display_name, "Unknown");
            assert!(speaker.enabled && !speaker.muted);
            assert_eq!(reply.candidates.len(), 2);
            assert_eq!(
                reply.message.active_render_source,
                lettuce_conversations::MessageRenderSource::Candidate(reply.candidates[1].id)
            );
            assert!(matches!(&reply.candidates[1].parts[0],
                lettuce_conversations::MessagePart::Text { text } if text == "Who said this"));
        } else {
            let event = graph
                .conversation_usage
                .events
                .iter()
                .find(|entry| entry.event.record.attempt_id == candidate.attempt_id)
                .expect("present");
            assert!(matches!(&event.event.record.usage,
                lettuce_conversations::UsageCounters::Known(usage)
                    if (usage.input_tokens, usage.output_tokens, usage.total_tokens) == (12, 7, Some(19))));
        }
        checked += 1;
    }
    assert_eq!(checked, 2);
}

#[tokio::test]
async fn synthetic_import_usage_has_explicit_origin_and_live_regeneration_does_not_inherit_it() {
    let (harness, database) = restored_harness().await;
    let imported = database
        .read_provider_backup_graph()
        .expect("imported graph");
    assert!(!imported.conversation_usage.events.is_empty());
    for entry in &imported.conversation_usage.events {
        assert_eq!(
            serde_json::to_value(&entry.event).expect("origin payload")["origin"],
            serde_json::json!("legacy_import")
        );
    }
    regenerate_imported(&harness, &database, 11).await;
    let graph = database
        .read_provider_backup_graph()
        .expect("regenerated graph");
    let new_events = graph
        .conversation_usage
        .events
        .iter()
        .filter(|entry| {
            !imported
                .conversation_usage
                .events
                .iter()
                .any(|old| old.event.id == entry.event.id)
        })
        .collect::<Vec<_>>();
    assert_eq!(new_events.len(), 1);
    assert_eq!(
        serde_json::to_value(&new_events[0].event).expect("live payload")["origin"],
        serde_json::json!("live")
    );
    for old in &imported.conversation_usage.events {
        assert!(
            graph
                .conversation_usage
                .events
                .iter()
                .any(|entry| entry.event == old.event)
        );
    }
}

async fn regenerate_imported(
    harness: &crate::api::tests::Harness,
    database: &Database,
    reply: u128,
) -> (String, String) {
    let graph = database.read_provider_backup_graph().expect("graph");
    let found = graph
        .conversation_history
        .conversations
        .iter()
        .flat_map(|conversation| {
            conversation
                .messages
                .iter()
                .map(move |message| (conversation, message))
        })
        .find(|(_, message)| {
            message.candidates.iter().any(|candidate| {
                candidate.parts.iter().any(|part| {
                    matches!(part, lettuce_conversations::MessagePart::Text { text }
                        if text == if reply == 11 { "Imported reply" } else { "Who said this" })
                })
            })
        })
        .expect("the imported reply is a candidate");
    let (conversation, reply_message) = found;
    assert_eq!(reply_message.candidates.len(), 1);
    assert!(reply_message.candidates[0].model.is_none());
    let chat = conversation.aggregate.conversation.id.to_string();
    let message_id = reply_message.message.id.to_string();
    let request = regenerate_request(harness, &chat, &message_id, &format!("regen-{reply}"));
    let stream = Arc::new(RecordingStream::default());
    let accepted = conversation_regenerate(&harness.context, request, stream)
        .await
        .expect("regenerate an imported reply");
    Box::pin(run_generation(harness)).await;
    let turn = ConversationReader::get_turn(
        harness.context.backend().database(),
        accepted.turn_id.parse().expect("turn id"),
    )
    .expect("turn");
    assert_eq!(
        turn.status,
        lettuce_conversations::GenerationTurnStatus::Succeeded
    );
    (chat, message_id)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_imported_reply_without_variants_regenerates_and_keeps_its_text_as_the_first_variant() {
    let (harness, database) = restored_harness().await;
    let (chat, reply) = regenerate_imported(&harness, &database, 11).await;
    let view = open(&harness, &chat).await;
    let shown = view
        .messages
        .items
        .iter()
        .find(|message| message.id == reply)
        .expect("reply");
    assert_eq!(shown.candidate_count, 2);
    assert_eq!(shown.candidate_index, Some(1));
    let aggregate = ConversationReader::get(
        harness.context.backend().database(),
        chat.parse().expect("id"),
    )
    .expect("conversation");
    assert!(aggregate.conversation.revision.get() > 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_speakerless_group_reply_imports_and_regenerates_through_speaker_selection() {
    let (harness, database) = restored_harness().await;
    let graph = database.read_provider_backup_graph().expect("graph");
    let group = graph
        .conversation_history
        .conversations
        .iter()
        .find(|conversation| {
            matches!(
                conversation.aggregate.conversation.kind,
                lettuce_conversations::ConversationKind::Group(_)
            )
        })
        .expect("the group conversation imported");
    let unknown = group
        .aggregate
        .conversation
        .participants
        .iter()
        .find(|participant| !participant.enabled && participant.display_name == "Unknown")
        .expect("a disabled unknown participant");
    let original_author = unknown.id;
    let (chat, reply) = regenerate_imported(&harness, &database, 21).await;
    let view = open(&harness, &chat).await;
    let shown = view
        .messages
        .items
        .iter()
        .find(|message| message.id == reply)
        .expect("reply");
    assert_eq!(shown.candidate_count, 2);
    let conversation = ConversationReader::get(
        harness.context.backend().database(),
        chat.parse().expect("id"),
    )
    .expect("conversation");
    let speaker = conversation
        .conversation
        .participants
        .iter()
        .find(|participant| Some(participant.id.to_string()) == shown.author_participant_id);
    assert!(speaker.is_some_and(|speaker| speaker.enabled && speaker.id != original_author));
}

struct Collected(Vec<u8>);

impl lettuce_conversations::TrustedArtifactSink for Collected {
    fn begin(
        &mut self,
        _: &lettuce_conversations::TrustedArtifactDescriptor,
    ) -> Result<(), lettuce_conversations::ArtifactTransferError> {
        Ok(())
    }

    fn chunk(&mut self, bytes: &[u8]) -> Result<(), lettuce_conversations::ArtifactTransferError> {
        self.0.extend_from_slice(bytes);
        Ok(())
    }

    fn finish(&mut self) -> Result<(), lettuce_conversations::ArtifactTransferError> {
        Ok(())
    }
}

fn exported_artifacts(
    database: &Database,
    graph: &lettuce_transfer::ProviderBackupGraph,
) -> Vec<lettuce_transfer::BackupConversationArtifact> {
    use lettuce_conversations::{ConversationArtifactTransferPort, TrustedArtifactDescriptor};
    lettuce_transfer::provider_backup_artifact_requirements(graph)
        .expect("requirements")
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
            lettuce_transfer::BackupConversationArtifact {
                descriptor,
                bytes: zeroize::Zeroizing::new(sink.0),
            }
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_variant_older_than_its_reply_survives_a_backup_round_trip() {
    use lettuce_conversations::GenerationTarget;
    use lettuce_transfer::ProviderBackupRestoreWriter;
    let (harness, database) = restored_harness().await;
    let (chat, _) = regenerate_imported(&harness, &database, 11).await;
    let mut graph = database.read_provider_backup_graph().expect("graph");
    let turns = &mut graph
        .conversation_runtime
        .conversations
        .iter_mut()
        .find(|runtime| runtime.conversation_id.to_string() == chat)
        .expect("runtime")
        .turns;
    let reply_at = turns
        .iter()
        .find(|entry| matches!(entry.turn.target, GenerationTarget::NewAssistant { .. }))
        .expect("reply turn")
        .turn
        .created_at;
    turns
        .iter_mut()
        .find(|entry| {
            matches!(
                entry.turn.target,
                GenerationTarget::ExistingCandidate { .. }
            )
        })
        .expect("variant turn")
        .turn
        .created_at = TimestampMillis::new(reply_at.get() - 1);
    lettuce_transfer::canonicalize_and_validate(&mut graph).expect("canonical graph");
    let artifacts = exported_artifacts(&database, &graph);
    let target = Database::open_in_memory().expect("target");
    target
        .restore_provider_backup_graph(&graph, &artifacts)
        .expect("restore graph");
    let mut round_trip = target.read_provider_backup_graph().expect("read restored");
    lettuce_transfer::canonicalize_and_validate(&mut round_trip).expect("canonical restored");
    assert_eq!(round_trip.conversation_runtime, graph.conversation_runtime);
    assert_eq!(round_trip.conversation_history, graph.conversation_history);
}

#[tokio::test(flavor = "multi_thread")]
async fn imported_candidates_and_the_unknown_speaker_survive_a_backup_round_trip() {
    use lettuce_transfer::ProviderBackupRestoreWriter;
    let (_harness, database) = restored_harness().await;
    let mut graph = database.read_provider_backup_graph().expect("graph");
    lettuce_transfer::canonicalize_and_validate(&mut graph).expect("canonical graph");
    let artifacts = exported_artifacts(&database, &graph);
    let target = Database::open_in_memory().expect("target");
    target
        .restore_provider_backup_graph(&graph, &artifacts)
        .expect("restore graph");
    let mut round_trip = target.read_provider_backup_graph().expect("read restored");
    lettuce_transfer::canonicalize_and_validate(&mut round_trip).expect("canonical restored");
    assert_eq!(round_trip, graph);
    let imported = round_trip
        .conversation_history
        .conversations
        .iter()
        .flat_map(|conversation| &conversation.messages)
        .flat_map(|message| &message.candidates)
        .filter(|candidate| candidate.model.is_none())
        .count();
    assert_eq!(imported, 2);
    let secrets = lettuce_transfer::provider_backup_secret_requirements(&graph)
        .expect("secrets")
        .into_iter()
        .map(
            |(reference, purpose)| lettuce_transfer::ProviderBackupSecret {
                reference,
                purpose,
                generation: 1,
                value: lettuce_settings::SecretValue::new("backup-origin-test").expect("secret"),
            },
        )
        .collect();
    let sections =
        lettuce_transfer::provider_backup_sections(graph, secrets, Vec::new(), artifacts)
            .expect("sections");
    let sealed = lettuce_transfer::seal_backup(
        "origin-test",
        lettuce_types::TimestampMillis::new(10),
        "password",
        sections.clone(),
    )
    .expect("sealed");
    let decoded = lettuce_transfer::decode_provider_backup_restore_plan(
        std::io::Cursor::new(sealed),
        "password",
    )
    .expect("origin-bearing backup decodes");
    assert_eq!(decoded.graph.conversation_usage.version, 4);
    assert!(!decoded.graph.conversation_usage.events.is_empty());
    for version in [1, 2] {
        let mut old_sections = sections.clone();
        let usage = old_sections
            .iter_mut()
            .find(|section| section.name == "data/conversation-usage.json")
            .expect("usage section");
        let mut payload: serde_json::Value =
            serde_json::from_slice(&usage.bytes).expect("usage JSON");
        payload["version"] = serde_json::json!(version);
        for event in payload["events"].as_array_mut().expect("events") {
            event["event"]
                .as_object_mut()
                .expect("event")
                .remove("origin");
        }
        usage.schema = format!("conversation-usage.v{version}");
        usage.bytes =
            zeroize::Zeroizing::new(serde_json::to_vec(&payload).expect("old usage JSON"));
        let sealed = lettuce_transfer::seal_backup(
            "origin-test",
            lettuce_types::TimestampMillis::new(10),
            "password",
            old_sections,
        )
        .expect("sealed old backup");
        assert!(matches!(
            lettuce_transfer::decode_provider_backup_restore_plan(
                std::io::Cursor::new(sealed),
                "password"
            ),
            Err(lettuce_transfer::ProviderBackupRestorePlanError::InvalidInventory { .. })
        ));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn message_playback_resolves_the_provider_voice_from_a_legacy_restore() {
    use lettuce_speech::SynthesisRepository;
    let (harness, database) = restored_harness().await;
    let graph = database
        .read_provider_backup_graph()
        .expect("imported graph");
    let message = graph.conversation_history.conversations.iter().flat_map(|conversation| &conversation.messages)
        .find(|message| message.candidates.iter().any(|candidate| candidate.parts.iter().any(|part|
            matches!(part, lettuce_conversations::MessagePart::Text { text } if text == "Imported reply"))))
        .expect("imported assistant message");
    let accepted = message_speak(
        &harness.context,
        lettuce_contracts::MessageSpeakRequest {
            request_id: lettuce_types::RequestId::new().to_string(),
            message_id: message.message.id.to_string(),
            voice_override: None,
            swap_places: false,
        },
    )
    .await
    .expect("play imported message");
    let frozen = SynthesisRepository::get(&database, accepted.job_id.parse().expect("job"))
        .expect("synthesis");
    assert_eq!(frozen.request.voice_id, "legacy-narrator");
    assert_eq!(frozen.request.provider.label, "Local narrator");
    assert_eq!(frozen.request.model_id, "server-default");
    assert_eq!(frozen.request.text, "Imported reply");
}

#[tokio::test(flavor = "multi_thread")]
async fn usage_commands_report_real_legacy_rows_without_reconstructing_message_charges() {
    let (harness, database) = restored_harness().await;
    let page = crate::api::usage_query(
        &harness.context,
        lettuce_contracts::UsageQueryRequest {
            filters: lettuce_contracts::UsageFilters::default(),
            sort: lettuce_contracts::UsageSort::NewestFirst,
            cursor: None,
            limit: 50,
        },
    )
    .await
    .expect("usage query");
    assert_eq!(page.items.len(), 1);
    let row = &page.items[0];
    assert_eq!(row.model_name.as_deref(), Some("Historical model"));
    assert_eq!(row.provider_label.as_deref(), Some("Historical Router"));
    assert_eq!(row.prompt_tokens, Some(12));
    assert_eq!(row.cached_prompt_tokens, Some(5));
    assert_eq!(row.completion_cost, Some(-0.002));
    assert_eq!(row.memory_tokens, None);
    let stats = crate::api::usage_stats(
        &harness.context,
        lettuce_contracts::UsageStatsRequest {
            range: lettuce_contracts::UsageDateRange::default(),
            provider_kind: Some("openrouter".into()),
            group_by: lettuce_contracts::UsageGroupBy::Provider,
            time_zone: "Europe/Berlin".into(),
        },
    )
    .await
    .expect("usage stats");
    assert_eq!(stats.totals.requests, 1);
    assert_eq!(stats.totals.total_tokens, Some(20));
    assert_eq!(stats.totals.total_cost, Some(0.008));
    assert_eq!(stats.groups[0].key.as_deref(), Some("openrouter"));
    let output = std::env::temp_dir().join(format!(
        "legacy-usage-{}.csv",
        lettuce_types::OperationId::new()
    ));
    crate::api::usage_export_csv(
        &harness.context,
        lettuce_contracts::UsageExportCsvRequest {
            filters: lettuce_contracts::UsageFilters::default(),
            target: Some(lettuce_contracts::FileTarget {
                uri: output.to_string_lossy().into_owned(),
            }),
        },
    )
    .await
    .expect("legacy CSV export");
    let csv = std::fs::read_to_string(&output).expect("CSV");
    assert_eq!(csv.lines().count(), 2);
    assert!(csv.contains("Historical model,Historical Router,chat,12,5,,8,"));
    assert!(csv.contains(",-0.002,"));
    std::fs::remove_file(output).expect("export cleanup");
    assert!(
        !database
            .read_provider_backup_graph()
            .expect("retained graph")
            .conversation_usage
            .events
            .is_empty()
    );
    regenerate_imported(&harness, &database, 11).await;
    let page = crate::api::usage_query(
        &harness.context,
        lettuce_contracts::UsageQueryRequest {
            filters: lettuce_contracts::UsageFilters::default(),
            sort: lettuce_contracts::UsageSort::NewestFirst,
            cursor: None,
            limit: 50,
        },
    )
    .await
    .expect("live plus historical charges");
    assert_eq!(page.items.len(), 2);
    let graph = database
        .read_provider_backup_graph()
        .expect("live evidence");
    assert_eq!(graph.job_backup.inference.len(), 1);
    assert!(
        page.items
            .iter()
            .any(|row| row.id == graph.job_backup.inference[0].evidence.id.to_string())
    );
}
