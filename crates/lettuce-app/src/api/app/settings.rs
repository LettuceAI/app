use crate::api::{
    ApiContext,
    app::settings_error,
    error::{api_error, invalid_field, parse_id},
};
use lettuce_contracts::{self as dto, ApiError, ApiErrorCode};
use lettuce_models::ModelSettingsLayer;
use lettuce_settings::{DeviceSettings, StoredGlobalSettings};
use serde::{Serialize, de::DeserializeOwned};

type Snapshot = (
    StoredGlobalSettings,
    ModelSettingsLayer,
    DeviceSettings,
    lettuce_types::Revision,
);

fn require_embedding(context: &ApiContext) -> Result<(), ApiError> {
    if !context
        .models()
        .installed(context, dto::RequiredModel::Embedding)
    {
        return Err(crate::api::error::model_error(
            ApiErrorCode::ModelRequired,
            dto::RequiredModel::Embedding,
        ));
    }
    Ok(())
}

pub(super) fn finish_committed<T>(result: T, refresh: impl FnOnce() -> Result<(), ApiError>) -> T {
    if let Err(error) = refresh() {
        tracing::error!(?error, "committed settings refresh failed");
    }
    result
}

pub(in crate::api) fn convert<S: Serialize, T: DeserializeOwned>(
    value: S,
    field: &str,
) -> Result<T, ApiError> {
    serde_json::to_value(value)
        .map_err(|_| invalid_field(field, "setting cannot be represented"))
        .and_then(|value| {
            serde_json::from_value(value)
                .map_err(|_| invalid_field(field, "setting has an invalid value"))
        })
}

fn view(
    (stored, sampler, device, device_revision): Snapshot,
) -> Result<dto::SettingsView, ApiError> {
    let mut global = serde_json::to_value(&stored.settings)
        .map_err(|_| api_error(ApiErrorCode::Internal, "settings serialization failed"))?;
    global
        .as_object_mut()
        .ok_or_else(|| api_error(ApiErrorCode::Internal, "settings are not an object"))?
        .entry("ui_preferences")
        .or_insert_with(|| serde_json::json!({}));
    Ok(dto::SettingsView {
        global: convert(global, "global")?,
        sampler_defaults: convert(sampler, "sampler_defaults")?,
        device: dto::SettingsDeviceView {
            revision: device_revision.get(),
            embedding_model_version: device.embedding.model_version.map(|version| match version {
                lettuce_settings::EmbeddingModelVersion::V3 => dto::SettingsEmbeddingVersion::V3,
                lettuce_settings::EmbeddingModelVersion::V4 => dto::SettingsEmbeddingVersion::V4,
                lettuce_settings::EmbeddingModelVersion::V5 => dto::SettingsEmbeddingVersion::V5,
                lettuce_settings::EmbeddingModelVersion::V6 => dto::SettingsEmbeddingVersion::V6,
                lettuce_settings::EmbeddingModelVersion::V6Pro => {
                    dto::SettingsEmbeddingVersion::V6Pro
                }
            }),
            embedding_max_tokens: device.embedding.max_tokens,
            embedding_keep_model_loaded: device.embedding.keep_model_loaded,
            thymos_keep_model_loaded: device.onnx.thymos_keep_model_loaded,
            kokoro_keep_model_loaded: device.onnx.kokoro_keep_model_loaded,
            llm_models_dir: device.llm_models_dir,
            dictation_model_id: device.speech.dictation_model_id,
            dictation_provider_account_id: device.speech.dictation_provider_account_id,
            trusted_certificates: crate::api::providers::certificate_view(
                device.trusted_certificates,
                device_revision,
            )
            .certificates,
        },
        default_model_profile_id: stored.default_model_profile_id.map(|id| id.to_string()),
        default_prompt_document_id: stored.default_prompt_document_id.map(|id| id.to_string()),
        dynamic_memory_model_profile_id: stored
            .dynamic_memory_model_profile_id
            .map(|id| id.to_string()),
        group_speaker_model_profile_id: stored
            .group_speaker_model_profile_id
            .map(|id| id.to_string()),
        revision: stored.revision.get(),
    })
}

