use std::sync::atomic::{AtomicUsize, Ordering};

use lettuce_platform::{DirectorySnapshot, FilesystemAuthority};
use lettuce_settings::InMemorySecretStore;
use lettuce_transfer::{
    LegacyBackupDocument, LegacyBackupDocumentKind as Kind, LegacyBackupInventory,
    LegacyBackupMedia, LegacyBackupMediaRoot,
};
use lettuce_types::{ContentHash, OperationId, TimestampMillis};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::{AppDatabaseLocation, LegacyDatabaseImportPlan, LegacyRestoreCoordinator};

const PNG: [u8; 70] = [
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 218, 99, 100, 96, 248, 95, 15, 0, 2,
    135, 1, 128, 235, 71, 186, 146, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

fn id(value: u128) -> String {
    uuid::Uuid::from_u128(value).to_string()
}

fn text(value: &Value) -> String {
    value.to_string()
}

fn merged(mut first: Value, second: Value) -> Value {
    let Value::Object(second) = second else {
        unreachable!("object")
    };
    first.as_object_mut().expect("object").extend(second);
    first
}

fn message(message: &str, role: &str, parent: Option<&str>) -> Value {
    merged(
        json!({
        "id": message, "role": role, "content": "Hello", "created_at": 10, "effective_at": 11,
        "visible_in_chat": true, "scene_edited": false, "prompt_tokens": 5, "completion_tokens": 6,
        "total_tokens": 11, "first_token_ms": 3, "tokens_per_second": 4.5, "mtp_stats": null,
        }),
        json!({
            "model_id": id(2), "selected_variant_id": null, "is_pinned": false, "memory_refs": "[]",
            "used_lorebook_entries": "[]", "attachments": "[]", "reasoning": "thinking",
            "parent_message_id": parent, "variants": []
        }),
    )
}

fn group_message(message_value: u128, role: &str, parent: Option<&str>) -> Value {
    let assistant = role == "assistant";
    merged(
        json!({
        "id": id(message_value), "role": role, "content": "Hello all",
        "speaker_character_id": assistant.then(|| id(3)), "turn_number": 1, "created_at": 20,
        "prompt_tokens": 5, "completion_tokens": 6, "total_tokens": 11, "first_token_ms": 3,
        "tokens_per_second": 4.5, "mtp_stats": null, "selected_variant_id": assistant.then(|| id(message_value + 1)),
        }),
        json!({
            "is_pinned": false, "attachments": "[]", "used_lorebook_entries": "[]", "memory_refs": "[]",
            "reasoning": null, "selection_reasoning": "It was their turn", "model_id": id(2),
            "gemini_content": null, "usage_json": null, "parent_message_id": parent,
            "variants": if assistant {
                json!([{
                    "id": id(message_value + 1), "content": "Hello all", "speaker_character_id": id(3), "created_at": 21,
                    "prompt_tokens": 5, "completion_tokens": 6, "total_tokens": 11, "first_token_ms": 3,
                    "tokens_per_second": 4.5, "mtp_stats": null, "reasoning": null,
                    "selection_reasoning": null, "model_id": id(2), "attachments": "[]",
                    "gemini_content": null, "usage_json": null
                }])
            } else {
                json!([])
            }
        }),
    )
}

fn character(value: u128, name: &str, mode: &str) -> Value {
    merged(
        merged(
            json!({
            "id": id(value), "name": name, "avatar_path": "avatar.png", "avatar_crop_x": 0.1,
            "avatar_crop_y": 0.1, "avatar_crop_scale": 1.0, "banner_crop_x": 0.1, "banner_crop_y": 0.1,
            "banner_crop_scale": 1.0, "card_type": "circle", "design_description": "Tall",
            "design_reference_image_ids": "[\"picture\"]", "lora_name": "ink", "lora_strength": 0.5,
            "background_image_path": "picture", "description": "A keeper", "definition": "Keeps the light",
            }),
            json!({
            "nickname": "M", "scenario": "A coast", "creator_notes": "Notes", "creator": "Someone",
            "creator_notes_multilingual": "{\"en\":\"Notes\"}", "source": "[\"import\"]", "tags": "[\"sea\"]",
            "default_scene_id": id(value + 100), "default_model_id": id(2), "mode": mode,
            "companion": text(&json!({"memory": {"sharedAcrossSessions": true}})), "memory_type": "dynamic",
            "active_lorebook_ids": text(&json!([id(20)])), "prompt_template_id": id(12),
            }),
        ),
        json!({
        "group_chat_prompt_template_id": null, "group_chat_roleplay_prompt_template_id": null,
            "system_prompt": "Be kind", "voice_config": null, "voice_autoplay": false,
            "disable_avatar_gradient": false, "avatar_gradient_source": "base",
            "custom_gradient_enabled": true, "custom_gradient_colors": "[\"#112233\",\"#445566\"]",
            "custom_text_color": "#ffffff", "custom_text_secondary": "#eeeeee", "chat_appearance": null,
            "default_chat_template_id": id(30), "created_at": 1, "updated_at": 2,
            "scenes": [{
                "id": id(value + 100), "content": "At the lighthouse", "direction": "Slowly",
                "background_image_path": "picture", "created_at": 1, "selected_variant_id": id(value + 200),
                "variants": [{"id": id(value + 200), "content": "At the shore", "direction": null, "created_at": 2}]
            }]
        }),
    )
}

fn embeddings() -> String {
    text(&json!([{
        "id": "123456", "text": "They met", "embedding": vec![0.125_f32; 64],
        "embeddingDimensions": 64, "embeddingSourceVersion": "v4", "createdAt": 1,
        "lastAccessedAt": 20, "category": "plot_event", "tokenCount": 3, "isPinned": false,
        "isCold": false, "importanceScore": 1.0, "accessCount": 2, "observedAt": 5,
        "observedTimePrecision": "day", "supersedes": []
    }]))
}

fn session(value: u128, character: u128, mode: &str) -> Value {
    let user = id(value * 1000);
    let reply = id(value * 1000 + 1);
    let mut greeting = message(&user, "user", None);
    greeting["attachments"] = text(&json!([{
        "id": id(value * 1000 + 2), "data": "", "mimeType": "image/png", "filename": "photo.png",
        "storagePath": "sessions/one/photo.png", "width": 1, "height": 1
    }]))
    .into();
    let mut answer = message(&reply, "assistant", Some(&user));
    answer["selected_variant_id"] = id(value * 1000 + 3).into();
    answer["memory_refs"] = "[\"123456\"]".into();
    answer["variants"] = json!([{
        "id": id(value * 1000 + 3), "content": "Hello", "created_at": 12, "prompt_tokens": 5,
        "completion_tokens": 6, "total_tokens": 11, "first_token_ms": 3, "tokens_per_second": 4.5,
        "mtp_stats": null, "reasoning": null
    }]);
    merged(
        json!({
        "id": id(value), "character_id": id(character), "title": "Conversation",
        "parent_session_id": null, "branched_from_message_id": null, "root_session_id": id(value),
        "background_image_path": "picture", "system_prompt": null, "mode": mode,
        "selected_scene_id": id(character + 100), "author_note": "Stay calm", "persona_id": id(10),
        "persona_disabled": false, "voice_autoplay": false, "prompt_template_id": id(12),
        "lorebook_ids_override": text(&json!([id(20)])), "temperature": 0.5, "top_p": 0.9,
        }),
        json!({
            "max_output_tokens": 200, "frequency_penalty": 0.1, "presence_penalty": 0.1, "top_k": 40,
            "advanced_model_settings": "{\"temperature\":0.55}",
            "companion_state": "{\"preferences\":{\"timeAwarenessEnabled\":true}}",
            "memories": "[\"They met\"]", "memory_embeddings": embeddings(),
            "memory_summary": "They met at the lighthouse.", "memory_summary_token_count": 6,
            "memory_tool_events": text(&json!([{"status": "success", "windowMessageIds": [user]}])),
            "memory_status": "idle", "memory_error": null, "memory_progress_step": 0, "archived": false,
            "created_at": 1, "updated_at": 20, "messages": [greeting, answer]
        }),
    )
}

fn branch(session: Value, value: u128, parent: u128) -> Value {
    merged(
        session,
        json!({
            "parent_session_id": id(parent), "root_session_id": id(parent),
            "branched_from_message_id": id(value * 1000 + 1)
        }),
    )
}

fn group_session(value: u128) -> Value {
    merged(
        json!({
        "id": id(value), "group_character_id": id(6), "name": "Room chat",
        "character_ids": text(&json!([id(3), id(4)])), "muted_character_ids": "[]",
        "persona_id": id(10), "created_at": 1, "updated_at": 21, "archived": false,
        "chat_type": "roleplay",
        "starting_scene": text(&json!({"id": id(70), "content": "A room", "createdAt": 1, "variants": []})),
        "background_image_path": "picture", "lorebook_ids": text(&json!([id(20)])),
        "disable_character_lorebooks": false, "author_note": "Together", "memories": "[]",
        }),
        json!({
            "memory_embeddings": "[]", "memory_summary": "", "memory_summary_token_count": 0,
            "memory_tool_events": "[]", "memory_status": null, "memory_error": null,
            "memory_progress_step": 0, "speaker_selection_method": "llm", "memory_type": "manual",
            "config_overrides": "{\"version\":1,\"backgroundImagePath\":\"picture\"}",
            "parent_session_id": null, "branched_from_message_id": null, "root_session_id": id(value),
            "character_model_overrides": text(&json!({id(3): id(2)})), "group_chat_prompt_template_id": null,
            "group_chat_roleplay_prompt_template_id": null,
            "participation": [{"id": id(value + 80), "character_id": id(3), "speak_count": 1, "last_spoke_turn": 1, "last_spoke_at": 20}],
            "messages": [
                group_message(value * 1000, "user", None),
                group_message(value * 1000 + 1, "assistant", Some(&id(value * 1000)))
            ]
        }),
    )
}

fn usage(value: u128) -> Value {
    merged(
        json!({
        "id": id(value), "timestamp": 10, "session_id": id(40), "character_id": id(3),
        "character_name": "Mira", "model_id": id(2), "model_name": "gpt-4o", "provider_id": id(1),
        "provider_label": "Router", "operation_type": "chat", "finish_reason": "stop",
        }),
        json!({
            "prompt_tokens": 5, "completion_tokens": 6, "total_tokens": 11, "memory_tokens": 1,
            "summary_tokens": 1, "reasoning_tokens": 1, "image_tokens": 1, "prompt_cost": 0.1,
            "completion_cost": 0.1, "total_cost": 0.2, "success": true, "error_message": null,
            "audio_tokens": 1, "metadata": [{"key": "a", "value": "b"}]
        }),
    )
}

fn documents() -> Vec<(Kind, Value)> {
    vec![
        (
            Kind::Meta,
            json!([{"key": "schema_version", "value": "92"}, {"key": "other", "value": null}]),
        ),
        (
            Kind::Settings,
            json!({
                "default_provider_credential_id": id(1), "default_model_id": id(2),
                "app_state": {"onboarding": {"completed": true}, "theme": "dark"},
                "advanced_model_settings": {"temperature": 0.5}, "prompt_template_id": id(12),
                "system_prompt": "Be kind", "migration_version": 92,
                "advanced_settings": {"dynamicMemory": {"enabled": true, "maxEntries": 50}},
                "created_at": 1, "updated_at": 2
            }),
        ),
        (
            Kind::ProviderCredentials,
            json!([
                {"id": id(1), "provider_id": "openrouter", "label": "Router", "api_key_ref": null, "api_key": "secret", "base_url": "https://openrouter.ai/api/v1", "default_model": "gpt-4o", "headers": "{\"X-Client\":\"a\"}", "config": null},
                {"id": id(90), "provider_id": "custom", "label": "Custom", "api_key_ref": null, "api_key": null, "base_url": "http://localhost:1234", "default_model": null, "headers": null, "config": "{\"chatEndpoint\":\"/v1/chat/completions\"}"}
            ]),
        ),
        (
            Kind::Models,
            json!([
                {"id": id(2), "name": "gpt-4o", "provider_id": "openrouter", "provider_credential_id": id(1), "provider_label": "Router", "display_name": "GPT-4o", "created_at": 1, "model_type": "chat", "input_scopes": "[\"text\",\"image\"]", "output_scopes": "[\"text\"]", "advanced_model_settings": "{\"temperature\":0.7,\"contextLength\":8192}", "prompt_template_id": id(12), "system_prompt": null},
                {"id": id(91), "name": "local", "provider_id": "custom", "provider_credential_id": id(90), "provider_label": "Custom", "display_name": "Local", "created_at": 1, "model_type": "chat", "input_scopes": "[\"text\"]", "output_scopes": "[\"text\"]", "advanced_model_settings": null, "prompt_template_id": null, "system_prompt": null}
            ]),
        ),
        (
            Kind::AudioProviders,
            json!([{"id": id(50), "provider_type": "elevenlabs", "label": "Voices", "api_key": "secret", "project_id": null, "location": null, "base_url": null, "request_path": null, "kokoro_variant": null, "asset_root": null, "created_at": 1, "updated_at": 2}]),
        ),
        (
            Kind::UserVoices,
            json!([{"id": id(51), "provider_id": id(50), "name": "Calm", "model_id": "eleven_v2", "voice_id": "voice", "prompt": null, "created_at": 1, "updated_at": 2}]),
        ),
        (
            Kind::ModelPricingCache,
            json!([{"model_id": "gpt-4o", "pricing_json": "{\"prompt\":\"0.1\",\"completion\":\"0.2\"}", "cached_at": 1}]),
        ),
        (
            Kind::Secrets,
            json!([{"service": "lettuceai", "account": "huggingface_token", "value": "secret", "created_at": 1, "updated_at": 2}]),
        ),
        (
            Kind::PromptTemplates,
            json!([{"id": id(12), "name": "Narrator", "prompt_type": "directChat", "content": "Stay in character", "entries": text(&json!([{"id": "entry", "name": "Main", "role": "system", "content": "Hello", "enabled": true, "injectionPosition": "relative", "injectionDepth": 0, "systemPrompt": true}])), "condense_prompt_entries": false, "created_at": 1, "updated_at": 2}]),
        ),
        (
            Kind::ChatTemplates,
            json!([{"id": id(30), "character_id": id(3), "name": "Opening", "scene_id": id(103), "prompt_template_id": id(12), "lorebook_ids_override": "[]", "created_at": 1, "messages": [{"id": id(31), "idx": 0, "role": "user", "content": "Hi"}, {"id": id(32), "idx": 1, "role": "assistant", "content": "Hello"}]}]),
        ),
        (
            Kind::Personas,
            json!([{"id": id(10), "title": "Reader", "description": "Reads", "nickname": "R", "avatar_path": "avatar.png", "avatar_crop_x": 0.1, "avatar_crop_y": 0.1, "avatar_crop_scale": 1.0, "design_description": "Short", "design_reference_image_ids": "[\"picture\"]", "lora_name": "ink", "lora_strength": 0.5, "active_lorebook_ids": text(&json!([id(20)])), "is_default": true, "created_at": 1, "updated_at": 2}]),
        ),
        (
            Kind::Characters,
            json!([
                character(3, "Mira", "roleplay"),
                character(4, "Ada", "companion")
            ]),
        ),
        (
            Kind::CompanionScheduledNotes,
            json!([{"id": id(95), "character_id": id(4), "label": "Birthday", "content": "Say hello", "available_at": 100, "expires_at": 200, "recurrence": "none", "recurrence_window_ms": null, "enabled": true, "created_at": 1, "updated_at": 2}]),
        ),
        (
            Kind::CompanionSharedMemory,
            json!([{
                "character_id": id(4), "memories": "[\"Ada likes tea\"]", "memory_summary": "Tea",
                "memory_summary_token_count": 1, "memory_tool_events": "[]", "memory_status": null,
                "memory_error": null, "memory_progress_step": null, "soul_growth": "[]",
                "relationship_states": text(&json!({"__default__": {"closeness": 0.4, "trust": 0.5, "affection": 0.3, "tension": 0.1, "stability": 0.8, "interactionCount": 7, "lastInteractionAt": 20}})),
                "episodes": [{"session_id": id(41), "persona_key": id(10), "episode_index": 0, "previous_session_id": null, "started_at": 1, "ended_at": 20, "updated_at": 20}],
                "created_at": 1, "updated_at": 20
            }]),
        ),
        (
            Kind::Sessions,
            json!([
                session(40, 3, "roleplay"),
                branch(session(41, 4, "companion"), 41, 40)
            ]),
        ),
        (
            Kind::MemoryEmbeddings,
            json!([
                {"session_id": id(40), "session_kind": "session", "memory_embeddings": embeddings()},
                {"session_id": id(41), "session_kind": "session", "memory_embeddings": embeddings()}
            ]),
        ),
        (
            Kind::CreationHelperSessions,
            json!([{"id": id(96), "creation_goal": "character", "status": "active", "session_json": "{}", "uploaded_images_json": "[]", "created_at": 1, "updated_at": 2}]),
        ),
        (
            Kind::AsrLearning,
            json!({
                "vocabularyTerms": [{"term": "Mira", "normalized_term": "mira", "language": "en", "category": "name", "scope": "global", "priority": 1, "use_count": 1, "created_at": "2026-01-01", "updated_at": "2026-01-02"}],
                "corrections": [{"wrong": "mere", "normalized_wrong": "mere", "correct": "Mira", "normalized_correct": "mira", "language": "en", "scope": "global", "confidence": 0.9, "use_count": 1, "accepted_count": 1, "rejected_count": 0, "seen_count": 1, "last_seen_at": "2026-01-01", "user_approved": 1, "created_at": "2026-01-01", "updated_at": "2026-01-02"}],
                "ignoredSuggestions": [{"wrong": "mirror", "normalized_wrong": "mirror", "correct": "Mira", "normalized_correct": "mira", "language": null, "scope": "global", "ignored_count": 1, "last_ignored_at": "2026-01-01", "created_at": "2026-01-01", "updated_at": "2026-01-02"}]
            }),
        ),
        (
            Kind::GroupCharacters,
            json!([{
                "id": id(6), "name": "Room", "character_ids": text(&json!([id(3), id(4)])), "muted_character_ids": "[]",
                "persona_id": id(10), "created_at": 1, "updated_at": 2, "archived": false, "chat_type": "roleplay",
                "starting_scene": text(&json!({"id": id(70), "content": "A room", "createdAt": 1, "variants": []})),
                "background_image_path": "picture", "lorebook_ids": text(&json!([id(20)])), "disable_character_lorebooks": false,
                "chat_appearance": null, "speaker_selection_method": "llm", "memory_type": "manual",
                "character_model_overrides": "{}", "group_chat_prompt_template_id": null, "group_chat_roleplay_prompt_template_id": null
            }]),
        ),
        (
            Kind::GroupSessions,
            json!([group_session(42), branch(group_session(43), 43, 42)]),
        ),
        (Kind::UsageRecords, json!([usage(80), usage(81)])),
        (
            Kind::Lorebooks,
            json!([{"id": id(20), "name": "World", "avatar_path": "picture", "keyword_detection_mode": "recent_message_window", "created_at": 1, "updated_at": 2, "entries": [{"id": id(21), "title": "Castle", "enabled": true, "always_active": false, "keywords": "[\"castle\"]", "case_sensitive": false, "keyword_match_mode": "literal", "content": "A castle", "priority": 0, "display_order": 0, "created_at": 1, "updated_at": 2}]}]),
        ),
        (
            Kind::ImageLoras,
            json!([{"path": "/loras/ink.safetensors", "filename": "ink.safetensors", "bytes_on_disk": 5, "modified_at": 1, "sha256": "aa", "keywords": "[\"ink\"]", "keyword_source": "manual", "architecture": "flux", "architecture_source": "metadata", "created_at": 1, "updated_at": 2}]),
        ),
        (
            Kind::PlaygroundGenerations,
            json!([{"id": "generation", "created_at": 30, "provider_id": "sdcpp", "model_id": "gone", "model_name": "Flux", "prompt": "a lighthouse", "negative_prompt": null, "seed": 42, "params_json": "{\"size\":\"512x512\"}", "status": "complete", "error": null, "images_json": text(&json!([{"assetId": "picture", "filePath": "/old/picture.png", "mimeType": "image/png", "width": 1, "height": 1}]))}]),
        ),
        (
            Kind::LlmGenerationMetrics,
            json!([{"id": "metric", "created_at": 5, "model_name": "/models/a.gguf", "summary_json": "{\"completionTokens\":3}", "samples_json": "[]", "message_id": id(40001)}]),
        ),
    ]
}

fn media() -> Vec<LegacyBackupMedia> {
    [
        (
            LegacyBackupMediaRoot::Images,
            vec!["picture.png".to_owned()],
        ),
        (
            LegacyBackupMediaRoot::Avatars,
            vec![format!("character-{}", id(3)), "avatar.png".to_owned()],
        ),
        (
            LegacyBackupMediaRoot::Avatars,
            vec![format!("persona-{}", id(10)), "avatar.png".to_owned()],
        ),
        (
            LegacyBackupMediaRoot::Sessions,
            vec!["one".to_owned(), "photo.png".to_owned()],
        ),
    ]
    .into_iter()
    .map(|(root, segments)| {
        LegacyBackupMedia::from_bytes(root, segments, Zeroizing::new(PNG.to_vec()))
    })
    .collect()
}

fn inventory(documents: &[(Kind, Value)]) -> LegacyBackupInventory {
    LegacyBackupInventory {
        warnings: Vec::new(),
        version: 1,
        created_at: 1,
        app_version: "2.2.7".into(),
        source_hash: ContentHash::parse("ef".repeat(32)).expect("source hash"),
        documents: documents
            .iter()
            .map(|(kind, value)| LegacyBackupDocument {
                kind: *kind,
                bytes: Zeroizing::new(serde_json::to_vec(value).expect("document")),
            })
            .collect(),
        media: media(),
    }
}

async fn restore(
    inventory: LegacyBackupInventory,
    round_trip: bool,
) -> Result<Vec<lettuce_transfer::LegacyImportSkip>, String> {
    restore_and_read(inventory, round_trip, &|_, _| ()).await
}

async fn restore_and_read(
    inventory: LegacyBackupInventory,
    round_trip: bool,
    read: &dyn Fn(&lettuce_database::Database, &std::path::Path),
) -> Result<Vec<lettuce_transfer::LegacyImportSkip>, String> {
    restore_at(
        inventory,
        round_trip,
        TimestampMillis::new(1_700_000_000_100),
        read,
    )
    .await
}

async fn restore_at(
    inventory: LegacyBackupInventory,
    round_trip: bool,
    at: TimestampMillis,
    read: &dyn Fn(&lettuce_database::Database, &std::path::Path),
) -> Result<Vec<lettuce_transfer::LegacyImportSkip>, String> {
    let compatibility = lettuce_transfer::plan_legacy_backup_recovering(|| {
        Ok::<_, lettuce_transfer::LegacyBackupCompatibilityError>(inventory.clone())
    })
    .map_err(|error| format!("plan: {error:?}"))?;
    let plan = compatibility.legacy_import_plan();
    let left_out = compatibility.left_out.clone();
    let root = std::env::temp_dir().join(format!("legacy-damage-{}", OperationId::new()));
    std::fs::create_dir_all(&root).expect("fixture root");
    let authority = FilesystemAuthority::new(&DirectorySnapshot::new(&root).expect("snapshot"))
        .expect("filesystem authority");
    let location = AppDatabaseLocation::new(root.join("private-persistent-v2"), &authority)
        .expect("database location");
    let secrets = InMemorySecretStore::new();
    let workspace = root.join("legacy-restore-workspace");
    let outcome = LegacyRestoreCoordinator::new(&location, &authority, &workspace, &secrets)
        .replace(
            &LegacyDatabaseImportPlan {
                compatibility,
                plan,
                preserved: Vec::new(),
                message_conflicts: Vec::new(),
            },
            None,
            None,
            at,
        )
        .await;
    if let Ok(receipt) = &outcome {
        read(
            &lettuce_database::Database::open(&receipt.database_path).expect("restored"),
            &receipt.database_path,
        );
    }
    let outcome = match outcome {
        Ok(receipt) if round_trip => {
            export_and_restore(&root, &location, &secrets, &receipt.database_path, read).await
        }
        Ok(_) => Ok(()),
        Err(error) => Err(format!("import: {error:?}")),
    };
    std::fs::remove_dir_all(&root).expect("remove fixture");
    outcome.map(|()| left_out)
}

/// Windows cannot delete the restore workspace while one of its files is open.
#[cfg(target_os = "linux")]
fn has_open_file_in(directory: &std::path::Path) -> bool {
    std::fs::read_dir("/proc/self/fd")
        .expect("open files")
        .flatten()
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .any(|path| path.starts_with(directory))
}

#[cfg(not(target_os = "linux"))]
fn has_open_file_in(_: &std::path::Path) -> bool {
    false
}

async fn export_and_restore(
    root: &std::path::Path,
    location: &AppDatabaseLocation,
    secrets: &InMemorySecretStore,
    database_path: &std::path::Path,
    read: &dyn Fn(&lettuce_database::Database, &std::path::Path),
) -> Result<(), String> {
    let media_root = root.join("platform-v2/media-blobs");
    let media = lettuce_media::LocalSyncMediaStore::open(
        &media_root,
        lettuce_database::Database::open(database_path).expect("blobs"),
        lettuce_database::Database::open(database_path).expect("assets"),
    )
    .expect("media");
    let export = crate::AppBackend::open(database_path, TimestampMillis::new(1_700_000_000_200))
        .expect("backend")
        .provider_backup(secrets, &media)
        .export("1.0", TimestampMillis::new(1_700_000_000_300), "password")
        .await
        .map_err(|error| format!("export: {error:?}"))?;
    drop(media);
    let workspace = root.join("workspace");
    let left_open = std::sync::atomic::AtomicBool::new(false);
    let receipt = crate::BackupRestoreCoordinator::new(location, &workspace, &media_root, secrets)
        .restore_controlled(
            OperationId::new(),
            std::io::Cursor::new(export.output),
            "password",
            TimestampMillis::new(1_700_000_000_400),
            &|stage, database| {
                if stage == "switch" && database.is_some() {
                    left_open.store(has_open_file_in(&workspace), Ordering::Relaxed);
                }
                Ok(())
            },
        )
        .await
        .map_err(|error| format!("backup restore: {error:?}"))?;
    read(
        &lettuce_database::Database::open(&receipt.database_path).expect("round trip"),
        &receipt.database_path,
    );
    if left_open.load(Ordering::Relaxed) {
        return Err("the restore workspace is still open at the switch".to_owned());
    }
    Ok(())
}

#[derive(Clone, Debug)]
enum Step {
    Key(String),
    Index(usize),
    Text,
}

fn paths(value: &Value, path: &mut Vec<Step>, found: &mut Vec<Vec<Step>>) {
    if !path.is_empty() {
        found.push(path.clone());
    }
    let mut visit = |step: Step, value: &Value| {
        path.push(step);
        paths(value, path, found);
        path.pop();
    };
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                visit(Step::Key(key.clone()), value);
            }
        }
        Value::Array(items) if items.iter().all(Value::is_number) => {}
        Value::Array(items) => {
            for (index, value) in items.iter().enumerate() {
                visit(Step::Index(index), value);
            }
        }
        Value::String(text) => {
            if let Ok(value) = serde_json::from_str::<Value>(text)
                && (value.is_array() || value.is_object())
            {
                visit(Step::Text, &value);
                found.pop_if(|path| matches!(path.last(), Some(Step::Text)));
            }
        }
        _ => {}
    }
}

