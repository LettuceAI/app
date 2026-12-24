use lettuce_transfer::{
    BackupLorebookBindings, LegacyBackupCharacterCandidate, LegacyCharacterMaterializationRequest,
    LegacyImportAdmission, LegacyImportPlan, LegacyImportRepository, LegacyImportRepositoryError,
    LegacyImportStageReceipt,
};
use lettuce_types::{CharacterId, TimestampMillis};

#[derive(Debug)]
pub struct LegacyCharacterImportCoordinator<'a, R: ?Sized> {
    repository: &'a R,
}

impl<'a, R: LegacyImportRepository + ?Sized> LegacyCharacterImportCoordinator<'a, R> {
    #[must_use]
    pub const fn new(repository: &'a R) -> Self {
        Self { repository }
    }

    /// Writes the planned legacy characters of an admitted run once its
    /// persona, lorebook, media, provider and prompt stages completed.
    pub fn execute(
        &self,
        admission: &LegacyImportAdmission,
        plan: &LegacyImportPlan,
        characters: &[LegacyBackupCharacterCandidate],
        character_lorebooks: &[BackupLorebookBindings<CharacterId>],
        completed_at: TimestampMillis,
    ) -> Result<LegacyImportStageReceipt, LegacyImportRepositoryError> {
        let plan_fingerprint = crate::legacy::legacy_import::plan_fingerprint(plan);
        if plan_fingerprint != admission.plan_fingerprint {
            return Err(LegacyImportRepositoryError::Conflict);
        }
        let source_fingerprint = plan
            .source_fingerprint
            .clone()
            .ok_or(LegacyImportRepositoryError::InvalidInput)?;
        self.repository
            .materialize_characters(LegacyCharacterMaterializationRequest {
                run_id: admission.run_id,
                plan_fingerprint,
                source_fingerprint,
                media: plan.media.clone(),
                characters: characters.to_vec(),
                character_lorebooks: character_lorebooks.to_vec(),
                completed_at,
            })
    }