pub async fn settings_get(context: &ApiContext) -> Result<dto::SettingsView, ApiError> {
    context
        .blocking(|context| {
            view(
                context
                    .backend()
                    .database()
                    .settings_snapshot()
                    .map_err(settings_error)?,
            )
        })
        .await
}

fn selection<T: std::str::FromStr>(
    current: &mut Option<T>,
    value: Option<dto::IdChange>,
    field: &str,
) -> Result<(), ApiError> {
    if let Some(value) = value {
        *current = match value {
            dto::IdChange::Set { id } => Some(parse_id(&id, field)?),
            dto::IdChange::Reset => None,
        };
    }
    Ok(())
}

fn validate_memory(value: &lettuce_settings::DynamicMemorySettings) -> Result<(), ApiError> {
    let scores = [
        value.cold_threshold_basis_points,
        value.delete_confidence_basis_points,
        value.max_hard_delete_ratio_basis_points,
        value.duplicate_threshold_basis_points,
        value.decay_rate_basis_points,
    ];
    if scores.into_iter().any(|score| score > 10000)
        || value
            .min_similarity_basis_points
            .is_some_and(|score| score > 10000)
        || value.summary_message_interval == 0
        || value.summary_token_budget == 0
        || value.summary_chapter_size < 2
        || value.summary_recall_token_budget == 0
        || value.retrieval_limit == 0
        || value.max_entries == 0
        || value.hot_memory_token_budget == 0
        || !(1..=100).contains(&value.recursive_memory_loop_hard_cap)
    {
        return Err(invalid_field(
            "dynamic_memory",
            "memory policy is outside its valid range",
        ));
    }
    Ok(())
}