fn edit(value: &mut Value, path: &[Step], change: &dyn Fn(&mut Value)) {
    match path.split_first() {
        None => change(value),
        Some((Step::Key(key), rest)) => edit(&mut value[key.as_str()], rest, change),
        Some((Step::Index(index), rest)) => edit(&mut value[*index], rest, change),
        Some((Step::Text, rest)) => {
            let mut inner =
                serde_json::from_str(value.as_str().expect("json text")).expect("json text");
            edit(&mut inner, rest, change);
            *value = inner.to_string().into();
        }
    }
}

fn damages() -> Vec<Value> {
    vec![
        Value::Null,
        "".into(),
        "   ".into(),
        "nonsense \u{0}\u{202e}\u{fffd} {[".into(),
        "[null,{},[[]],\"\",-1]".into(),
        "{\"id\":null,\"version\":\"x\"}".into(),
        "null".into(),
        id(9999).into(),
        id(3).to_uppercase().into(),
        "x".repeat(70_000).into(),
        0.into(),
        (-1).into(),
        i64::MAX.into(),
        i64::MIN.into(),
        1.5e300.into(),
        true.into(),
        json!([]),
        json!([null, 1, "a", {}]),
        json!({}),
        json!({"id": 5}),
    ]
}

struct Case {
    label: String,
    documents: Vec<(Kind, Value)>,
}