    pub fn execute_database_import(
        &self,
        admission: &LegacyImportAdmission,
        import: &crate::LegacyDatabaseImportPlan,
        completed_at: TimestampMillis,
    ) -> Result<LegacyImportStageReceipt, LegacyImportRepositoryError> {
        let authored = import.compatibility.authored_plan();
        self.execute(
            admission,
            &import.plan,
            &authored.characters,
            &authored.character_lorebooks,
            completed_at,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use lettuce_characters::{
        CardStyle, CharacterProfile, CharacterProvenance, CharacterRepository, ChatAppearanceV1,
        GradientSource, GroupMember, GroupRepository, InteractionMode, LifecycleStatus,
        MemoryPolicy, SceneDocumentV1, ScenePart, Selection, SpeakerSelection, StarterMessage,
        StarterRole,
    };
    use lettuce_companions::CompanionSoulConfig;
    use lettuce_context::{
        CharacterLorebookBindingRepository, GroupLorebookBindingRepository, LorebookBinding,
        PromptEntryDraft, PromptEntryPosition, PromptEntryRole, PromptPurpose,
    };
    use lettuce_settings::InMemorySecretStore;
    use lettuce_transfer::LegacyBackupGroupCandidate;
    use lettuce_transfer::{
        LegacyAsrPlan, LegacyBackupCharacterDefaults, LegacyBackupCharacterMedia,
        LegacyBackupCharacterPresentation, LegacyBackupSceneCandidate,
        LegacyBackupSceneVariantCandidate, LegacyBackupStarterCandidate, LegacyDatabaseInventory,
        LegacyImportAssignment, LegacyLorebookCandidate, LegacyLorebookDetectionPolicy,
        LegacyLorebookPlan, LegacyMediaPlan, LegacyPersonaPlan, LegacyPromptCandidate,
        LegacyPromptEntryCandidate, LegacyPromptPlan, LegacyProviderModelPlan,
    };
    use lettuce_types::{
        ContentHash, ConversationStarterId, GroupId, LegacyImportRunId, LorebookId, Revision,
        SceneId, SceneVariantId, StarterMessageId,
    };

    use super::*;
    use crate::AppBackend;

    fn scene_text(text: &str) -> SceneDocumentV1 {
        SceneDocumentV1::new(vec![ScenePart::Text { text: text.into() }]).expect("scene text")
    }

    #[tokio::test]
    async fn legacy_characters_and_groups_materialize_with_remapped_references_and_replay() {
        let path = std::env::temp_dir().join(format!(
            "lettuce-app-legacy-characters-{}.sqlite3",
            LegacyImportRunId::new()
        ));
        let prompt_source = "legacy-direct-prompt".to_owned();
        let legacy_lorebook = LorebookId::new();
        let legacy_provider = lettuce_types::ProviderAccountId::new();
        let legacy_model = lettuce_types::ModelProfileId::new();
        let mut plan = LegacyImportPlan {
            provider_models: LegacyProviderModelPlan {
                skipped: Vec::new(),
                provider_accounts: vec![lettuce_transfer::LegacyProviderAccountCandidate {
                    id: legacy_provider,
                    origin: lettuce_transfer::LegacyProviderAccountOrigin::Stored,
                    secret_owner_id: lettuce_settings::SecretOwnerId::from_uuid(
                        legacy_provider.as_uuid(),
                    ),
                    provider_kind: "openai".to_owned(),
                    protocol: lettuce_models::ProviderProtocol::OpenAiCompatible,
                    label: "Primary".to_owned(),
                    endpoint: None,
                    enabled: true,
                    streaming_enabled: true,
                    allow_invalid_tls: false,
                    default_model: None,
                    config: lettuce_models::ProviderConfig::Standard,
                    pending_secrets: Vec::new(),
                    deferred_config_fields: Vec::new(),
                    created_at: TimestampMillis::new(1),
                    updated_at: TimestampMillis::new(1),
                }],
                model_profiles: vec![lettuce_transfer::LegacyModelProfileCandidate {
                    id: legacy_model,
                    provider_account_id: legacy_provider,
                    source_provider_kind: "openai".to_owned(),
                    source_provider_label: "Primary".to_owned(),
                    external_model_id: "gpt-example".to_owned(),
                    display_name: "Example Chat".to_owned(),
                    kind: lettuce_models::ModelKind::Chat,
                    config: lettuce_models::ModelProfileConfig {
                        llama_cpp: Default::default(),
                        stable_diffusion: Default::default(),
                        chat_parameters: Default::default(),
                        feature_parameters: Default::default(),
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
                    prompt_template_id: None,
                    deprecated_system_prompt: None,
                    deferred_advanced_fields: Vec::new(),
                    created_at: TimestampMillis::new(1),
                }],
                default_provider_account_id: Some(legacy_provider),
                default_model_profile_id: Some(legacy_model),
            },
            prompts: LegacyPromptPlan {
                skipped: Vec::new(),
                prompts: vec![LegacyPromptCandidate {
                    source_id: prompt_source.clone(),
                    name: "Imported Direct Prompt".to_owned(),
                    purpose: PromptPurpose::DirectChat,
                    entries: vec![LegacyPromptEntryCandidate {
                        source_id: "system-entry".to_owned(),
                        draft: PromptEntryDraft {
                            built_in_entry_key: None,
                            name: "System".to_owned(),
                            role: PromptEntryRole::System,
                            content: "Stay in character".to_owned(),
                            enabled: true,
                            injection_position: PromptEntryPosition::Relative,
                            depth: 0,
                            conditional_min_messages: None,
                            interval_turns: None,
                            system_prompt: true,
                            conditions: None,
                            payload: None,
                        },
                    }],
                    condense: false,
                    created_at: TimestampMillis::new(2),
                    updated_at: TimestampMillis::new(2),
                }]
                .into_iter()
                .chain(
                    [
                        ("legacy-group-talk", PromptPurpose::GroupChatRoleplay),
                        ("legacy-group-play", PromptPurpose::GroupChatRoleplay),
                    ]
                    .map(|(source_id, purpose)| LegacyPromptCandidate {
                        source_id: source_id.to_owned(),
                        name: source_id.to_owned(),
                        purpose,
                        entries: Vec::new(),
                        condense: false,
                        created_at: TimestampMillis::new(2),
                        updated_at: TimestampMillis::new(2),
                    }),
                )
                .collect(),
                default_prompt_source_id: None,
                deprecated_system_prompt: None,
            },
            personas: LegacyPersonaPlan {
                skipped: Vec::new(),
                personas: Vec::new(),
                default_persona_id: None,
            },
            lorebooks: LegacyLorebookPlan {
                skipped: Vec::new(),
                lorebooks: vec![LegacyLorebookCandidate {
                    id: legacy_lorebook,
                    name: "World".to_owned(),
                    avatar: None,
                    detection_policy: LegacyLorebookDetectionPolicy::RecentMessageWindow,
                    entries: Vec::new(),
                    created_at: TimestampMillis::new(2),
                    updated_at: TimestampMillis::new(2),
                }],
            },
            asr: LegacyAsrPlan {
                vocabulary: Vec::new(),
                corrections: Vec::new(),
                ignored_suggestions: Vec::new(),
                voice_examples: Vec::new(),
            },
            media: LegacyMediaPlan {
                media: Vec::new(),
                total_bytes: 0,
                skipped: Vec::new(),
            },
            source_fingerprint: Some(ContentHash::parse("55".repeat(32)).expect("source hash")),
            later_skips: Vec::new(),
        };
        let inventory = LegacyDatabaseInventory {
            schema_version: 92,
            provider_accounts: 1,
            models: 1,
            prompts: 3,
            personas: 0,
            characters: 4,
            lorebooks: 1,
            chat_templates: 1,
            direct_conversations: 0,
            group_profiles: 1,
            group_conversations: 0,
        };
        let character_id = CharacterId::new();
        let legacy_root = path.with_extension("legacy");
        let media_root = path.with_extension("media");
        let relative_path = format!("avatars/character-{character_id}/avatar_banner.webp");
        let bytes = [
            b"\x89PNG\r\n\x1a\n".as_slice(),
            &13_u32.to_be_bytes(),
            b"IHDR",
            &2_u32.to_be_bytes(),
            &3_u32.to_be_bytes(),
            &[8, 6, 0, 0, 0],
            b"banner",
        ]
        .concat();
        fs::create_dir_all(legacy_root.join(format!("avatars/character-{character_id}")))
            .expect("legacy avatars");
        fs::write(legacy_root.join(&relative_path), &bytes).expect("banner source");
        plan.media
            .media
            .push(lettuce_transfer::LegacyMediaCandidate {
                relative_path: relative_path.clone(),
                source_locator: relative_path,
                byte_len: bytes.len() as u64,
                content_hash: ContentHash::parse(blake3::hash(&bytes).to_hex().to_string())
                    .expect("hash"),
                uses: vec![lettuce_transfer::LegacyMediaUse::CharacterBanner { character_id }],
            });
        plan.media.total_bytes = bytes.len() as u64;
        let media_store = |database_path: &std::path::Path| {
            use lettuce_platform::{DirectorySnapshot, FilesystemAuthority, ManagedRoot};
            let snapshot = DirectorySnapshot::new(&media_root).expect("snapshot");
            let authority = FilesystemAuthority::new(&snapshot).expect("authority");
            lettuce_media::LocalMediaBlobStore::new(
                authority.managed_files(),
                authority
                    .read_capability(ManagedRoot::MediaBlobs)
                    .expect("read"),
                authority
                    .write_capability(ManagedRoot::MediaBlobs)
                    .expect("write"),
                lettuce_database::Database::open(database_path).expect("blobs"),
                lettuce_database::Database::open(database_path).expect("assets"),
            )
        };
        let scene_id = SceneId::new();
        let variant_id = SceneVariantId::new();
        let starter_id = ConversationStarterId::new();
        let character = LegacyBackupCharacterCandidate {
            id: character_id,
            profile: CharacterProfile {
                name: "Mira".to_owned(),
                nickname: None,
                description: Some("A harbor pilot".to_owned()),
                definition: Some("Navigator".to_owned()),
                design_description: None,
                scenario: Some("At the harbor".to_owned()),
            },
            provenance: CharacterProvenance::default(),
            defaults: LegacyBackupCharacterDefaults {
                interaction_mode: InteractionMode::Companion,
                memory_policy: MemoryPolicy::Manual,
                model_profile_id: None,
                default_scene_id: Some(scene_id),
                default_starter_source_id: Some("template-1".to_owned()),
                direct_prompt_source_id: Some(prompt_source.clone()),
                group_conversation_prompt_source_id: Some("deleted-prompt".to_owned()),
                group_roleplay_prompt_source_id: None,
                system_prompt: Some("Retained in the legacy source".to_owned()),
                companion_soul: Some(CompanionSoulConfig::default()),
                companion_shares_memory: true,
                companion_prompt_source_id: Some(prompt_source.clone()),
                voice: None,
                voice_autoplay: true,
                time_awareness: false,
            },
            presentation: LegacyBackupCharacterPresentation {
                card_style: CardStyle::Circle,
                avatar_crop: None,
                banner_crop: None,
                disable_gradient: false,
                gradient_source: GradientSource::Base,
                custom_gradient_enabled: false,
                custom_gradient_colors: Vec::new(),
                primary_text_color: None,
                secondary_text_color: None,
                chat_appearance: ChatAppearanceV1::default(),
            },
            media: LegacyBackupCharacterMedia {
                banner: Some(lettuce_transfer::LegacyMediaReference {
                    locator: "avatar_banner.webp".into(),
                }),
                ..Default::default()
            },
            image_recommendation: None,
            active_lorebook_ids: vec![legacy_lorebook],
            scenes: vec![LegacyBackupSceneCandidate {
                id: scene_id,
                ordinal: 0,
                content: scene_text("A quiet harbor"),
                direction: None,
                background: None,
                selected_variant_id: Some(variant_id),
                variants: vec![LegacyBackupSceneVariantCandidate {
                    id: variant_id,
                    ordinal: 0,
                    content: scene_text("A rainy harbor"),
                    direction: None,
                    created_at: TimestampMillis::new(5),
                }],
                created_at: TimestampMillis::new(5),
            }],
            starters: vec![LegacyBackupStarterCandidate {
                id: starter_id,
                source_id: "template-1".to_owned(),
                name: "Opening".to_owned(),
                ordinal: 0,
                messages: vec![StarterMessage {
                    id: StarterMessageId::new(),
                    role: StarterRole::Assistant,
                    content: "Welcome aboard".to_owned(),
                }],
                scene_id: Some(scene_id),
                prompt_source_id: Some(prompt_source.clone()),
                lorebook_ids: Some(vec![legacy_lorebook]),
                created_at: TimestampMillis::new(5),
            }],
            created_at: TimestampMillis::new(5),
            updated_at: TimestampMillis::new(6),
        };
        let bindings = vec![BackupLorebookBindings {
            owner_id: character_id,
            bindings: vec![LorebookBinding {
                lorebook_id: legacy_lorebook,
                enabled: true,
                ordinal: 0,
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(5),
                updated_at: TimestampMillis::new(6),
            }],
        }];
        let second_id = CharacterId::new();
        let second_scene_id = SceneId::new();
        let second = LegacyBackupCharacterCandidate {
            id: second_id,
            defaults: LegacyBackupCharacterDefaults {
                interaction_mode: InteractionMode::Roleplay,
                default_scene_id: None,
                default_starter_source_id: None,
                group_conversation_prompt_source_id: Some("legacy-group-talk".to_owned()),
                group_roleplay_prompt_source_id: None,
                companion_soul: None,
                companion_prompt_source_id: None,
                ..character.defaults.clone()
            },
            active_lorebook_ids: Vec::new(),
            media: LegacyBackupCharacterMedia::default(),
            scenes: vec![LegacyBackupSceneCandidate {
                id: second_scene_id,
                ordinal: 0,
                content: scene_text("A night office"),
                direction: None,
                background: None,
                selected_variant_id: None,
                variants: Vec::new(),
                created_at: TimestampMillis::new(5),
            }],
            starters: Vec::new(),
            ..character.clone()
        };
        let third_id = CharacterId::new();
        let third = LegacyBackupCharacterCandidate {
            id: third_id,
            ..second.clone()
        };
        let companion_id = CharacterId::new();
        let companion_character = LegacyBackupCharacterCandidate {
            id: companion_id,
            defaults: LegacyBackupCharacterDefaults {
                interaction_mode: InteractionMode::Companion,
                companion_soul: Some(CompanionSoulConfig::default()),
                companion_prompt_source_id: None,
                ..second.defaults.clone()
            },
            ..second.clone()
        };
        let characters = vec![character.clone(), second, third, companion_character];
        let group_id = GroupId::new();
        let group_scene = SceneId::new();
        let group_variant = SceneVariantId::new();
        let group = LegacyBackupGroupCandidate {
            id: group_id,
            status: LifecycleStatus::Active,
            name: "Harbor crew".to_owned(),
            persona: Selection::Disabled,
            speaker_selection: SpeakerSelection::Director,
            memory_policy: MemoryPolicy::Manual,
            disable_character_lorebooks: false,
            group_conversation_prompt_source_id: Some("deleted-group-prompt".to_owned()),
            group_roleplay_prompt_source_id: None,
            chat_appearance: ChatAppearanceV1::default(),
            members: vec![
                GroupMember {
                    character_id: second_id,
                    ordinal: 0,
                    muted: false,
                    model_profile_override: None,
                },
                GroupMember {
                    character_id: third_id,
                    ordinal: 1,
                    muted: true,
                    model_profile_override: None,
                },
            ],
            starting_scene: Some(LegacyBackupSceneCandidate {
                id: group_scene,
                ordinal: 0,
                content: scene_text("The crew gathers"),
                direction: None,
                background: None,
                selected_variant_id: Some(group_variant),
                variants: vec![LegacyBackupSceneVariantCandidate {
                    id: group_variant,
                    ordinal: 0,
                    content: scene_text("The crew argues"),
                    direction: None,
                    created_at: TimestampMillis::new(7),
                }],
                created_at: TimestampMillis::new(7),
            }),
            background: None,
            lorebook_ids: vec![legacy_lorebook],
            created_at: TimestampMillis::new(7),
            updated_at: TimestampMillis::new(8),
        };
        let group_bindings = vec![BackupLorebookBindings {
            owner_id: group_id,
            bindings: vec![LorebookBinding {
                lorebook_id: legacy_lorebook,
                enabled: true,
                ordinal: 0,
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(7),
                updated_at: TimestampMillis::new(8),
            }],
        }];
        let run_id = LegacyImportRunId::new();
        let backend = AppBackend::open(&path, TimestampMillis::new(1)).expect("open backend");
        let admission = backend
            .legacy_import_admission()
            .admit(run_id, &inventory, &plan, TimestampMillis::new(20))
            .expect("admit import");
        let prompt_id = admission
            .assignments
            .iter()
            .find_map(|assignment| match assignment {
                LegacyImportAssignment::Prompt {
                    legacy_id,
                    destination_id,
                } if legacy_id == &prompt_source => Some(*destination_id),
                _ => None,
            })
            .expect("prompt assignment");
        let group_prompt_id = admission
            .assignments
            .iter()
            .find_map(|assignment| match assignment {
                LegacyImportAssignment::Prompt {
                    legacy_id,
                    destination_id,
                } if legacy_id == "legacy-group-talk" => Some(*destination_id),
                _ => None,
            })
            .expect("group prompt assignment");
        let lorebook_id = admission
            .assignments
            .iter()
            .find_map(|assignment| match assignment {
                LegacyImportAssignment::Lorebook {
                    legacy_id,
                    destination_id,
                } if *legacy_id == legacy_lorebook => Some(*destination_id),
                _ => None,
            })
            .expect("lorebook assignment");
        let store = media_store(&path);
        let imported_banner = backend
            .legacy_media_importer(&store)
            .execute(
                &legacy_root,
                &admission,
                &plan.media,
                TimestampMillis::new(25),
            )
            .expect("import banner")[0]
            .destination_asset_id;
        backend
            .legacy_import_executor()
            .execute(&admission, &plan, TimestampMillis::new(30))
            .expect("materialize authored graph");
        assert_eq!(
            backend
                .legacy_character_importer()
                .execute(
                    &admission,
                    &plan,
                    &characters,
                    &bindings,
                    TimestampMillis::new(35),
                )
                .expect_err("characters wait for the prompt stage"),
            LegacyImportRepositoryError::Conflict
        );
        backend
            .legacy_provider_model_importer(&InMemorySecretStore::new())
            .execute(&admission, &plan, TimestampMillis::new(40))
            .await
            .expect("materialize prompts");
        assert_eq!(
            backend
                .legacy_group_importer()
                .execute(
                    &admission,
                    &plan,
                    std::slice::from_ref(&group),
                    &group_bindings,
                    TimestampMillis::new(45),
                )
                .expect_err("groups wait for the characters stage"),
            LegacyImportRepositoryError::Conflict
        );

        let receipt = backend
            .legacy_character_importer()
            .execute(
                &admission,
                &plan,
                &characters,
                &bindings,
                TimestampMillis::new(50),
            )
            .expect("materialize characters");
        let scope = lettuce_transfer::LegacyIdScope::new();
        let conv = |id: lettuce_types::ConversationId| {
            lettuce_types::ConversationId::from_uuid(scope.uuid("conversation", id.as_uuid()))
        };
        let character =
            |id: CharacterId| CharacterId::from_uuid(scope.uuid("character", id.as_uuid()));

        assert_eq!(receipt.record_count, 4);
        assert!(!receipt.replayed);
        let details = CharacterRepository::get(backend.database(), character(character_id))
            .expect("read character")
            .expect("character exists");
        assert_eq!(
            details.character.profile.scenario.as_deref(),
            Some("At the harbor")
        );
        assert_eq!(
            details.character.media.links,
            vec![lettuce_characters::CharacterMediaLink {
                asset_id: imported_banner,
                slot: lettuce_characters::CharacterMediaSlot::Banner,
                ordinal: 0,
            }]
        );
        let mut banner = store.open_ready(imported_banner).expect("ready banner");
        let mut stored_bytes = Vec::new();
        std::io::Read::read_to_end(&mut banner.reader, &mut stored_bytes).expect("banner bytes");
        assert_eq!(stored_bytes, bytes);
        drop(banner);
        drop(store);

        let defaults = &details.character.defaults;
        assert_eq!(defaults.direct_prompt_id, Some(prompt_id));
        let second_defaults = &CharacterRepository::get(backend.database(), character(second_id))
            .expect("read second character")
            .expect("second character exists")
            .character
            .defaults;
        assert_eq!(
            second_defaults.group_roleplay_prompt_id,
            Some(group_prompt_id),
            "a legacy conversation-only group prompt becomes the roleplay prompt"
        );
        assert_eq!(
            defaults.default_scene_id,
            Some(SceneId::from_uuid(scope.uuid("scene", scene_id.as_uuid())))
        );
        assert_eq!(
            defaults.default_starter_id,
            Some(ConversationStarterId::from_uuid(
                scope.uuid("conversation_starter", starter_id.as_uuid())
            ))
        );
        assert_eq!(
            defaults
                .companion_soul
                .as_ref()
                .and_then(|soul| soul.prompting.prompt_template_id),
            Some(prompt_id)
        );
        assert_eq!(details.scenes.len(), 1);
        assert_eq!(details.variants.len(), 1);
        assert_eq!(
            details.starters[0].lorebooks,
            Selection::Explicit(vec![lorebook_id])
        );
        let bound = CharacterLorebookBindingRepository::list_character_bindings(
            backend.database(),
            character(character_id),
        )
        .expect("character bindings");
        assert_eq!(bound.len(), 1);
        assert_eq!(bound[0].lorebook_id, lorebook_id);
        let group_receipt = backend
            .legacy_group_importer()
            .execute(
                &admission,
                &plan,
                std::slice::from_ref(&group),
                &group_bindings,
                TimestampMillis::new(55),
            )
            .expect("materialize groups");
        assert_eq!(group_receipt.record_count, 1);
        let group_details = GroupRepository::get(
            backend.database(),
            GroupId::from_uuid(scope.uuid("group", group_id.as_uuid())),
        )
        .expect("read group")
        .expect("group exists");
        assert_eq!(group_details.group.members.len(), 2);
        assert!(group_details.group.members[1].muted);
        assert_eq!(
            group_details
                .starting_scene
                .as_ref()
                .map(|scene| scene.variants.len()),
            Some(1)
        );
        let group_bound = GroupLorebookBindingRepository::list_group_bindings(
            backend.database(),
            GroupId::from_uuid(scope.uuid("group", group_id.as_uuid())),
        )
        .expect("group bindings");
        assert_eq!(group_bound.len(), 1);
        assert_eq!(group_bound[0].lorebook_id, lorebook_id);

        let session_id = lettuce_types::ConversationId::new();
        let first_variant = lettuce_types::MessageCandidateId::new().to_string();
        let second_variant = lettuce_types::MessageCandidateId::new().to_string();
        let usage = |prompt_tokens, completion_tokens| lettuce_transfer::LegacyBackupMessageUsage {
            prompt_tokens,
            completion_tokens,
            total_tokens: None,
            first_token_ms: None,
            tokens_per_second: None,
            mtp_stats_json: None,
        };
        let message = |role: &str, ordinal, content: &str, created_at, variants, selected| {
            lettuce_transfer::LegacyBackupDirectMessage {
                source_id: lettuce_types::MessageId::new().to_string(),
                ordinal,
                role: role.to_owned(),
                content: content.to_owned(),
                created_at,
                effective_at: None,
                visible_in_chat: false,
                scene_edited: false,
                usage: if role == "assistant" {
                    lettuce_transfer::LegacyBackupMessageUsage {
                        first_token_ms: Some(55),
                        tokens_per_second: Some(9.5),
                        mtp_stats_json: Some(
                            r#"{"draftTokens":4,"rounds":3,"drafted":12,"accepted":9,"tokensPerRound":4.0,"draftAcceptance":0.75}"#
                                .to_owned(),
                        ),
                        ..usage(None, None)
                    }
                } else {
                    usage(None, None)
                },
                model_source_id: None,
                selected_variant_source_id: selected,
                pinned: false,
                memory_refs_json: "[]".to_owned(),
                used_lorebook_entries_json: "[]".to_owned(),
                attachments_json: "[]".to_owned(),
                reasoning: None,
                parent_message_source_id: None,
                variants,
            }
        };
        let session = lettuce_transfer::LegacyBackupDirectSession {
            source_id: session_id.to_string(),
            character_source_id: second_id.to_string(),
            title: "Night shift".to_owned(),
            parent_session_source_id: None,
            branched_from_message_source_id: None,
            root_session_source_id: session_id.to_string(),
            background_image_locator: None,
            deprecated_system_prompt: None,
            mode: "roleplay".to_owned(),
            selected_scene_source_id: None,
            author_note: Some("Keep replies short".to_owned()),
            persona_source_id: None,
            persona_disabled: false,
            voice_autoplay: None,
            prompt_source_id: Some(prompt_source.clone()),
            lorebook_source_ids_override: Some(vec![legacy_lorebook.to_string()]),
            generation_settings: lettuce_transfer::LegacyBackupSessionGenerationSettings {
                model_settings: Default::default(),
            },
            companion_state_json: None,
            memories_json: "[]".to_owned(),
            memory_embeddings_json: "[]".to_owned(),
            memory_summary: None,
            memory_summary_token_count: 0,
            memory_tool_events_json: "[]".to_owned(),
            memory_status: None,
            memory_error: None,
            memory_progress_step: None,
            archived: false,
            created_at: 100,
            updated_at: 130,
            messages: vec![
                message("user", 0, "Hello", 110, Vec::new(), None),
                message(
                    "assistant",
                    1,
                    "Second take",
                    120,
                    vec![
                        lettuce_transfer::LegacyBackupDirectMessageVariant {
                            source_id: first_variant.clone(),
                            ordinal: 0,
                            content: "First take".to_owned(),
                            created_at: 120,
                            usage: lettuce_transfer::LegacyBackupMessageUsage {
                                first_token_ms: Some(40),
                                tokens_per_second: Some(12.5),
                                ..usage(Some(12), Some(4))
                            },
                            reasoning: None,
                        },
                        lettuce_transfer::LegacyBackupDirectMessageVariant {
                            source_id: second_variant.clone(),
                            ordinal: 1,
                            content: "Second take".to_owned(),
                            created_at: 125,
                            usage: usage(None, None),
                            reasoning: None,
                        },
                    ],
                    Some(second_variant.clone()),
                ),
            ],
        };
        let reply_source_id = session.messages[1].source_id.clone();
        let memory_id = lettuce_types::MemoryId::new();
        let session_memory = lettuce_transfer::LegacyBackupMemoryEmbeddingOwner {
            ordinal: 0,
            source_id: session_id.to_string(),
            kind: lettuce_transfer::LegacyBackupMemoryOwnerKind::DirectConversation,
            memory_embeddings_json: "[]".to_owned(),
            memories: vec![lettuce_transfer::LegacyBackupMemoryEmbedding {
                ordinal: 0,
                id: memory_id.to_string(),
                text: "The user likes night shifts".to_owned(),
                embedding: vec![0.25; 64],
                created_at: 115,
                token_count: 6,
                is_cold: false,
                last_accessed_at: 118,
                importance_score: 0.8,
                persistence_importance: 0.6,
                prompt_importance: 0.7,
                volatility: 0.4,
                is_pinned: true,
                access_count: 2,
                embedding_source_version: Some("v4".to_owned()),
                embedding_dimensions: Some(64),
                match_score: None,
                category: Some("preference".to_owned()),
                observed_at: None,
                observed_time_precision: None,
                canonical_entities: Vec::new(),
                fact_signature: None,
                fact_polarity: None,
                source_role: None,
                source_message_id: None,
                superseded_by: None,
                superseded_at: None,
                supersedes: Vec::new(),
                materialization:
                    lettuce_transfer::LegacyBackupMemoryMaterialization::InitialItemAndProjection,
            }],
        };
        let companion_first_id = lettuce_types::ConversationId::new();
        let companion_second_id = lettuce_types::ConversationId::new();
        let companion_session =
            |id: lettuce_types::ConversationId, created_at: i64, state: Option<String>| {
                lettuce_transfer::LegacyBackupDirectSession {
                    source_id: id.to_string(),
                    character_source_id: companion_id.to_string(),
                    title: "Evening walk".to_owned(),
                    root_session_source_id: id.to_string(),
                    author_note: None,
                    lorebook_source_ids_override: None,
                    mode: "companion".to_owned(),
                    companion_state_json: state,
                    created_at,
                    updated_at: created_at + 10,
                    messages: vec![message(
                        "user",
                        0,
                        "Good evening",
                        created_at + 1,
                        Vec::new(),
                        None,
                    )],
                    ..session.clone()
                }
            };
        let companion_memory = lettuce_transfer::LegacyBackupMemoryEmbeddingOwner {
            source_id: companion_second_id.to_string(),
            memories: vec![lettuce_transfer::LegacyBackupMemoryEmbedding {
                id: lettuce_types::MemoryId::new().to_string(),
                text: "Nia remembers the lighthouse".to_owned(),
                ..session_memory.memories[0].clone()
            }],
            ..session_memory.clone()
        };
        let legacy_state = r#"{"emotionalState":{"felt":{"warmth":0.4},"confidence":0.7,"updatedAt":100},"relationshipState":{"closeness":0.6,"trust":0.5,"affection":0.3,"tension":0.1,"stability":0.6,"interactionCount":3,"lastInteractionAt":90},"activeSignals":["curious"],"updatedAt":120}"#;
        let companion_third_id = lettuce_types::ConversationId::new();
        let scene_session_id = lettuce_types::ConversationId::new();
        let scene_session = lettuce_transfer::LegacyBackupDirectSession {
            source_id: scene_session_id.to_string(),
            character_source_id: second_id.to_string(),
            root_session_source_id: scene_session_id.to_string(),
            selected_scene_source_id: Some(second_scene_id.to_string()),
            lorebook_source_ids_override: None,
            created_at: 600,
            updated_at: 610,
            messages: vec![message(
                "user",
                0,
                "Back at the dock",
                601,
                Vec::new(),
                None,
            )],
            ..session.clone()
        };
        let mode_only_session_id = lettuce_types::ConversationId::new();
        let mode_only_session = lettuce_transfer::LegacyBackupDirectSession {
            source_id: mode_only_session_id.to_string(),
            root_session_source_id: mode_only_session_id.to_string(),
            mode: "companion".to_owned(),
            lorebook_source_ids_override: None,
            created_at: 700,
            updated_at: 710,
            messages: vec![message("user", 0, "Still on shift", 701, Vec::new(), None)],
            ..session.clone()
        };
        let unpinned_session = |id: lettuce_types::ConversationId,
                                prompt_source_id: Option<String>,
                                created_at: i64| {
            lettuce_transfer::LegacyBackupDirectSession {
                source_id: id.to_string(),
                root_session_source_id: id.to_string(),
                prompt_source_id,
                lorebook_source_ids_override: None,
                created_at,
                updated_at: created_at + 10,
                messages: vec![message(
                    "user",
                    0,
                    "Any news?",
                    created_at + 1,
                    Vec::new(),
                    None,
                )],
                ..session.clone()
            }
        };
        let null_template_session_id = lettuce_types::ConversationId::new();
        let dropped_template_session_id = lettuce_types::ConversationId::new();
        let direct_sessions = vec![
            session.clone(),
            scene_session,
            mode_only_session,
            unpinned_session(null_template_session_id, None, 800),
            unpinned_session(
                dropped_template_session_id,
                Some("deleted-session-prompt".to_owned()),
                900,
            ),
            companion_session(companion_first_id, 300, Some(legacy_state.to_owned())),
            companion_session(companion_second_id, 400, None),
            companion_session(companion_third_id, 500, None),
        ];
        let mut direct_sessions = direct_sessions;
        direct_sessions[0].memories_json =
            r#"[" The user likes night shifts ", "Alice is allergic to cats", "  "]"#.to_owned();
        let direct_memories = vec![session_memory.clone(), companion_memory];
        let companion_shared = lettuce_transfer::LegacyBackupCompanionSharedMemory {
            ordinal: 0,
            character_id: companion_id,
            memories_json: r#"["Nia keeps the harbour log"]"#.to_owned(),
            memory_embeddings_json: "[]".to_owned(),
            memory_summary: Some("They walked along the pier.".to_owned()),
            memory_summary_token_count: 6,
            memory_tool_events_json: serde_json::json!([
                {"status": "success", "windowMessageIds": [direct_sessions[7].messages[0].source_id]},
                {"status": "success", "windowMessageIds": [direct_sessions[5].messages[0].source_id]},
            ])
            .to_string(),
            memory_status: None,
            memory_error: None,
            memory_progress_step: None,
            soul_growth_json: "[]".to_owned(),
            soul_facts: Some(vec![
                serde_json::from_value(serde_json::json!({
                    "id": "grown",
                    "category": "traits",
                    "value": "Learned to juggle",
                    "policy": "current",
                    "slot": "juggling",
                }))
                .expect("soul fact"),
            ]),
            relationship_states_json: "[]".to_owned(),
            relationship_states: Vec::new(),
            episodes: vec![lettuce_transfer::LegacyBackupCompanionEpisode {
                ordinal: 0,
                conversation_source_id: companion_second_id.to_string(),
                persona_id: None,
                episode_index: 1,
                previous_conversation_source_id: None,
                started_at: 400,
                ended_at: None,
                updated_at: 405,
            }],
            created_at: 300,
            updated_at: 405,
            memory_materialization:
                lettuce_transfer::LegacyBackupCompanionMaterialization::RetainedEvidence,
            soul_materialization:
                lettuce_transfer::LegacyBackupCompanionMaterialization::ExactInitialSnapshot,
            relationship_materialization:
                lettuce_transfer::LegacyBackupCompanionMaterialization::RetainedEvidence,
        };
        // The character of the mode-only chat was a companion when that chat began.
        let former_companion = lettuce_transfer::LegacyBackupCompanionSharedMemory {
            character_id: second_id,
            memories_json: r#"["They met as companions"]"#.to_owned(),
            memory_summary: None,
            memory_tool_events_json: "[]".to_owned(),
            soul_facts: None,
            episodes: Vec::new(),
            soul_materialization:
                lettuce_transfer::LegacyBackupCompanionMaterialization::RetainedEvidence,
            ..companion_shared.clone()
        };
        let direct_companions = [companion_shared.clone(), former_companion];
        let conversation_receipt = backend
            .legacy_direct_conversation_importer()
            .execute(
                &admission,
                &plan,
                &direct_sessions,
                &direct_memories,
                &direct_companions,
                &[],
                TimestampMillis::new(57),
            )
            .expect("materialize direct conversations");
        assert_eq!(conversation_receipt.record_count, 8);
        let chat_soul = |conversation_id: lettuce_types::ConversationId| {
            lettuce_companions::SoulRepository::get(
                backend.database(),
                lettuce_companions::SoulOwner {
                    character_id: character(companion_id),
                    conversation_id,
                },
            )
            .expect("read chat soul")
            .expect("an imported chat owns its companion's Soul")
            .facts
            .into_iter()
            .map(|fact| fact.id)
            .collect::<Vec<_>>()
        };
        // The Soul the old app shared across the companion's chats reached every imported 1:1 chat.
        for id in [companion_first_id, companion_second_id, companion_third_id] {
            assert_eq!(chat_soul(conv(id)), ["grown"]);
        }
        let graph =
            lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(backend.database())
                .expect("backup graph");
        let history = graph
            .conversation_history
            .conversations
            .iter()
            .find(|history| history.aggregate.conversation.id == conv(session_id))
            .expect("direct conversation history");
        assert_eq!(history.aggregate.conversation.id, conv(session_id));
        assert_eq!(history.messages.len(), 2);
        let settings = history
            .aggregate
            .conversation
            .current_settings
            .as_ref()
            .expect("session settings");
        assert_eq!(settings.author_note.as_deref(), Some("Keep replies short"));
        assert_eq!(
            settings.prompt.as_ref().map(|prompt| prompt.source_id),
            Some(prompt_id)
        );
        assert_eq!(
            settings.prompt_provenance,
            lettuce_conversations::SettingProvenance::CurrentOverride
        );
        let mode_only_settings = graph
            .conversation_history
            .conversations
            .iter()
            .find(|history| history.aggregate.conversation.id == conv(mode_only_session_id))
            .expect("mode-only companion session history")
            .aggregate
            .conversation
            .current_settings
            .as_ref()
            .expect("mode-only session settings");
        assert_eq!(
            mode_only_settings
                .prompt
                .as_ref()
                .map(|prompt| prompt.source_id),
            Some(prompt_id),
            "a companion-mode session of a roleplay character runs as a direct chat and keeps its prompt"
        );
        let live_prompt = |id: lettuce_types::ConversationId| {
            let database = backend.database();
            async move {
                let aggregate =
                    lettuce_conversations::ConversationReader::get(database, id).expect("read");
                let branch_id = aggregate.conversation.active_branch_id;
                let mut timeline = lettuce_conversations::ConversationReader::timeline_page(
                    database,
                    id,
                    branch_id,
                    &lettuce_types::PageRequest::default(),
                )
                .expect("timeline")
                .items;
                let source = timeline
                    .iter()
                    .position(|item| item.message.role == lettuce_conversations::MessageRole::User)
                    .expect("user message");
                timeline.drain(..source);
                let source_message_id = timeline[0].message.id;
                lettuce_conversations::ContextAssembler::assemble(
                    &crate::ConversationContextAssembler::new(database),
                    lettuce_conversations::ContextRequest {
                        conversation_id: id,
                        branch_id,
                        branch_path: vec![branch_id],
                        source_message_id,
                        operation: lettuce_conversations::GenerationOperation::Send,
                        swap_roles: false,
                        guidance: None,
                        window: lettuce_conversations::ContextWindowPolicy::default(),
                        selected_speaker: None,
                        capabilities: lettuce_models::ModelCapabilities::default(),
                        safety: lettuce_conversations::SafetyContext::Standard,
                        prompt_runtime: lettuce_conversations::PromptRuntimeFacts::default(),
                        prompt_values: lettuce_conversations::PromptRuntimeValues::default(),
                        reference_time: lettuce_types::TimestampMillis::new(0),
                        usage_snapshot: None,
                        memory: None,
                        timeline,
                    },
                )
                .await
                .expect("assemble imported context")
                .attributions
                .prompt
                .map(|prompt| prompt.document_id)
            }
        };
        let pinned = [session_id, scene_session_id, mode_only_session_id];
        let unpinned = [null_template_session_id, dropped_template_session_id];
        for id in pinned.into_iter().chain(unpinned) {
            assert_eq!(live_prompt(conv(id)).await, Some(prompt_id));
        }
        let reassigned = lettuce_context::PromptRepository::create_user_draft(
            backend.database(),
            lettuce_context::PromptMetadataDraft {
                name: "Reassigned".to_owned(),
                purpose: PromptPurpose::DirectChat,
                condense: false,
                behavior_version: lettuce_context::PromptBehaviorVersion::LegacyV1,
            },
            Vec::new(),
            TimestampMillis::new(60),
        )
        .expect("reassigned prompt")
        .id;
        let night = CharacterRepository::get(backend.database(), character(second_id))
            .expect("read character")
            .expect("character exists")
            .character;
        let mut night_defaults = night.defaults.clone();
        night_defaults.direct_prompt_id = Some(reassigned);
        CharacterRepository::update_defaults(
            backend.database(),
            night.id,
            night.revision,
            night_defaults,
            TimestampMillis::new(61),
        )
        .expect("reassign character prompt");
        for id in pinned {
            assert_eq!(
                live_prompt(conv(id)).await,
                Some(prompt_id),
                "an imported session template stays pinned"
            );
        }
        for id in unpinned {
            assert_eq!(
                live_prompt(conv(id)).await,
                Some(reassigned),
                "an imported session without a usable template follows the character live"
            );
        }
        for id in [companion_first_id, companion_second_id, companion_third_id] {
            let companion_settings = graph
                .conversation_history
                .conversations
                .iter()
                .find(|history| history.aggregate.conversation.id == conv(id))
                .expect("companion conversation history")
                .aggregate
                .conversation
                .current_settings
                .as_ref();
            assert!(
                companion_settings.is_none_or(|settings| settings.prompt.is_none()
                    && settings.prompt_provenance
                        == lettuce_conversations::SettingProvenance::LaunchInherited),
                "a companion session never imports its session prompt"
            );
        }
        assert_eq!(
            settings
                .lorebooks
                .as_ref()
                .map(|books| books.iter().map(|book| book.source_id).collect::<Vec<_>>()),
            Some(vec![lorebook_id])
        );
        let reply = &history.messages[1];
        assert_eq!(reply.candidates.len(), 2);
        let first_stats = backend
            .database()
            .llm_generation_metric_for_message(
                &conv(session_id).to_string(),
                &reply.message.id.to_string(),
            )
            .expect("message stats")
            .expect("the selected variant keeps the message's stats");
        assert_eq!(
            first_stats.id,
            reply.candidates[1].attempt_id.to_string(),
            "the newest generation of the message is its selected variant"
        );
        assert_eq!(
            first_stats.summary,
            serde_json::json!({
                "ttftMs": 55,
                "decodeTokensPerSecond": 9.5,
                "mtpStats": {
                    "draftTokens": 4,
                    "rounds": 3,
                    "drafted": 12,
                    "accepted": 9,
                    "tokensPerRound": 4.0,
                    "draftAcceptance": 0.75,
                },
            })
        );
        assert!(
            backend
                .database()
                .llm_generation_metrics(None)
                .expect("metrics list")
                .is_empty(),
            "imported speed stats stay with their messages, out of the metrics list"
        );
        let reply_ids = (reply.message.id, reply.candidates[1].attempt_id);
        assert_eq!(
            reply.message.active_render_source,
            lettuce_conversations::MessageRenderSource::Candidate(
                lettuce_types::MessageCandidateId::from_uuid(
                    scope.source("message_candidate", &second_variant)
                )
            )
        );
        assert_eq!(
            graph
                .conversation_runtime
                .conversations
                .iter()
                .find(|runtime| runtime.conversation_id == conv(session_id))
                .expect("direct runtime")
                .turns
                .len(),
            2
        );
        let space = graph
            .memory
            .spaces
            .iter()
            .find(|space| space.conversation_id == conv(session_id))
            .expect("imported memory space");
        assert_eq!(space.snapshot.items.len(), 2);
        assert_eq!(space.snapshot.items[0].text, "The user likes night shifts");
        assert!(space.snapshot.items[0].is_pinned);
        assert_eq!(space.snapshot.items[1].text, "Alice is allergic to cats");
        assert_eq!(
            space.snapshot.items[1].volatility,
            lettuce_memory::Score::LEGACY_VOLATILITY
        );
        // A chat's own memory stays in that chat alone.
        assert_eq!(graph.memory_projections.projections.len(), 2);
        let scene_conversation = lettuce_conversations::ConversationReader::get(
            backend.database(),
            conv(scene_session_id),
        )
        .expect("scene conversation")
        .conversation;
        assert_eq!(
            lettuce_conversations::resolve_effective_settings(&scene_conversation, None)
                .expect("effective settings")
                .scene
                .map(|scene| scene.source_id),
            Some(SceneId::from_uuid(
                scope.uuid("scene", second_scene_id.as_uuid())
            )),
            "a selected scene survives when the chat does not open with it"
        );
        let episodes = [companion_first_id, companion_second_id, companion_third_id]
            .map(conv)
            .map(|id| {
                graph
                    .companion_state
                    .episodes
                    .iter()
                    .find(|episode| episode.conversation_id == id)
                    .map(|episode| {
                        (
                            episode.episode_index,
                            episode.previous_conversation_id,
                            episode.ended_at.map(TimestampMillis::get),
                        )
                    })
                    .expect("companion episode")
            });
        assert_eq!(
            episodes,
            [
                (1, None, Some(400)),
                (2, Some(conv(companion_first_id)), None),
                (3, Some(conv(companion_second_id)), None),
            ]
        );
        assert!(graph.memory.pools.is_empty() && graph.memory.unbound_pools.is_empty());
        for (id, texts, summary, read) in [
            (
                companion_first_id,
                vec!["Nia keeps the harbour log"],
                Some("They walked along the pier."),
                1,
            ),
            (
                companion_second_id,
                vec!["Nia remembers the lighthouse", "Nia keeps the harbour log"],
                None,
                0,
            ),
            (
                companion_third_id,
                vec!["Nia keeps the harbour log"],
                None,
                1,
            ),
            (
                mode_only_session_id,
                vec!["They met as companions"],
                None,
                0,
            ),
        ] {
            let own = graph
                .memory
                .spaces
                .iter()
                .filter(|space| space.conversation_id == conv(id))
                .collect::<Vec<_>>();
            assert_eq!(
                own.len(),
                1,
                "each companion conversation has only its own memory"
            );
            assert!(own[0].shared_conversation_ids.is_empty());
            assert_eq!(
                own[0]
                    .snapshot
                    .items
                    .iter()
                    .map(|item| item.text.as_str())
                    .collect::<Vec<_>>(),
                texts
            );
            assert_eq!(
                own[0].summary.as_ref().map(|summary| summary.text.as_str()),
                summary
            );
            let cursor = graph
                .memory
                .synced_cursors
                .iter()
                .find(|cursor| cursor.conversation_id == conv(id))
                .map_or(0, |cursor| cursor.window_end);
            assert_eq!(cursor, read, "a chat's messages are not read a second time");
        }
        let closeness = |id| {
            lettuce_companions::CompanionStateRepository::get(
                backend.database(),
                lettuce_companions::CompanionStateOwner {
                    conversation_id: conv(id),
                    character_id: character(companion_id),
                    persona_id: None,
                },
            )
            .expect("companion state")
            .expect("an imported companion chat has a state")
            .state
            .relationship_state
            .closeness
        };
        assert_eq!(closeness(companion_first_id), 0.6);
        assert_ne!(
            closeness(companion_third_id),
            0.6,
            "a newer chat keeps its own relationship"
        );

        let group_session_id = lettuce_types::ConversationId::new();
        let deleted_speaker = CharacterId::new();
        let group_first = lettuce_types::MessageCandidateId::new().to_string();
        let group_second = lettuce_types::MessageCandidateId::new().to_string();
        let group_usage = || lettuce_transfer::LegacyBackupGroupMessageUsage {
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: None,
            first_token_ms: None,
            tokens_per_second: None,
            mtp_stats_json: None,
        };
        let group_variant = |source_id: &str, content: &str, created_at| {
            lettuce_transfer::LegacyBackupGroupMessageVariant {
                source_id: source_id.to_owned(),
                ordinal: 0,
                content: content.to_owned(),
                speaker_character_source_id: Some(second_id.to_string()),
                created_at,
                usage: group_usage(),
                reasoning: None,
                selection_reasoning: None,
                model_source_id: None,
                attachments_json: "[]".to_owned(),
                gemini_content_json: None,
                usage_json: None,
            }
        };
        let group_message = |role: &str,
                             ordinal,
                             content: &str,
                             speaker: Option<CharacterId>,
                             variants,
                             selected| {
            lettuce_transfer::LegacyBackupGroupMessage {
                source_id: lettuce_types::MessageId::new().to_string(),
                ordinal,
                role: role.to_owned(),
                content: content.to_owned(),
                speaker_character_source_id: speaker.map(|id| id.to_string()),
                turn_number: ordinal,
                created_at: 200 + ordinal as i64,
                usage: group_usage(),
                selected_variant_source_id: selected,
                pinned: false,
                attachments_json: "[]".to_owned(),
                used_lorebook_entries_json: "[]".to_owned(),
                memory_refs_json: "[]".to_owned(),
                reasoning: None,
                selection_reasoning: None,
                model_source_id: None,
                gemini_content_json: None,
                usage_json: None,
                parent_message_source_id: None,
                variants,
            }
        };
        let group_session = lettuce_transfer::LegacyBackupGroupSession {
            source_id: group_session_id.to_string(),
            group_source_id: Some(group_id.to_string()),
            name: String::new(),
            member_source_ids: vec![
                second_id.to_string(),
                third_id.to_string(),
                companion_id.to_string(),
                deleted_speaker.to_string(),
            ],
            muted_member_source_ids: vec![third_id.to_string()],
            persona_source_id: None,
            persona_disabled: true,
            parent_session_source_id: None,
            branched_from_message_source_id: None,
            root_session_source_id: group_session_id.to_string(),
            chat_mode: "conversation".to_owned(),
            speaker_selection: "director".to_owned(),
            memory_policy: "dynamic".to_owned(),
            character_model_overrides: std::collections::BTreeMap::new(),
            group_conversation_prompt_source_id: Some("legacy-group-talk".to_owned()),
            group_roleplay_prompt_source_id: Some("legacy-group-play".to_owned()),
            starting_scene_json: None,
            starting_scene_override: None,
            background_image_locator: None,
            lorebook_source_ids: Vec::new(),
            lorebooks_overridden: false,
            disable_character_lorebooks: true,
            author_note: None,
            config_overrides_json: r#"{"chatType":"conversation","disableCharacterLorebooks":true,"groupChatRoleplayPromptTemplateId":"legacy-group-play"}"#.to_owned(),
            memories_json: "[]".to_owned(),
            memory_embeddings_json: "[]".to_owned(),
            memory_summary: String::new(),
            memory_summary_token_count: 0,
            memory_tool_events_json: "[]".to_owned(),
            memory_status: None,
            memory_error: None,
            memory_progress_step: None,
            archived: false,
            created_at: 190,
            updated_at: 230,
            participation: Vec::new(),
            messages: vec![
                group_message("user", 0, "Hi crew", None, Vec::new(), None),
                group_message(
                    "assistant",
                    1,
                    "Aye",
                    Some(second_id),
                    vec![
                        group_variant(&group_first, "Aye", 201),
                        group_variant(&group_second, "Nay", 202),
                    ],
                    Some(group_first.clone()),
                ),
                group_message(
                    "assistant",
                    2,
                    "A voice from the past",
                    Some(deleted_speaker),
                    Vec::new(),
                    None,
                ),
            ],
        };
        let group_conversation_receipt = backend
            .legacy_group_conversation_importer()
            .execute(
                &admission,
                &plan,
                std::slice::from_ref(&group_session),
                &[],
                std::slice::from_ref(&companion_shared),
                TimestampMillis::new(58),
            )
            .expect("materialize group conversations");
        assert_eq!(group_conversation_receipt.record_count, 1);
        // The Soul the old app shared across the companion's chats reached the group chat as the member's own.
        assert_eq!(chat_soul(conv(group_session_id)), ["grown"]);
        backend
            .legacy_llm_metrics_importer()
            .execute(
                &admission,
                &plan,
                &lettuce_transfer::LegacyBackupLlmMetricsPlan {
                    metrics: vec![lettuce_transfer::LegacyLlmMetricRecord {
                        id: "gen-reply".to_owned(),
                        created_at: 126,
                        model_path: Some("/models/reply.gguf".to_owned()),
                        summary_json: r#"{"ttftMs":50}"#.to_owned(),
                        samples_json: r#"[{"tMs":1}]"#.to_owned(),
                        message_source_id: Some(reply_source_id.clone()),
                    }],
                    ..lettuce_transfer::LegacyBackupLlmMetricsPlan::default()
                },
                TimestampMillis::new(58),
            )
            .expect("materialize llm metrics");
        let replaced = backend
            .database()
            .llm_generation_metric_for_message(
                &conv(session_id).to_string(),
                &reply_ids.0.to_string(),
            )
            .expect("message metric")
            .expect("the full legacy row");
        assert_eq!(replaced.id, reply_ids.1.to_string());
        assert_eq!(replaced.summary, serde_json::json!({"ttftMs": 50}));
        assert_eq!(replaced.samples.map(|samples| samples.len()), Some(1));
        let listed = backend
            .database()
            .llm_generation_metrics(None)
            .expect("metrics list");
        assert_eq!(
            listed
                .iter()
                .map(|metric| metric.id.clone())
                .collect::<Vec<_>>(),
            vec![reply_ids.1.to_string()],
            "the full legacy row replaces the message's imported stats and joins the list"
        );
        let graph =
            lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(backend.database())
                .expect("backup graph with group conversation");
        let group_history = graph
            .conversation_history
            .conversations
            .iter()
            .find(|history| history.aggregate.conversation.id == conv(group_session_id))
            .inspect(|history| {
                let lettuce_conversations::ConversationKind::Group(details) =
                    &history.aggregate.conversation.kind
                else {
                    panic!("group conversation");
                };
                assert_eq!(
                    details.group.chat_mode,
                    lettuce_conversations::GroupChatModeSnapshot::Roleplay,
                    "a legacy session chat type does not override the group"
                );
                assert!(details.group.disable_character_lorebook);
                assert!(!matches!(
                    details.group.memory,
                    lettuce_conversations::SnapshotSelection::Disabled
                ));
            })
            .expect("group conversation");
        let imported = &group_history.aggregate.conversation;
        let own = imported
            .current_settings
            .as_ref()
            .expect("the session's overrides are the conversation's own settings");
        assert_eq!(own.disable_character_lorebooks, Some(true));
        assert_eq!(
            (own.prompt.as_ref(), own.prompt_provenance),
            (
                None,
                lettuce_conversations::SettingProvenance::LaunchInherited
            ),
            "a session prompt follows the group's single prompt"
        );
        let imported_group = GroupId::from_uuid(scope.uuid("group", group_id.as_uuid()));
        let revision = GroupRepository::get(backend.database(), imported_group)
            .expect("read group")
            .expect("group exists")
            .group
            .revision;
        GroupRepository::rename(
            backend.database(),
            imported_group,
            revision,
            "Renamed crew".into(),
            TimestampMillis::new(59),
        )
        .expect("rename the group");
        let live = crate::generation::live_sources::live_group(backend.database(), imported)
            .expect("live group")
            .expect("group conversation");
        assert!(live.disable_character_lorebooks);
        assert_eq!(
            live.profile.as_ref().map(|profile| profile.persona.clone()),
            Some(Selection::Disabled)
        );
        assert_eq!(
            own.persona_provenance,
            lettuce_conversations::SettingProvenance::Disabled,
            "a null personaId override turns the session's persona off"
        );
        let default_persona = lettuce_characters::PersonaRepository::create(
            backend.database(),
            lettuce_characters::Persona::new(
                lettuce_types::PersonaId::new(),
                "Later default".into(),
                "Created after the import".into(),
                TimestampMillis::new(60),
            )
            .expect("persona"),
        )
        .expect("create persona");
        let default_revision =
            lettuce_characters::PersonaRepository::get_default_snapshot(backend.database())
                .expect("default snapshot")
                .state
                .revision;
        lettuce_characters::PersonaRepository::set_default(
            backend.database(),
            default_persona.id,
            default_revision,
            TimestampMillis::new(61),
        )
        .expect("set default persona");
        assert_eq!(
            crate::generation::live_sources::live_persona(
                backend.database(),
                imported,
                live.profile.as_ref(),
            )
            .expect("session persona"),
            None
        );
        let mut following_group = imported.clone();
        if let Some(settings) = following_group.current_settings.as_mut() {
            settings.persona_provenance = lettuce_conversations::SettingProvenance::LaunchInherited;
        }
        assert_eq!(
            crate::generation::live_sources::live_persona(
                backend.database(),
                &following_group,
                live.profile.as_ref(),
            )
            .expect("group persona"),
            None,
            "a group without a persona never falls back to the default"
        );
        let cast = &group_history.aggregate.conversation.participants;
        assert_eq!(cast.len(), 5);
        let unknown = cast
            .iter()
            .find(|participant| {
                participant.source
                    == lettuce_conversations::ParticipantSource::Character(character(
                        deleted_speaker,
                    ))
            })
            .expect("unknown participant");
        assert_eq!(unknown.display_name, "Unknown");
        assert!(!unknown.enabled && unknown.muted);
        assert_eq!(group_history.messages.len(), 3);
        assert_eq!(group_history.messages[1].candidates.len(), 2);
        assert_eq!(
            group_history.messages[1].message.active_render_source,
            lettuce_conversations::MessageRenderSource::Candidate(
                lettuce_types::MessageCandidateId::from_uuid(
                    scope.source("message_candidate", &group_first)
                )
            )
        );
        assert_eq!(
            group_history.messages[2].message.author_participant_id,
            Some(unknown.id)
        );
        drop(backend);

        let reopened = AppBackend::open(&path, TimestampMillis::new(60)).expect("reopen backend");
        let replayed_admission = reopened
            .legacy_import_admission()
            .admit(run_id, &inventory, &plan, TimestampMillis::new(70))
            .expect("replay admission");
        let replay = reopened
            .legacy_character_importer()
            .execute(
                &replayed_admission,
                &plan,
                &characters,
                &bindings,
                TimestampMillis::new(80),
            )
            .expect("replay characters");
        assert!(replay.replayed);
        assert_eq!(replay.completed_at, TimestampMillis::new(50));
        let group_replay = reopened
            .legacy_group_importer()
            .execute(
                &replayed_admission,
                &plan,
                std::slice::from_ref(&group),
                &group_bindings,
                TimestampMillis::new(90),
            )
            .expect("replay groups");
        assert!(group_replay.replayed);
        assert_eq!(group_replay.completed_at, TimestampMillis::new(55));
        let conversation_replay = reopened
            .legacy_direct_conversation_importer()
            .execute(
                &replayed_admission,
                &plan,
                &direct_sessions,
                &direct_memories,
                &[],
                &[],
                TimestampMillis::new(95),
            )
            .expect("replay direct conversations");
        assert!(conversation_replay.replayed);
        assert_eq!(conversation_replay.completed_at, TimestampMillis::new(57));
        let group_conversation_replay = reopened
            .legacy_group_conversation_importer()
            .execute(
                &replayed_admission,
                &plan,
                std::slice::from_ref(&group_session),
                &[],
                std::slice::from_ref(&companion_shared),
                TimestampMillis::new(96),
            )
            .expect("replay group conversations");
        assert!(group_conversation_replay.replayed);
        assert_eq!(
            reopened.complete_legacy_import(run_id, TimestampMillis::new(97)),
            Err(LegacyImportRepositoryError::Conflict)
        );
        let second_path = std::env::temp_dir().join(format!(
            "lettuce-legacy-second-{}.sqlite3",
            LegacyImportRunId::new()
        ));
        drop(reopened);
        let reopened = AppBackend::open(&second_path, TimestampMillis::new(100))
            .expect("fresh restore database");
        let second_plan = LegacyImportPlan {
            source_fingerprint: Some(
                ContentHash::parse("56".repeat(32)).expect("second source hash"),
            ),
            ..plan.clone()
        };
        let second = reopened
            .legacy_import_admission()
            .admit(
                LegacyImportRunId::new(),
                &inventory,
                &second_plan,
                TimestampMillis::new(100),
            )
            .expect("admit a second legacy source");
        assert!(!second.replayed);
        let store = media_store(&second_path);
        reopened
            .legacy_media_importer(&store)
            .execute(
                &legacy_root,
                &second,
                &second_plan.media,
                TimestampMillis::new(100),
            )
            .expect("second banner");
        drop(store);
        reopened
            .legacy_import_executor()
            .execute(&second, &second_plan, TimestampMillis::new(101))
            .expect("materialize the second authored graph");
        reopened
            .legacy_provider_model_importer(&InMemorySecretStore::new())
            .execute(&second, &second_plan, TimestampMillis::new(102))
            .await
            .expect("materialize providers in the fresh restore database");
        reopened
            .legacy_character_importer()
            .execute(
                &second,
                &second_plan,
                &characters,
                &bindings,
                TimestampMillis::new(103),
            )
            .expect("characters of a second source import into a fresh database");
        reopened
            .legacy_group_importer()
            .execute(
                &second,
                &second_plan,
                std::slice::from_ref(&group),
                &group_bindings,
                TimestampMillis::new(104),
            )
            .expect("groups of a second source import into a fresh database");
        reopened
            .legacy_direct_conversation_importer()
            .execute(
                &second,
                &second_plan,
                &direct_sessions,
                &direct_memories,
                &[],
                &[],
                TimestampMillis::new(105),
            )
            .expect("direct conversations of a second source import into a fresh database");
        reopened
            .legacy_group_conversation_importer()
            .execute(
                &second,
                &second_plan,
                std::slice::from_ref(&group_session),
                &[],
                std::slice::from_ref(&companion_shared),
                TimestampMillis::new(106),
            )
            .expect("group conversations of a second source import into a fresh database");
        let second_scope = lettuce_transfer::LegacyIdScope::new();
        assert_eq!(
            character(character_id),
            CharacterId::from_uuid(second_scope.uuid("character", character_id.as_uuid()))
        );
        for id in [
            character(character_id),
            CharacterId::from_uuid(second_scope.uuid("character", character_id.as_uuid())),
        ] {
            assert!(
                CharacterRepository::get(reopened.database(), id)
                    .expect("read imported character")
                    .is_some()
            );
        }
        drop(reopened);
        fs::remove_dir_all(legacy_root).expect("remove legacy files");
        fs::remove_dir_all(media_root).expect("remove media files");
        fs::remove_file(path).expect("remove database");
        fs::remove_file(second_path).expect("remove second database");
    }
}