fn apply(
    context: &ApiContext,
    stored: &mut StoredGlobalSettings,
    patch: dto::SettingsPatch,
    device_embedding: &mut Option<lettuce_settings::DeviceEmbeddingSettings>,
) -> Result<&'static str, ApiError> {
    let settings = &mut stored.settings;
    let section = match patch {
        dto::SettingsPatch::General {
            pure_mode,
            analytics_enabled,
            update_checks_enabled,
            developer_mode_enabled,
            auto_download_character_card_avatars,
            message_context_window,
            lorebook_scan_depth,
        } => {
            if let Some(value) = pure_mode {
                settings.pure_mode = convert(value, "pure_mode")?;
            }
            if let Some(value) = analytics_enabled {
                settings.analytics_enabled = value;
            }
            if let Some(value) = update_checks_enabled {
                settings.update_checks_enabled = value;
            }
            if let Some(value) = developer_mode_enabled {
                settings.developer_mode_enabled = value;
            }
            if let Some(value) = auto_download_character_card_avatars {
                settings.auto_download_character_card_avatars = value;
            }
            if let Some(value) = message_context_window {
                if value == 0 {
                    return Err(invalid_field(
                        "message_context_window",
                        "window must be positive",
                    ));
                }
                settings.message_context_window = value;
            }
            if let Some(value) = lorebook_scan_depth {
                if !lettuce_settings::LOREBOOK_SCAN_DEPTH_RANGE.contains(&value) {
                    return Err(invalid_field(
                        "lorebook_scan_depth",
                        "scan depth is outside its valid range",
                    ));
                }
                settings.lorebook_scan_depth = value;
            }
            "general"
        }
        dto::SettingsPatch::DynamicMemory { value } => {
            let value: lettuce_settings::DynamicMemorySettings = convert(value, "dynamic_memory")?;
            validate_memory(&value)?;
            if value.enabled && !settings.dynamic_memory.enabled {
                require_embedding(context)?;
                if stored.dynamic_memory_model_profile_id.is_none() {
                    stored.dynamic_memory_model_profile_id = stored.default_model_profile_id;
                }
            }
            settings.dynamic_memory = value;
            "dynamic_memory"
        }
        dto::SettingsPatch::GroupDynamicMemory { value } => {
            let value: Option<lettuce_settings::DynamicMemorySettings> =
                convert(value, "group_dynamic_memory")?;
            if let Some(value) = &value {
                validate_memory(value)?;
            }
            if value.as_ref().unwrap_or(&settings.dynamic_memory).enabled
                && !settings
                    .group_dynamic_memory
                    .as_ref()
                    .unwrap_or(&settings.dynamic_memory)
                    .enabled
            {
                require_embedding(context)?;
            }
            settings.group_dynamic_memory = value;
            "group_dynamic_memory"
        }
        dto::SettingsPatch::DynamicMemoryPrompts { value } => {
            settings.dynamic_memory_prompts = convert(value, "dynamic_memory_prompts")?;
            "dynamic_memory_prompts"
        }
        dto::SettingsPatch::DynamicMemorySampler { enabled } => {
            settings.dynamic_memory_llama_sampler_overwrite_enabled = enabled;
            "dynamic_memory_sampler"
        }
        dto::SettingsPatch::HelpMeReply { value } => {
            settings.help_me_reply = convert(value, "help_me_reply")?;
            "help_me_reply"
        }
        dto::SettingsPatch::CreationHelper { value } => {
            settings.creation_helper = convert(value, "creation_helper")?;
            "creation_helper"
        }
        dto::SettingsPatch::LorebookGenerator { value } => {
            if value
                .default_target_count
                .is_some_and(|count| !(5..=500).contains(&count))
                || value
                    .max_output_tokens
                    .is_some_and(|count| !(256..=262144).contains(&count))
            {
                return Err(invalid_field(
                    "lorebook_generator",
                    "generator choice is outside its valid range",
                ));
            }
            settings.lorebook_generator = convert(value, "lorebook_generator")?;
            "lorebook_generator"
        }
        dto::SettingsPatch::LorebookEntryGenerator { value } => {
            settings.lorebook_entry_generator = convert(value, "lorebook_entry_generator")?;
            "lorebook_entry_generator"
        }
        dto::SettingsPatch::CompanionSoulWriter { value } => {
            settings.companion_soul_writer = convert(value, "companion_soul_writer")?;
            "companion_soul_writer"
        }
        dto::SettingsPatch::ImageGeneration { value } => {
            let value: lettuce_settings::ImageGenerationSettings =
                convert(value, "image_generation")?;
            for (id, purpose, field) in [
                (
                    value.avatar_prompt_id,
                    crate::BuiltInPromptId::AvatarGeneration,
                    "image_generation.avatar_prompt_id",
                ),
                (
                    value.avatar_edit_prompt_id,
                    crate::BuiltInPromptId::AvatarEdit,
                    "image_generation.avatar_edit_prompt_id",
                ),
                (
                    value.scene_prompt_id,
                    crate::BuiltInPromptId::SceneGeneration,
                    "image_generation.scene_prompt_id",
                ),
                (
                    value.scene_writer_prompt_id,
                    crate::BuiltInPromptId::ScenePromptWriter,
                    "image_generation.scene_writer_prompt_id",
                ),
                (
                    value.design_reference_prompt_id,
                    crate::BuiltInPromptId::DesignReference,
                    "image_generation.design_reference_prompt_id",
                ),
            ] {
                if let Some(id) = id {
                    match lettuce_context::PromptRepository::lookup_exact(
                        context.backend().database(),
                        id,
                        purpose.purpose(),
                    )
                    .map_err(|_| api_error(ApiErrorCode::Internal, "prompt lookup failed"))?
                    {
                        lettuce_context::PromptLookupResult::Available { .. } => {}
                        _ => {
                            return Err(invalid_field(
                                field,
                                "choose an active prompt of the matching kind",
                            ));
                        }
                    }
                }
            }
            settings.image_generation = value;
            "image_generation"
        }
        dto::SettingsPatch::Embedding { value } => {
            if value.dimensions.is_some_and(|dimensions| {
                !lettuce_memory::MEMORY_EMBEDDING_DIMENSIONS.contains(&dimensions)
            }) {
                return Err(invalid_field(
                    "embedding.dimensions",
                    "embedding dimension is unsupported",
                ));
            }
            settings.embedding = convert(value, "embedding")?;
            "embedding"
        }
        dto::SettingsPatch::DeviceOnnx { .. } => {
            return Err(invalid_field(
                "device_onnx",
                "device patch requires its own revision",
            ));
        }
        dto::SettingsPatch::DeviceEmbedding {
            model_version,
            max_tokens,
            keep_model_loaded,
        } => {
            if max_tokens.is_some_and(|tokens| !(512..=8192).contains(&tokens)) {
                return Err(invalid_field(
                    "device_embedding.max_tokens",
                    "token window is outside its valid range",
                ));
            }
            *device_embedding = Some(lettuce_settings::DeviceEmbeddingSettings {
                model_version: convert(model_version, "device_embedding.model_version")?,
                max_tokens,
                keep_model_loaded,
            });
            "device_embedding"
        }
        dto::SettingsPatch::LocalRuntime {
            context_length,
            kv_cache_type,
        } => {
            settings.llama_default_context_length = context_length;
            settings.llama_default_kv_cache_type = convert(kv_cache_type, "kv_cache_type")?;
            "local_runtime"
        }
        dto::SettingsPatch::UiPreferences { changes } => {
            if changes.iter().any(|change| {
                matches!(
                    change,
                    dto::UiPreferenceChange::ChatAppearance { .. }
                        | dto::UiPreferenceChange::GroupChatAppearance { .. }
                )
            }) && !settings
                .ui_preferences
                .0
                .contains_key("appearanceInheritanceBaseline")
            {
                let baseline = settings
                    .ui_preferences
                    .0
                    .get("chatAppearance")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));
                settings
                    .ui_preferences
                    .0
                    .insert("appearanceInheritanceBaseline".to_owned(), baseline);
            }
            for mut change in changes {
                if let dto::UiPreferenceChange::LlamaSamplerPresets {
                    value: Some(presets),
                } = &mut change
                {
                    for preset in presets {
                        for value in [&mut preset.id, &mut preset.name].into_iter().flatten() {
                            *value = trim_preset_text(value).to_owned();
                        }
                    }
                }
                validate_ui_change(&change)?;
                let change = serde_json::to_value(change).map_err(|_| {
                    invalid_field("ui_preferences", "UI choice cannot be represented")
                })?;
                let key = change["key"]
                    .as_str()
                    .ok_or_else(|| invalid_field("ui_preferences", "UI key is missing"))?;
                let value = &change["value"];
                if value.is_null() {
                    settings.ui_preferences.0.remove(key);
                } else {
                    settings
                        .ui_preferences
                        .0
                        .insert(key.to_owned(), value.clone());
                }
            }
            "ui_preferences"
        }
        dto::SettingsPatch::Selections {
            default_model,
            default_prompt,
            dynamic_memory_model,
            group_speaker_model,
        } => {
            selection(
                &mut stored.default_model_profile_id,
                default_model,
                "default_model",
            )?;
            selection(
                &mut stored.default_prompt_document_id,
                default_prompt,
                "default_prompt",
            )?;
            selection(
                &mut stored.dynamic_memory_model_profile_id,
                dynamic_memory_model,
                "dynamic_memory_model",
            )?;
            selection(
                &mut stored.group_speaker_model_profile_id,
                group_speaker_model,
                "group_speaker_model",
            )?;
            "selections"
        }
    };
    if !settings.within_bounds() {
        return Err(invalid_field(section, "setting is outside its valid range"));
    }
    Ok(section)
}