fn set(documents: &mut [(Kind, Value)], kind: Kind, path: &str, value: impl Into<Value>) {
    let document = documents
        .iter_mut()
        .find(|(known, _)| *known == kind)
        .expect("document");
    *document.1.pointer_mut(path).expect("path") = value.into();
}

/// Links that point at the wrong record, which no single value gives away.
fn tangled() -> Vec<Case> {
    type Edit = fn(&mut Vec<(Kind, Value)>);
    let edits: [(&str, Edit); 18] = [
        ("every name is far too long", |documents| {
            for (kind, value) in documents {
                for row in value.as_array_mut().into_iter().flatten() {
                    if *kind != Kind::Models && row.get("name").is_some_and(Value::is_string) {
                        row["name"] = "\u{e9}".repeat(40_000).into();
                    }
                    for key in ["title", "label", "nickname", "display_name"] {
                        if row.get(key).is_some_and(Value::is_string) {
                            row[key] = "\u{e9}".repeat(40_000).into();
                        }
                    }
                }
            }
        }),
        ("message is its own parent", |documents| {
            set(
                documents,
                Kind::Sessions,
                "/0/messages/0/parent_message_id",
                id(40_000),
            );
        }),
        ("messages are each other's parent", |documents| {
            set(
                documents,
                Kind::Sessions,
                "/0/messages/0/parent_message_id",
                id(40_001),
            );
        }),
        ("group messages are each other's parent", |documents| {
            set(
                documents,
                Kind::GroupSessions,
                "/0/messages/0/parent_message_id",
                id(42_001),
            );
        }),
        ("parent is in another chat", |documents| {
            set(
                documents,
                Kind::Sessions,
                "/0/messages/1/parent_message_id",
                id(41_000),
            );
        }),
        ("chats share message ids", |documents| {
            let messages = documents[14].1[0]["messages"].clone();
            set(documents, Kind::Sessions, "/1/messages", messages);
        }),
        ("group chats share message ids", |documents| {
            set(
                documents,
                Kind::GroupSessions,
                "/1/messages/0/id",
                id(42_000),
            );
        }),
        ("chats branch from each other", |documents| {
            set(documents, Kind::Sessions, "/0/parent_session_id", id(41));
            set(documents, Kind::Sessions, "/1/parent_session_id", id(40));
            set(
                documents,
                Kind::Sessions,
                "/0/branched_from_message_id",
                id(41_001),
            );
            set(
                documents,
                Kind::Sessions,
                "/1/branched_from_message_id",
                id(40_001),
            );
        }),
        ("a group chat branches from itself", |documents| {
            set(
                documents,
                Kind::GroupSessions,
                "/0/parent_session_id",
                id(42),
            );
            set(
                documents,
                Kind::GroupSessions,
                "/0/branched_from_message_id",
                id(42_001),
            );
        }),
        ("the reply comes before the question", |documents| {
            let messages = documents[14].1[0]["messages"]
                .as_array_mut()
                .expect("messages");
            messages.reverse();
            messages[0]["created_at"] = 1.into();
            messages[1]["created_at"] = 99.into();
        }),
        ("only a reply is left", |documents| {
            documents[14].1[0]["messages"]
                .as_array_mut()
                .expect("messages")
                .remove(0);
            documents[19].1[0]["messages"]
                .as_array_mut()
                .expect("messages")
                .remove(0);
        }),
        ("the message takes the variant's id", |documents| {
            set(
                documents,
                Kind::Sessions,
                "/0/messages/1/variants/0/id",
                id(40_001),
            );
        }),
        ("the characters are gone", |documents| {
            set(documents, Kind::Characters, "", json!([]));
        }),
        ("the models and providers are gone", |documents| {
            set(documents, Kind::Models, "", json!([]));
            set(documents, Kind::ProviderCredentials, "", json!([]));
        }),
        ("the group lists nobody", |documents| {
            set(documents, Kind::GroupCharacters, "/0/character_ids", "[]");
            set(documents, Kind::GroupSessions, "/0/character_ids", "[]");
        }),
        ("the group lists a member twice", |documents| {
            let members = text(&json!([id(3), id(3), id(4)]));
            set(
                documents,
                Kind::GroupCharacters,
                "/0/character_ids",
                members.clone(),
            );
            set(documents, Kind::GroupSessions, "/0/character_ids", members);
        }),
        ("everything happened at once, long ago", |documents| {
            for (_, value) in documents {
                for row in value.as_array_mut().into_iter().flatten() {
                    for key in ["created_at", "updated_at", "timestamp"] {
                        if row.get(key).is_some() {
                            row[key] = i64::MIN.into();
                        }
                    }
                }
            }
        }),
        ("everything happens in the far future", |documents| {
            for (_, value) in documents {
                for row in value.as_array_mut().into_iter().flatten() {
                    for key in ["created_at", "updated_at", "timestamp"] {
                        if row.get(key).is_some() {
                            row[key] = i64::MAX.into();
                        }
                    }
                }
            }
        }),
    ];
    edits
        .into_iter()
        .map(|(label, edit)| {
            let mut documents = documents();
            edit(&mut documents);
            Case {
                label: label.to_owned(),
                documents,
            }
        })
        .collect()
}

fn random_below(state: &mut u64, limit: usize) -> usize {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    usize::try_from(*state % limit as u64).expect("index")
}

/// Sources with several damaged values each.
fn mixed(seed: usize, count: usize) -> Vec<Case> {
    let source = documents();
    let damages = damages();
    (seed..seed + count)
        .map(|seed| {
            let mut state = (seed as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut documents = source.clone();
            let mut label = format!("mixed {seed}:");
            for _ in 0..2 + random_below(&mut state, 8) {
                let (kind, value) = {
                    let index = random_below(&mut state, documents.len());
                    &mut documents[index]
                };
                let mut found = Vec::new();
                paths(value, &mut Vec::new(), &mut found);
                if found.is_empty() {
                    continue;
                }
                let path = &found[random_below(&mut state, found.len())];
                let damage = &damages[random_below(&mut state, damages.len())];
                edit(value, path, &|target| *target = damage.clone());
                let damage = damage.to_string().chars().take(24).collect::<String>();
                label.push_str(&format!(" {kind:?} {path:?} {damage};"));
            }
            Case { label, documents }
        })
        .collect()
}

fn cases(offset: usize, stride: usize) -> impl Iterator<Item = Case> {
    let source = documents();
    let mut plan = Vec::new();
    for (document, (_, value)) in source.iter().enumerate() {
        let mut found = Vec::new();
        paths(value, &mut Vec::new(), &mut found);
        for path in found {
            for damage in 0..=damages().len() + 1 {
                plan.push((document, path.clone(), damage));
            }
        }
        if matches!(
            source[document].0,
            Kind::Meta
                | Kind::Settings
                | Kind::ModelPricingCache
                | Kind::AsrLearning
                | Kind::ImageLoras
                | Kind::PlaygroundGenerations
                | Kind::LlmGenerationMetrics
        ) {
            for damage in 0..damages().len() {
                plan.push((document, Vec::new(), damage));
            }
        }
    }
    plan.into_iter()
        .skip(offset)
        .step_by(stride)
        .filter_map(move |(document, path, damage)| {
            let mut documents = source.clone();
            let kind = documents[document].0;
            let values = damages();
            let mut label = format!("{kind:?} {path:?} ");
            if let Some(value) = values.get(damage) {
                label.push_str(&value.to_string().chars().take(40).collect::<String>());
                edit(&mut documents[document].1, &path, &|target| {
                    *target = value.clone();
                });
            } else {
                let (last, parent) = path.split_last()?;
                let duplicate = damage > values.len();
                label.push_str(if duplicate { "duplicated" } else { "removed" });
                match (last, duplicate) {
                    (Step::Key(key), false) => {
                        edit(&mut documents[document].1, parent, &|target| {
                            target.as_object_mut().expect("object").remove(key);
                        });
                    }
                    (Step::Index(index), _) => {
                        edit(&mut documents[document].1, parent, &|target| {
                            let items = target.as_array_mut().expect("array");
                            if duplicate {
                                items.push(items[*index].clone());
                            } else {
                                items.remove(*index);
                            }
                        });
                    }
                    _ => return None,
                }
            }
            Some(Case { label, documents })
        })
}

#[test]
fn an_undamaged_source_restores_whole_and_its_backup_restores_again() {
    let left_out = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(restore(inventory(&documents()), true))
        .expect("restore");
    assert_eq!(left_out, Vec::new());
}

/// Migrates the source and keeps the resulting database.
async fn migrated(
    inventory: LegacyBackupInventory,
    at: i64,
    round_trip: bool,
) -> lettuce_database::Database {
    let copy = std::env::temp_dir().join(format!("legacy-sync-{}.sqlite3", OperationId::new()));
    let target = copy.clone();
    let before_backup = std::cell::Cell::new(round_trip);
    restore_at(
        inventory,
        round_trip,
        TimestampMillis::new(at),
        &|_, path| {
            if before_backup.replace(false) {
                return;
            }
            for suffix in ["", "-wal"] {
                let file = |path: &std::path::Path| {
                    let mut name = path.as_os_str().to_owned();
                    name.push(suffix);
                    std::path::PathBuf::from(name)
                };
                if file(path).exists() {
                    std::fs::copy(file(path), file(&target)).expect("copy");
                }
            }
        },
    )
    .await
    .expect("restore");
    lettuce_database::Database::open(&copy).expect("migrated database")
}

/// Syncs until nothing is left to send and returns the kinds the user is
/// asked about.
fn sync_migrated(
    own: LegacyBackupInventory,
    peer: Option<LegacyBackupInventory>,
) -> std::collections::BTreeSet<String> {
    sync_sources(own, peer, false)
}

fn receive_fixture_media(database: &lettuce_database::Database, now: TimestampMillis) {
    use lettuce_sync::MediaSyncRepository as _;
    let root = std::env::temp_dir().join(format!("legacy-sync-media-{}", OperationId::new()));
    let media =
        lettuce_media::LocalSyncMediaStore::open(&root, database, database).expect("media store");
    for asset in database.pending_media(None).expect("pending media") {
        if media.receive_offset(&asset).expect("offset") == 0 {
            media.append_sync_chunk(&asset, 0, &PNG).expect("PNG");
        }
        media.finish_sync_asset(&asset, now).expect("received");
    }
    database
        .retry_deferred_changes(now)
        .expect("retry after media");
    drop(media);
    std::fs::remove_dir_all(&root).expect("remove fixture media");
}

/// Backs the database up and restores the backup on a fresh device.
pub(crate) fn assert_restorable(database: &lettuce_database::Database) {
    valid_backup(database);
    let root = std::env::temp_dir().join(format!("restorable-{}", OperationId::new()));
    std::fs::create_dir_all(&root).expect("fixture root");
    std::thread::scope(|scope| {
        scope.spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(restore_elsewhere(database, &root));
        });
    });
    std::fs::remove_dir_all(&root).expect("remove fixture");
}