pub async fn settings_update(
    context: &ApiContext,
    request: impl Into<dto::SettingsCommandInput<dto::SettingsUpdateRequest>>,
) -> Result<dto::SettingsView, ApiError> {
    let request = request
        .into()
        .into_result()
        .map_err(|error| invalid_field("request", &error))?;
    context
        .blocking(move |context| {
            let database = context.backend().database();
            let (mut stored, sampler, _, device_revision) =
                database.settings_snapshot().map_err(settings_error)?;
            let is_device = matches!(
                &request.patch,
                dto::SettingsPatch::DeviceEmbedding { .. } | dto::SettingsPatch::DeviceOnnx { .. }
            );
            let expected = if is_device {
                device_revision
            } else {
                stored.revision
            };
            if expected.get() != request.expected_revision {
                return Err(api_error(
                    ApiErrorCode::Conflict,
                    "settings revision is stale",
                ));
            }
            if let dto::SettingsPatch::DeviceOnnx {
                model,
                keep_model_loaded,
            } = request.patch
            {
                let model = match model {
                    dto::SettingsOnnxModel::Eidos => lettuce_settings::OnnxModelKind::Eidos,
                    dto::SettingsOnnxModel::Thymos => lettuce_settings::OnnxModelKind::Thymos,
                    dto::SettingsOnnxModel::Kokoro => lettuce_settings::OnnxModelKind::Kokoro,
                };
                let result = view(
                    database
                        .save_device_onnx_retention(model, keep_model_loaded, device_revision)
                        .map_err(settings_error)?,
                )?;
                return Ok(finish_committed(result, || {
                    super::content_filter::publish_settings_changes(context)
                }));
            }
            let mut device_embedding = None;
            let section = apply(context, &mut stored, request.patch, &mut device_embedding)?;
            let result = if let Some(embedding) = device_embedding {
                database.save_device_embedding(embedding, device_revision)
            } else {
                database.save_settings_snapshot(stored, sampler, section, context.now())
            }
            .map_err(settings_error)?;
            let result = view(result)?;
            Ok(finish_committed(result, || {
                super::content_filter::publish_settings_changes(context)
            }))
        })
        .await
}