async fn restore_elsewhere(database: &lettuce_database::Database, root: &std::path::Path) {
    let authority = FilesystemAuthority::new(&DirectorySnapshot::new(root).expect("snapshot"))
        .expect("filesystem authority");
    let location = AppDatabaseLocation::new(root.join("private-persistent-v2"), &authority)
        .expect("database location");
    let secrets = InMemorySecretStore::new();
    let media_root = root.join("platform-v2/media-blobs");
    let media = lettuce_media::LocalSyncMediaStore::open(&media_root, database, database)
        .expect("media store");
    let export = crate::ProviderBackupCoordinator::new(database, &secrets, &media, database)
        .export("1.0", TimestampMillis::new(1_800_000_000_300), "password")
        .await
        .expect("backup");
    drop(media);
    crate::BackupRestoreCoordinator::new(&location, &root.join("workspace"), &media_root, &secrets)
        .restore_controlled(
            OperationId::new(),
            std::io::Cursor::new(export.output),
            "password",
            TimestampMillis::new(1_800_000_000_400),
            &|_, _| Ok(()),
        )
        .await
        .expect("restored backup");
}

fn backup_of(
    database: &lettuce_database::Database,
) -> Result<lettuce_transfer::ProviderBackupGraph, String> {
    let mut graph = lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(database)
        .map_err(|error| error.to_string())?;
    lettuce_transfer::canonicalize_and_validate(&mut graph).map_err(|error| error.to_string())?;
    Ok(graph)
}

fn valid_backup(database: &lettuce_database::Database) -> lettuce_transfer::ProviderBackupGraph {
    backup_of(database).expect("valid backup")
}

/// Fixtures that were never complete enough to back up are left alone.
pub(crate) fn can_be_backed_up(databases: &[&lettuce_database::Database]) -> bool {
    databases.iter().all(|database| backup_of(database).is_ok())
}

pub(crate) fn assert_backup_valid(database: &lettuce_database::Database) {
    valid_backup(database);
}

fn sync_sources(
    own: LegacyBackupInventory,
    peer: Option<LegacyBackupInventory>,
    round_trip: bool,
) -> std::collections::BTreeSet<String> {
    use crate::sync::sync_exchange::tests::exchange;
    use lettuce_sync::SyncConflictRepository as _;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(async {
            let own = migrated(own, 1_700_000_000_100, round_trip).await;
            let peer = match peer {
                Some(peer) => migrated(peer, 1_700_000_500_100, false).await,
                None => lettuce_database::Database::open_in_memory().expect("empty"),
            };
            for session in [100, 200, 300, 400, 500] {
                let now = TimestampMillis::new(1_700_001_000_000);
                let outcome = exchange(&own, &peer, session, now).await;
                let crate::SyncExchangeOutcome::Complete(report) = outcome else {
                    panic!("the exchange stopped: {outcome:?}");
                };
                if round_trip && session == 100 {
                    receive_fixture_media(&peer, now);
                    receive_fixture_media(&own, now);
                }
                assert!(report.sent > 0 || session != 100);
                assert!(
                    session < 400 || (report.sent, report.received) == (0, 0),
                    "the devices never settle: {report:?}"
                );
            }
            for database in [&own, &peer] {
                let usage = lettuce_usage::UsageReportRepository::read_usage_report(database)
                    .expect("usage after sync");
                assert_eq!(usage.len(), 2);
                let graph = valid_backup(database);
                if round_trip {
                    assert_eq!(graph.conversation_history.conversations.len(), 4);
                    assert!(
                        graph
                            .conversation_history
                            .conversations
                            .iter()
                            .all(|chat| chat.messages.len() == 2)
                    );
                }
                assert!(
                    database
                        .purge_notices()
                        .expect("notices")
                        .iter()
                        .all(|notice| notice.reason
                            != lettuce_database::PurgeNoticeReason::NotSynced)
                );
            }
            own.unresolved_sync_conflicts()
                .expect("conflicts")
                .into_iter()
                .map(|conflict| conflict.entity_kind)
                .collect()
        })
}

#[test]
fn a_migrated_device_syncs_to_an_empty_one() {
    sync_migrated(inventory(&documents()), None);
}

#[test]
fn devices_migrated_from_the_same_data_sync_without_conflicts() {
    let conflicts = sync_migrated(inventory(&documents()), Some(inventory(&documents())));
    assert_eq!(conflicts, std::collections::BTreeSet::new());
}

fn session_messages(documents: &mut [(Kind, Value)], session: usize) -> &mut Vec<Value> {
    documents
        .iter_mut()
        .find(|(kind, _)| *kind == Kind::Sessions)
        .expect("sessions")
        .1[session]["messages"]
        .as_array_mut()
        .expect("messages")
}

#[test]
fn devices_migrated_from_diverged_data_sync() {
    let mut diverged = documents();
    for (kind, path, value) in [
        (Kind::Characters, "/0/name", json!("Renamed")),
        (Kind::Personas, "/0/description", json!("Changed")),
        (Kind::Lorebooks, "/0/entries/0/content", json!("Changed")),
        (Kind::Models, "/0/display_name", json!("Changed")),
        (Kind::PromptTemplates, "/0/name", json!("Changed")),
        (Kind::GroupCharacters, "/0/name", json!("Changed")),
        (Kind::Sessions, "/0/messages/0/content", json!("Edited")),
        (Kind::Sessions, "/1/title", json!("Changed")),
        (Kind::GroupSessions, "/0/name", json!("Changed")),
    ] {
        set(&mut diverged, kind, path, value);
    }
    let mut own = documents();
    for (documents, number) in [(&mut own, 40_900), (&mut diverged, 40_950)] {
        let mut later = message(&id(number), "user", Some(&id(40_001)));
        later["created_at"] = 20.into();
        session_messages(documents, 0).push(later);
    }
    set(
        &mut diverged,
        Kind::Characters,
        "/0/scenes/0/variants/0/content",
        json!("In the storm"),
    );
    for (documents, content) in [(&mut own, "At the shore"), (&mut diverged, "In the storm")] {
        let mut scene = message(&id(40_800), "scene", None);
        scene["content"] = content.into();
        scene["created_at"] = 5.into();
        let messages = session_messages(documents, 0);
        messages[0]["parent_message_id"] = id(40_800).into();
        messages.insert(0, scene);
    }
    let mut peer = inventory(&diverged);
    let avatar = peer.media.remove(1);
    let mut changed = PNG.to_vec();
    changed.extend_from_slice(b"another file");
    peer.media.push(LegacyBackupMedia::from_bytes(
        avatar.root,
        avatar.relative_segments,
        Zeroizing::new(changed),
    ));
    assert_eq!(
        sync_migrated(inventory(&own), Some(peer))
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["character", "lorebook", "persona", "prompt"]
    );
}

#[test]
fn devices_sync_after_one_of_them_deleted_messages_and_chats() {
    let mut first_message = documents();
    session_messages(&mut first_message, 0).remove(0);
    let mut last_message = documents();
    session_messages(&mut last_message, 0).pop();
    let mut chat = documents();
    chat.iter_mut()
        .find(|(kind, _)| *kind == Kind::Sessions)
        .expect("sessions")
        .1
        .as_array_mut()
        .expect("list")
        .remove(1);
    std::thread::scope(|scope| {
        for peer in [first_message, last_message, chat] {
            scope.spawn(move || sync_migrated(inventory(&documents()), Some(inventory(&peer))));
        }
    });
}

#[test]
fn damaged_media_files_never_stop_a_restore() {
    let failures = std::thread::scope(|scope| {
        let damages: [Option<&[u8]>; 4] =
            [None, Some(b""), Some(b"not an image"), Some(&PNG[..20])];
        damages
            .map(|bytes| {
                scope.spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("runtime");
                    let mut failures = Vec::new();
                    for damaged in [&[0][..], &[0, 1, 2, 3]] {
                        let mut inventory = inventory(&documents());
                        inventory.media = std::mem::take(&mut inventory.media)
                            .into_iter()
                            .enumerate()
                            .filter_map(|(index, media)| {
                                if !damaged.contains(&index) {
                                    return Some(media);
                                }
                                bytes.map(|bytes| {
                                    LegacyBackupMedia::from_bytes(
                                        media.root,
                                        media.relative_segments.clone(),
                                        Zeroizing::new(bytes.to_vec()),
                                    )
                                })
                            })
                            .collect();
                        if let Err(error) = runtime.block_on(restore(inventory, true)) {
                            failures.push(format!("{bytes:?} in {damaged:?} => {error}"));
                        }
                    }
                    failures
                })
            })
            .into_iter()
            .flat_map(|worker| worker.join().expect("worker"))
            .collect::<Vec<_>>()
    });
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn branches_stay_linked_to_the_chat_they_left() {
    let mut source = documents();
    for (kind, rows) in &mut source {
        if !matches!(kind, Kind::Sessions | Kind::GroupSessions) {
            continue;
        }
        for (index, row) in rows.as_array_mut().expect("chats").iter_mut().enumerate() {
            let messages = row["messages"].as_array_mut().expect("messages");
            let mut earlier = messages[1].clone();
            earlier["id"] =
                id(50000 + index as u128 + if *kind == Kind::Sessions { 0 } else { 2 }).into();
            earlier["variants"] = json!([]);
            earlier["selected_variant_id"] = Value::Null;
            if *kind == Kind::Sessions {
                earlier["content"] = "Earlier reply".into();
            }
            messages.insert(1, earlier);
        }
    }
    let scope = lettuce_transfer::LegacyIdScope::new();
    let read = |database: &lettuce_database::Database, _: &std::path::Path| {
        for (chat, parent) in [(40, None), (41, Some(40)), (42, None), (43, Some(42))] {
            let conversation = lettuce_conversations::ConversationReader::get(
                database,
                scope
                    .source("conversation", &id(chat))
                    .to_string()
                    .parse()
                    .expect("id"),
            )
            .expect("conversation")
            .conversation;
            assert_eq!(
                conversation.origin_conversation_id.map(|id| id.as_uuid()),
                parent.map(|parent| scope.source("conversation", &id(parent)))
            );
            assert_eq!(
                conversation.origin_message_id.map(|id| id.as_uuid()),
                parent.map(|parent: u128| scope.source("message", &id(parent * 1000 + 1)))
            );
        }
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(restore_and_read(inventory(&source), true, &read))
        .expect("restore");
}

#[test]
fn clocks_going_back_keep_the_records_and_the_chats_that_use_them() {
    let mut source = documents();
    for (kind, rows) in &mut source {
        match kind {
            Kind::Settings => rows["updated_at"] = 0.into(),
            Kind::Personas
            | Kind::Characters
            | Kind::GroupCharacters
            | Kind::Sessions
            | Kind::GroupSessions
            | Kind::Lorebooks
            | Kind::AudioProviders
            | Kind::UserVoices
            | Kind::PromptTemplates
            | Kind::Secrets => rows[0]["updated_at"] = 0.into(),
            _ => {}
        }
    }
    set(&mut source, Kind::Lorebooks, "/0/entries/0/updated_at", 0);
    let plan =
        lettuce_transfer::plan_legacy_backup_compatibility(inventory(&source)).expect("clock skew");
    let authored = plan.authored_plan();
    let config = &authored.configuration;
    for time in [
        authored.personas.personas[0].updated_at,
        authored.characters[0].updated_at,
        authored.groups[0].updated_at,
        authored.lorebooks.lorebooks[0].updated_at,
        authored.lorebooks.lorebooks[0].entries[0].updated_at,
        config.settings.updated_at,
        config.prompts.prompts[0].updated_at,
        config.audio_providers[0].updated_at,
        config.user_voices[0].updated_at,
    ] {
        assert_eq!(time.get(), 1);
    }
    assert_eq!(config.secrets.len(), 3);
    assert_eq!(plan.direct_sessions().sessions[0].updated_at, 1);
    assert_eq!(plan.group_sessions().sessions[0].updated_at, 1);
    assert_eq!(plan.direct_sessions().sessions[0].messages.len(), 2);
    assert_eq!(plan.group_sessions().sessions[0].messages.len(), 2);
}

#[test]
fn migrated_group_overrides_still_control_live_chat_settings() {
    use lettuce_conversations::{MemoryModeSnapshot, SettingProvenance};
    let mut source = documents();
    set(
        &mut source,
        Kind::GroupSessions,
        "/0/config_overrides",
        text(&json!({"version": 1, "memoryType": "dynamic", "speakerSelectionMethod": "llm"})),
    );
    let read = |database: &lettuce_database::Database, _: &std::path::Path| {
        let graph = valid_backup(database);
        let chat = |value| {
            let key = lettuce_transfer::LegacyIdScope::new().source("conversation", &id(value));
            &graph
                .conversation_history
                .conversations
                .iter()
                .find(|chat| chat.aggregate.conversation.id.as_uuid() == key)
                .expect("group chat")
                .aggregate
                .conversation
        };
        let mode = |value| {
            crate::generation::live_sources::live_memory(database, chat(value), &Default::default())
                .expect("live settings")
                .expect("memory")
                .mode
        };
        assert_eq!(mode(43), MemoryModeSnapshot::Manual);
        assert_eq!(mode(42), MemoryModeSnapshot::Dynamic);
        let own = chat(42).current_settings.as_ref().expect("overrides");
        assert_eq!(
            own.speaker_selection_provenance,
            SettingProvenance::CurrentOverride
        );
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(restore_and_read(inventory(&source), true, &read))
        .expect("restore");
}

#[test]
fn migrated_group_overrides_keep_member_models_when_config_is_missing() {
    let mut source = documents();
    set(
        &mut source,
        Kind::GroupSessions,
        "/0/config_overrides",
        Value::Null,
    );
    let plan =
        lettuce_transfer::plan_legacy_backup_compatibility(inventory(&source)).expect("plan");
    let chat = &plan.group_sessions().sessions[0];
    assert_eq!(chat.character_model_overrides.get(&id(3)), Some(&id(2)));
}

#[test]
fn a_chat_from_before_group_overrides_keeps_its_own_members() {
    let mut source = documents();
    set(
        &mut source,
        Kind::GroupSessions,
        "/0/config_overrides",
        Value::Null,
    );
    set(
        &mut source,
        Kind::GroupSessions,
        "/0/character_ids",
        text(&json!([id(4)])),
    );
    set(
        &mut source,
        Kind::GroupSessions,
        "/0/persona_id",
        Value::Null,
    );
    let plan =
        lettuce_transfer::plan_legacy_backup_compatibility(inventory(&source)).expect("plan");
    let chat = &plan.group_sessions().sessions[0];
    assert_eq!(chat.member_source_ids, [id(4)]);
    assert!(chat.persona_disabled);
}

#[test]
fn chats_of_the_same_missing_group_stay_in_one_group() {
    let mut source = documents();
    set(&mut source, Kind::GroupCharacters, "", json!([]));
    let plan =
        lettuce_transfer::plan_legacy_backup_compatibility(inventory(&source)).expect("plan");
    assert_eq!(plan.authored_plan().groups.len(), 1);
    assert!(
        plan.group_sessions()
            .sessions
            .iter()
            .all(|chat| chat.group_source_id == Some(id(6)))
    );
}

#[test]
fn a_device_that_received_chats_without_their_cleared_usage_can_be_backed_up() {
    use crate::sync::sync_exchange::tests::exchange;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(async {
            let own = migrated(inventory(&documents()), 1_700_000_000_100, false).await;
            let now = TimestampMillis::new(1_700_001_000_000);
            let cleared = own
                .commit_api_operation::<u64, lettuce_database::ApiOperationError>(
                    "usage_clear_before",
                    "clear",
                    "all",
                    now,
                    |transaction| transaction.clear_usage_before(now),
                )
                .expect("cleared");
            assert!(cleared > 0);
            let migrated_peer = migrated(inventory(&documents()), 1_700_000_500_100, false).await;
            for peer in [
                lettuce_database::Database::open_in_memory().expect("empty"),
                migrated_peer,
            ] {
                for session in [100, 200, 300, 400] {
                    let outcome = exchange(&own, &peer, session, now).await;
                    let crate::SyncExchangeOutcome::Complete(report) = outcome else {
                        panic!("the exchange stopped: {outcome:?}");
                    };
                    assert!(session < 400 || (report.sent, report.received) == (0, 0));
                    if session == 100 {
                        receive_fixture_media(&peer, now);
                    }
                }
                for database in [&own, &peer] {
                    let graph = valid_backup(database);
                    assert_eq!(graph.conversation_history.conversations.len(), 4);
                }
            }
        });
}

#[test]
fn chats_whose_image_files_are_not_here_can_be_backed_up() {
    use crate::sync::sync_exchange::tests::exchange;
    let (own, peer) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(async {
            let own = migrated(inventory(&documents()), 1_700_000_000_100, false).await;
            let peer = lettuce_database::Database::open_in_memory().expect("empty");
            let now = TimestampMillis::new(1_700_001_000_000);
            exchange(&own, &peer, 100, now).await;
            (own, peer)
        });
    for (name, database) in [("files lost", &own), ("files on their way", &peer)] {
        eprintln!("{name}");
        assert_restorable(database);
    }
}

fn reply_speakers(
    database: &lettuce_database::Database,
) -> std::collections::BTreeMap<String, Vec<lettuce_conversations::ParticipantSource>> {
    let graph = lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(database)
        .expect("backup graph");
    let mut speakers = std::collections::BTreeMap::new();
    for chat in &graph.conversation_history.conversations {
        for message in &chat.messages {
            if message.message.role != lettuce_conversations::MessageRole::Assistant {
                continue;
            }
            speakers.insert(
                message.message.id.to_string(),
                message
                    .message
                    .author_participant_id
                    .into_iter()
                    .chain(
                        message
                            .candidates
                            .iter()
                            .map(|candidate| candidate.author_participant_id),
                    )
                    .map(|id| {
                        chat.aggregate
                            .conversation
                            .participants
                            .iter()
                            .find(|participant| participant.id == id)
                            .expect("participant")
                            .source
                    })
                    .collect(),
            );
        }
    }
    speakers
}

#[test]
fn a_different_member_order_never_moves_replies_to_another_character() {
    use crate::sync::sync_exchange::tests::exchange;
    let own = documents();
    let mut peer = documents();
    set(
        &mut peer,
        Kind::GroupCharacters,
        "/0/character_ids",
        text(&json!([id(4), id(3)])),
    );
    let mut later = group_message(42_900, "assistant", Some(&id(42_001)));
    later["created_at"] = 30.into();
    peer.iter_mut()
        .find(|(kind, _)| *kind == Kind::GroupSessions)
        .expect("group chats")
        .1[0]["messages"]
        .as_array_mut()
        .expect("messages")
        .push(later);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(async {
            let own = migrated(inventory(&own), 1_700_000_000_100, false).await;
            let peer = migrated(inventory(&peer), 1_700_000_500_100, false).await;
            let before = [reply_speakers(&own), reply_speakers(&peer)];
            for session in [100, 200, 300, 400, 500] {
                let now = TimestampMillis::new(1_700_001_000_000);
                let outcome = exchange(&own, &peer, session, now).await;
                let crate::SyncExchangeOutcome::Complete(report) = outcome else {
                    panic!("the exchange stopped: {outcome:?}");
                };
                if session == 100 {
                    receive_fixture_media(&peer, now);
                    receive_fixture_media(&own, now);
                }
                assert!(session < 400 || (report.sent, report.received) == (0, 0));
            }
            for (database, before) in [&own, &peer].into_iter().zip(before) {
                let after = reply_speakers(database);
                for (message, speakers) in before {
                    assert_eq!(after[&message], speakers);
                }
                for speakers in after.values() {
                    assert!(speakers.windows(2).all(|pair| pair[0] == pair[1]));
                }
            }
        });
}

#[test]
fn a_group_chat_outlives_its_missing_profile_and_keeps_its_branch() {
    let mut source = documents();
    set(&mut source, Kind::GroupCharacters, "", json!([]));
    let read = |database: &lettuce_database::Database, _: &std::path::Path| {
        let scope = lettuce_transfer::LegacyIdScope::new();
        for chat in [42, 43] {
            let history = lettuce_conversations::ConversationReader::get(
                database,
                scope
                    .source("conversation", &id(chat))
                    .to_string()
                    .parse()
                    .expect("id"),
            )
            .expect("group chat");
            assert_eq!(
                history
                    .conversation
                    .origin_conversation_id
                    .map(|value| value.as_uuid()),
                (chat == 43).then(|| scope.source("conversation", &id(42)))
            );
        }
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(restore_and_read(inventory(&source), true, &read))
        .expect("restore");
}

#[test]
fn repaired_history_syncs_from_a_restored_backup() {
    let mut source = documents();
    source.retain(|(kind, _)| !matches!(kind, Kind::MemoryEmbeddings | Kind::GroupCharacters));
    for kind in [Kind::Sessions, Kind::GroupSessions] {
        set(&mut source, kind, "/0/updated_at", 0);
        set(&mut source, kind, "/0/memory_summary_token_count", -1);
        set(&mut source, kind, "/0/messages/1/content", "one\0two");
        set(
            &mut source,
            kind,
            "/0/messages/1/variants/0/content",
            "one\0two",
        );
    }
    set(
        &mut source,
        Kind::GroupSessions,
        "/0/character_ids",
        text(&json!([id(3), id(3)])),
    );
    set(&mut source, Kind::Models, "/1/id", "local-model");
    set(
        &mut source,
        Kind::UsageRecords,
        "/0/model_id",
        "local-model",
    );
    set(&mut source, Kind::UsageRecords, "/0/timestamp", -20);
    set(
        &mut source,
        Kind::UsageRecords,
        "/0/metadata",
        json!([{"key":"api_cost","value":"inf"}]),
    );
    set(&mut source, Kind::UserVoices, "/0/name", " Calm ");
    sync_sources(inventory(&source), None, true);
    assert!(sync_sources(inventory(&source), Some(inventory(&source)), true).is_empty());
    sync_sources(inventory(&source), Some(inventory(&documents())), true);
}

#[test]
fn group_import_keeps_one_member_repeated_members_and_their_messages() {
    let mut source = documents();
    set(
        &mut source,
        Kind::GroupCharacters,
        "/0/character_ids",
        text(&json!([id(3), id(3)])),
    );
    set(
        &mut source,
        Kind::GroupSessions,
        "/1/config_overrides",
        text(&json!({
            "version": 1, "characterIds": [id(4), id(3), id(4)], "lorebookIds": [id(20), id(20)]
        })),
    );
    for kind in [Kind::Sessions, Kind::GroupSessions] {
        set(&mut source, kind, "/0/memory_progress_step", -1);
        set(&mut source, kind, "/0/memory_summary_token_count", -1);
    }
    set(
        &mut source,
        Kind::Sessions,
        "/0/lorebook_ids_override",
        text(&json!(["", id(20), id(20)])),
    );
    let plan =
        lettuce_transfer::plan_legacy_backup_compatibility(inventory(&source)).expect("plan");
    let groups = &plan.group_sessions().sessions;
    assert_eq!(groups[0].member_source_ids, [id(3)]);
    assert_eq!(groups[1].member_source_ids, [id(4), id(3)]);
    assert_eq!(groups[1].lorebook_source_ids, [id(20)]);
    assert_eq!(groups[0].memory_progress_step, None);
    assert_eq!(groups[0].memory_summary_token_count, 0);
    let direct = &plan.direct_sessions().sessions[0];
    assert_eq!(direct.lorebook_source_ids_override, Some(vec![id(20)]));
    assert_eq!(direct.memory_progress_step, None);
    assert_eq!(direct.memory_summary_token_count, 0);
    assert_eq!(
        direct.memory_summary.as_deref(),
        Some("They met at the lighthouse.")
    );
    let read = |database: &lettuce_database::Database, _: &std::path::Path| {
        let graph = lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(database)
            .expect("backup graph");
        assert_eq!(graph.conversation_history.conversations.len(), 4);
        for chat in &graph.conversation_history.conversations {
            assert_eq!(chat.messages.len(), 2);
        }
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(restore_and_read(inventory(&source), true, &read))
        .expect("restore");
}

#[test]
fn removing_the_last_member_keeps_the_users_messages() {
    let mut source = documents();
    set(&mut source, Kind::GroupCharacters, "/0/character_ids", "[]");
    set(
        &mut source,
        Kind::GroupSessions,
        "/0/messages",
        json!([group_message(42000, "user", None)]),
    );
    set(
        &mut source,
        Kind::GroupSessions,
        "/0/participation",
        json!([]),
    );
    let read = |database: &lettuce_database::Database, _: &std::path::Path| {
        let graph = lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(database)
            .expect("backup graph");
        let chat = graph
            .conversation_history
            .conversations
            .iter()
            .find(|chat| {
                chat.aggregate.conversation.id.as_uuid()
                    == lettuce_transfer::LegacyIdScope::new().source("conversation", &id(42))
            })
            .expect("group");
        assert_eq!(chat.messages.len(), 1);
        let speaker = &chat.aggregate.conversation.participants[1];
        assert!(!speaker.enabled);
        assert!(speaker.muted);
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(restore_and_read(inventory(&source), true, &read))
        .expect("restore");
}

#[test]
fn chats_from_before_mode_and_group_overrides_keep_their_messages() {
    let mut source = documents();
    for (kind, rows) in &mut source {
        if !matches!(kind, Kind::Sessions | Kind::GroupSessions) {
            continue;
        }
        let row = rows[0].as_object_mut().expect("chat");
        for field in [
            "mode",
            "persona_disabled",
            "memory_summary_token_count",
            "config_overrides",
            "character_model_overrides",
            "muted_character_ids",
            "lorebook_ids",
            "disable_character_lorebooks",
            "chat_type",
        ] {
            row.remove(field);
        }
        let message = row["messages"][1].as_object_mut().expect("reply");
        for field in [
            "visible_in_chat",
            "scene_edited",
            "attachments",
            "used_lorebook_entries",
            "memory_refs",
        ] {
            message.remove(field);
        }
        message["variants"][0]
            .as_object_mut()
            .expect("swipe")
            .remove("attachments");
    }
    let plan = lettuce_transfer::plan_legacy_backup_compatibility(inventory(&source))
        .expect("earlier archive");
    let direct = &plan.direct_sessions().sessions[0];
    assert_eq!(direct.mode, "roleplay");
    assert_eq!(direct.messages.len(), 2);
    assert!(!direct.messages[1].scene_edited);
    let group = &plan.group_sessions().sessions[0];
    assert_eq!(
        serde_json::from_str::<Value>(&group.config_overrides_json).expect("overrides")["version"],
        1
    );
    assert_eq!(group.messages.len(), 2);
    assert_eq!(group.messages[1].variants.len(), 1);
}

#[test]
fn imported_swipes_and_messages_keep_the_text_around_a_nul() {
    let mut source = documents();
    for kind in [Kind::Sessions, Kind::GroupSessions] {
        set(&mut source, kind, "/0/messages/1/content", "one\0two");
        set(
            &mut source,
            kind,
            "/0/messages/1/variants/0/content",
            "one\0two",
        );
    }
    let plan =
        lettuce_transfer::plan_legacy_backup_compatibility(inventory(&source)).expect("plan");
    let direct = &plan.direct_sessions().sessions[0].messages[1];
    let group = &plan.group_sessions().sessions[0].messages[1];
    for content in [
        &direct.content,
        &direct.variants[0].content,
        &group.content,
        &group.variants[0].content,
    ] {
        assert_eq!(content, "one\u{fffd}two");
    }
}

#[test]
fn long_audio_labels_keep_the_provider_and_its_voices() {
    let mut source = documents();
    let limit = lettuce_types::limits::MAX_LABEL_BYTES;
    set(
        &mut source,
        Kind::AudioProviders,
        "/0/label",
        format!(" a\0{}é", "a".repeat(limit - 5)),
    );
    set(&mut source, Kind::UserVoices, "/0/name", "  Calm  ");
    let read = |database: &lettuce_database::Database, _: &std::path::Path| {
        let graph = lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(database)
            .expect("backup graph");
        assert_eq!(graph.audio_providers[0].label.len(), limit - 1);
        assert!(graph.audio_providers[0].label.starts_with("a\u{fffd}"));
        assert!(graph.audio_providers[0].api_key_ref.is_some());
        assert_eq!(
            graph.user_voices[0].provider_id,
            graph.audio_providers[0].id
        );
        assert_eq!(graph.user_voices[0].name, "Calm");
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(restore_and_read(inventory(&source), true, &read))
        .expect("restore");
}

#[test]
fn historical_model_links_survive_a_second_restore() {
    let mut source = documents();
    for (kind, path) in [
        (Kind::Settings, "/default_model_id"),
        (Kind::Models, "/1/id"),
        (Kind::UsageRecords, "/0/model_id"),
        (Kind::PlaygroundGenerations, "/0/model_id"),
    ] {
        set(&mut source, kind, path, "local-model");
    }
    for (kind, path) in [
        (Kind::Settings, "/default_provider_credential_id"),
        (Kind::ProviderCredentials, "/1/id"),
        (Kind::Models, "/1/provider_credential_id"),
    ] {
        set(&mut source, kind, path, "local-provider");
    }
    set(
        &mut source,
        Kind::Settings,
        "/advanced_settings",
        json!({"summarisationModelId": "local-model"}),
    );
    let plan =
        lettuce_transfer::plan_legacy_backup_compatibility(inventory(&source)).expect("selections");
    let config = &plan.authored_plan().configuration;
    assert_eq!(
        config.settings.default_provider_account_id,
        Some(
            config
                .provider_models
                .provider_accounts
                .iter()
                .find(|account| account.label == "Custom")
                .expect("provider")
                .id
        )
    );
    set(&mut source, Kind::Models, "/1/created_at", -1);
    set(&mut source, Kind::UsageRecords, "/0/timestamp", -5);
    let personas = source
        .iter_mut()
        .find(|(kind, _)| *kind == Kind::Personas)
        .expect("personas")
        .1
        .as_array_mut()
        .expect("list");
    personas.push(json!({"id": id(11), "title": "Author", "description": "Writer", "is_default":true, "created_at": 1, "updated_at": 1}));
    let read = |database: &lettuce_database::Database, _: &std::path::Path| {
        let graph = lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(database)
            .expect("backup graph");
        let model = graph
            .profiles
            .iter()
            .find(|model| model.external_model_id == "local")
            .expect("historical model");
        assert_eq!(model.created_at.get(), -1);
        assert_eq!(graph.selections.default_model_profile_id, Some(model.id));
        assert_eq!(
            graph.selections.dynamic_memory_model_profile_id,
            Some(model.id)
        );
        let usage =
            lettuce_usage::UsageReportRepository::read_usage_report(database).expect("usage");
        assert_eq!(usage[0].timestamp, -5);
        assert_eq!(usage[0].model_id, Some(model.id.to_string()));
        assert_eq!(
            lettuce_transfer::backup_sql_text(
                &graph.playground_history.entries[0],
                "model_profile_id"
            ),
            Some(model.id.to_string().as_str())
        );
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(restore_and_read(inventory(&source), true, &read))
        .expect("restore");
}

fn setting(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[test]
fn one_damaged_value_never_stops_a_restore() {
    let stride = setting("LEGACY_DAMAGE_STRIDE", 2999);
    let offset = setting("LEGACY_DAMAGE_OFFSET", 0);
    assert_every_case_restores(&cases(offset, stride).collect::<Vec<_>>());
}

#[test]
fn several_damaged_values_never_stop_a_restore() {
    let offset = setting("LEGACY_DAMAGE_OFFSET", 0);
    assert_every_case_restores(&mixed(offset, setting("LEGACY_DAMAGE_MIXED", 8)));
}

#[test]
fn tangled_links_never_stop_a_restore() {
    assert_every_case_restores(&tangled());
}

fn assert_every_case_restores(cases: &[Case]) {
    let workers = setting("LEGACY_DAMAGE_WORKERS", 2);
    let plan_only = std::env::var("LEGACY_DAMAGE_PLAN_ONLY").is_ok();
    let round_trip = std::env::var("LEGACY_DAMAGE_ROUND_TRIP").is_ok();
    let next = AtomicUsize::new(0);
    let failures = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");
                while let Some(case) = cases.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let inventory = inventory(&case.documents);
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        if plan_only {
                            lettuce_transfer::plan_legacy_backup_recovering(|| {
                                Ok::<_, lettuce_transfer::LegacyBackupCompatibilityError>(
                                    inventory.clone(),
                                )
                            })
                            .map(|_| ())
                            .map_err(|error| format!("plan: {error:?}"))
                        } else {
                            runtime.block_on(restore(inventory, round_trip)).map(|_| ())
                        }
                    }))
                    .unwrap_or_else(|_| Err("panicked".to_owned()));
                    if let Err(error) = outcome {
                        let failure = format!("{} => {error}", case.label);
                        eprintln!("{failure}");
                        failures.lock().expect("failures").push(failure);
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().expect("failures");
    assert!(
        failures.is_empty(),
        "{} of {} failed\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}