pub async fn settings_sampler_defaults_update(
    context: &ApiContext,
    request: impl Into<dto::SettingsCommandInput<dto::SettingsSamplerDefaultsUpdateRequest>>,
) -> Result<dto::SettingsView, ApiError> {
    let request = request
        .into()
        .into_result()
        .map_err(|error| invalid_field("request", &error))?;
    validate_sampler_finite(&request.value)?;
    let sampler: ModelSettingsLayer = convert(request.value, "sampler_defaults")?;
    sampler
        .validate()
        .map_err(|error| invalid_field("sampler_defaults", error.to_string()))?;
    context
        .blocking(move |context| {
            let database = context.backend().database();
            let (stored, _, _, _) = database.settings_snapshot().map_err(settings_error)?;
            if stored.revision.get() != request.expected_revision {
                return Err(api_error(
                    ApiErrorCode::Conflict,
                    "settings revision is stale",
                ));
            }
            let result = view(
                database
                    .save_settings_snapshot(stored, sampler, "sampler_defaults", context.now())
                    .map_err(settings_error)?,
            )?;
            Ok(finish_committed(result, || {
                super::content_filter::publish_settings_changes(context)
            }))
        })
        .await
}

fn finite(values: impl IntoIterator<Item = Option<f64>>, field: &str) -> Result<(), ApiError> {
    if values.into_iter().flatten().any(|value| !value.is_finite()) {
        Err(invalid_field(field, "number must be finite"))
    } else {
        Ok(())
    }
}

pub(in crate::api) fn validate_sampler_finite(
    value: &dto::SettingsModelSettingsLayer,
) -> Result<(), ApiError> {
    finite(
        [
            value.chat_parameters.temperature,
            value.chat_parameters.top_p,
            value.chat_parameters.frequency_penalty,
            value.chat_parameters.presence_penalty,
            value.chat_parameters.repetition_penalty,
        ],
        "sampler_defaults",
    )?;
    finite(
        [
            value.chat_parameters.ollama.tfs_z,
            value.chat_parameters.ollama.typical_p,
            value.chat_parameters.ollama.min_p,
            value.chat_parameters.ollama.mirostat_tau,
            value.chat_parameters.ollama.mirostat_eta,
        ],
        "sampler_defaults",
    )?;
    finite(
        [
            value.llama_cpp.sampler.min_p,
            value.llama_cpp.sampler.typical_p,
            value.llama_cpp.sampler.top_n_sigma,
            value.llama_cpp.sampler.repeat_penalty,
            value.llama_cpp.sampler.dry_multiplier,
            value.llama_cpp.sampler.dry_base,
            value.llama_cpp.sampler.xtc_probability,
            value.llama_cpp.sampler.xtc_threshold,
            value.llama_cpp.sampler.adaptive_target,
            value.llama_cpp.sampler.adaptive_decay,
        ],
        "sampler_defaults",
    )?;
    finite(
        [
            value.llama_cpp.rope_freq_base,
            value.llama_cpp.rope_freq_scale,
            value.llama_cpp.dflash_min_probability,
        ],
        "sampler_defaults",
    )?;
    finite(
        [
            value.stable_diffusion.cfg_scale,
            value.stable_diffusion.denoising_strength,
            value.stable_diffusion.image_cfg_scale,
            value.stable_diffusion.distilled_guidance,
            value.stable_diffusion.eta,
            value.stable_diffusion.flow_shift,
            value.stable_diffusion.vae_tile_overlap,
            value.stable_diffusion.hires_scale,
            value.stable_diffusion.hires_denoising_strength,
            value.stable_diffusion.slg_scale,
            value.stable_diffusion.slg_layer_start,
            value.stable_diffusion.slg_layer_end,
        ],
        "sampler_defaults",
    )?;
    for lora in value.stable_diffusion.base_loras.iter().flatten() {
        finite([Some(lora.multiplier)], "sampler_defaults.base_loras")?;
    }
    Ok(())
}

fn trim_preset_text(value: &str) -> &str {
    value.trim_matches(|character| matches!(character, '\u{0009}'..='\u{000d}' | '\u{0020}' | '\u{00a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'))
}

fn validate_ui_change(change: &dto::UiPreferenceChange) -> Result<(), ApiError> {
    use dto::UiPreferenceChange;
    match change {
        UiPreferenceChange::SettingsCardOpacity { value } => {
            if value.is_some_and(|value| {
                !value.is_finite() || value.fract() != 0.0 || !(0.0..=100.0).contains(&value)
            }) {
                return Err(invalid_field(
                    "settingsCardOpacity",
                    "opacity must be an integer from 0 to 100",
                ));
            }
        }
        UiPreferenceChange::ThemeAccent { value: Some(value) } => {
            let digits = value.strip_prefix('#').unwrap_or_default();
            if !matches!(digits.len(), 3 | 6)
                || !digits.chars().all(|digit| digit.is_ascii_hexdigit())
            {
                return Err(invalid_field(
                    "themeAccent",
                    "accent must be a hex color such as #65c789",
                ));
            }
        }
        UiPreferenceChange::CustomColorPresets {
            value: Some(presets),
        } => {
            for preset in presets {
                let id = preset.id.as_deref().ok_or_else(|| {
                    invalid_field("customColorPresets.id", "preset id is required")
                })?;
                let _: uuid::Uuid = parse_id(id, "customColorPresets.id")?;
                if preset
                    .name
                    .as_deref()
                    .is_none_or(|name| name.trim().is_empty())
                    || preset.colors.is_none()
                    || preset
                        .created_at
                        .is_none_or(|time| !time.is_finite() || time < 0.0 || time.fract() != 0.0)
                {
                    return Err(invalid_field("customColorPresets", "preset is invalid"));
                }
                if preset.settings_card_opacity.is_some_and(|value| {
                    !value.is_finite() || value.fract() != 0.0 || !(0.0..=100.0).contains(&value)
                }) {
                    return Err(invalid_field(
                        "customColorPresets.settingsCardOpacity",
                        "opacity is invalid",
                    ));
                }
            }
        }
        UiPreferenceChange::Accessibility { value: Some(value) } => {
            for sound in [&value.send, &value.success, &value.failure]
                .into_iter()
                .flatten()
            {
                if sound
                    .volume
                    .is_some_and(|volume| !volume.is_finite() || !(0.0..=1.0).contains(&volume))
                {
                    return Err(invalid_field(
                        "accessibility.volume",
                        "sound volume must be from 0 to 1",
                    ));
                }
            }
        }
        UiPreferenceChange::ChatAppearance { value: Some(value) }
        | UiPreferenceChange::GroupChatAppearance { value: Some(value) } => {
            for (field, value, low, high) in [
                (
                    "chatColumnWidthPx",
                    value.chat_column_width_px,
                    400.0,
                    2400.0,
                ),
                ("backgroundDim", value.background_dim, 0.0, 80.0),
                ("backgroundBlur", value.background_blur, 0.0, 20.0),
                ("bubbleOpacity", value.bubble_opacity, 20.0, 100.0),
            ] {
                if value.is_some_and(|value| !value.is_finite() || !(low..=high).contains(&value)) {
                    return Err(invalid_field(
                        field,
                        "appearance value is outside its valid range",
                    ));
                }
            }
            if value
                .chat_column_width_px
                .is_some_and(|width| width.fract() != 0.0)
            {
                return Err(invalid_field(
                    "chatColumnWidthPx",
                    "column width must be an integer",
                ));
            }
            if let Some(slots) = &value.chat_widget_slots {
                for widget in slots
                    .left
                    .iter()
                    .flatten()
                    .chain(slots.right.iter().flatten())
                {
                    validate_widget(widget)?;
                }
            }
        }
        UiPreferenceChange::LlamaSamplerPresets {
            value: Some(presets),
        } => {
            for preset in presets {
                if preset
                    .id
                    .as_deref()
                    .is_none_or(|value| value.is_empty() || value.encode_utf16().count() > 128)
                    || preset
                        .name
                        .as_deref()
                        .is_none_or(|value| value.is_empty() || value.encode_utf16().count() > 64)
                    || preset.stages.is_none()
                {
                    return Err(invalid_field(
                        "llamaSamplerPresets",
                        "preset requires id, name and stages",
                    ));
                }
            }
        }
        UiPreferenceChange::NavItems { value: Some(items) } if items.is_empty() => {
            return Err(invalid_field("navItems", "navigation needs an item"));
        }
        _ => {}
    }
    Ok(())
}

fn validate_widget(widget: &dto::SettingsWidgetNode) -> Result<(), ApiError> {
    match widget {
        dto::SettingsWidgetNode::Box { children, .. } => {
            for child in children {
                validate_widget(child)?;
            }
        }
        dto::SettingsWidgetNode::StatTracker { stats, .. } => {
            for stat in stats {
                finite(
                    [Some(stat.value), stat.min, stat.max],
                    "chatAppearance.stats",
                )?;
                if stat.min.zip(stat.max).is_some_and(|(min, max)| max < min) {
                    return Err(invalid_field(
                        "chatAppearance.stats",
                        "stat bounds are reversed",
                    ));
                }
            }
        }
        dto::SettingsWidgetNode::Memory { limit, .. } => {
            finite([*limit], "chatAppearance.memory.limit")?;
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{convert, validate_memory};

    #[test]
    fn chapter_summary_settings_validation_and_contract_round_trip() {
        let defaults = lettuce_settings::DynamicMemorySettings::default();
        assert!(!defaults.chapter_summaries_enabled);
        assert_eq!(defaults.summary_token_budget, 1_536);
        assert_eq!(defaults.summary_chapter_size, 4);
        assert!(!defaults.summary_recall_enabled);
        assert_eq!(defaults.summary_recall_token_budget, 512);
        assert!(validate_memory(&defaults).is_ok());

        let raw_defaults = serde_json::to_value(&defaults).expect("serialize defaults");
        assert_eq!(raw_defaults["chapter_summaries_enabled"], false);
        assert_eq!(raw_defaults["summary_token_budget"], 1_536);
        assert_eq!(raw_defaults["summary_chapter_size"], 4);
        assert_eq!(raw_defaults["summary_recall_enabled"], false);
        assert_eq!(raw_defaults["summary_recall_token_budget"], 512);

        let dto: lettuce_contracts::SettingsDynamicMemorySettings =
            convert(defaults.clone(), "dynamic_memory").expect("to contract");
        let raw_dto = serde_json::to_value(&dto).expect("serialize contract");
        assert_eq!(raw_dto["chapter_summaries_enabled"], false);
        assert_eq!(raw_dto["summary_token_budget"], 1_536);
        assert_eq!(raw_dto["summary_chapter_size"], 4);
        assert_eq!(raw_dto["summary_recall_enabled"], false);
        assert_eq!(raw_dto["summary_recall_token_budget"], 512);
        let back: lettuce_settings::DynamicMemorySettings =
            convert(dto, "dynamic_memory").expect("from contract");
        assert_eq!(back, defaults);

        let mut zero_budget = defaults.clone();
        zero_budget.summary_token_budget = 0;
        assert!(validate_memory(&zero_budget).is_err());

        let mut zero_recall_budget = defaults.clone();
        zero_recall_budget.summary_recall_token_budget = 0;
        assert!(validate_memory(&zero_recall_budget).is_err());

        let mut small_chapter = defaults;
        small_chapter.summary_chapter_size = 1;
        assert!(validate_memory(&small_chapter).is_err());
    }
}
