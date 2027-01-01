use lettuce_transfer::{
    LegacyAsrMaterializationRequest, LegacyAsrPlan, LegacyAsrReceipt, LegacyCrop,
    LegacyDatabaseInventory, LegacyImageRecommendation, LegacyImportAdmission,
    LegacyImportAdmissionRequest, LegacyImportExecutionRequest, LegacyImportPlan,
    LegacyImportProviderSecretSource, LegacyImportReceipt, LegacyImportRepository,
    LegacyImportRepositoryError, LegacyImportSources, LegacyKeywordMatchMode,
    LegacyLorebookDetectionPolicy, LegacyLorebookPlan, LegacyMediaPlan, LegacyMediaUse,
    LegacyPendingProviderSecret, LegacyPersonaPlan, LegacyPromptPlan, LegacyProviderAccountOrigin,
    LegacyProviderModelPlan,
};
use lettuce_types::{ContentHash, LegacyImportRunId, TimestampMillis};

#[derive(Debug)]
pub struct LegacyImportAdmissionCoordinator<'a, R: ?Sized> {
    repository: &'a R,
}

#[derive(Debug)]
pub struct LegacyImportExecutionCoordinator<'a, R: ?Sized> {
    repository: &'a R,
}

#[derive(Debug)]
pub struct LegacyAsrImportCoordinator<'a, R: ?Sized> {
    repository: &'a R,
}

impl<'a, R: LegacyImportRepository + ?Sized> LegacyAsrImportCoordinator<'a, R> {
    #[must_use]
    pub const fn new(repository: &'a R) -> Self {
        Self { repository }
    }

    pub fn execute(
        &self,
        admission: &LegacyImportAdmission,
        plan: &LegacyImportPlan,
        completed_at: TimestampMillis,
    ) -> Result<LegacyAsrReceipt, LegacyImportRepositoryError> {
        let fingerprint = plan_fingerprint(plan);
        if fingerprint != admission.plan_fingerprint {
            return Err(LegacyImportRepositoryError::Conflict);
        }
        self.repository
            .materialize_asr(LegacyAsrMaterializationRequest {
                run_id: admission.run_id,
                plan_fingerprint: fingerprint,
                asr: plan.asr.clone(),
                media: plan.media.clone(),
                completed_at,
            })
    }
}

impl<'a, R: LegacyImportRepository + ?Sized> LegacyImportExecutionCoordinator<'a, R> {
    #[must_use]
    pub const fn new(repository: &'a R) -> Self {
        Self { repository }
    }

    pub fn execute(
        &self,
        admission: &LegacyImportAdmission,
        plan: &LegacyImportPlan,
        completed_at: TimestampMillis,
    ) -> Result<LegacyImportReceipt, LegacyImportRepositoryError> {
        let fingerprint = plan_fingerprint(plan);
        if fingerprint != admission.plan_fingerprint {
            return Err(LegacyImportRepositoryError::Conflict);
        }
        self.repository.materialize(LegacyImportExecutionRequest {
            run_id: admission.run_id,
            plan_fingerprint: fingerprint,
            provider_models: plan.provider_models.clone(),
            prompts: plan.prompts.clone(),
            personas: plan.personas.clone(),
            lorebooks: plan.lorebooks.clone(),
            media: plan.media.clone(),
            completed_at,
        })
    }
}

impl<'a, R: LegacyImportRepository + ?Sized> LegacyImportAdmissionCoordinator<'a, R> {
    #[must_use]
    pub const fn new(repository: &'a R) -> Self {
        Self { repository }
    }

    pub fn admit(
        &self,
        run_id: LegacyImportRunId,
        inventory: &LegacyDatabaseInventory,
        plan: &LegacyImportPlan,
        admitted_at: TimestampMillis,
    ) -> Result<LegacyImportAdmission, LegacyImportRepositoryError> {
        let LegacyImportPlan {
            provider_models,
            prompts,
            personas,
            lorebooks,
            asr,
            media,
            source_fingerprint,
            later_skips,
        } = plan;
        validate_plan(
            inventory,
            provider_models,
            prompts,
            personas,
            lorebooks,
            asr,
            media,
        )?;
        if !valid_later_skips(plan) {
            return Err(LegacyImportRepositoryError::InvalidInput);
        }
        self.repository.admit(LegacyImportAdmissionRequest {
            run_id,
            source_schema_version: inventory.schema_version,
            inventory_fingerprint: inventory_fingerprint(inventory),
            plan_fingerprint: plan_fingerprint(plan),
            source_fingerprint: source_fingerprint.clone(),
            sources: LegacyImportSources {
                provider_account_ids: provider_models
                    .provider_accounts
                    .iter()
                    .map(|provider| provider.id)
                    .collect(),
                model_profile_ids: provider_models
                    .model_profiles
                    .iter()
                    .map(|model| model.id)
                    .collect(),
                prompt_ids: prompts
                    .prompts
                    .iter()
                    .map(|prompt| prompt.source_id.clone())
                    .collect(),
                built_in_prompt_ids: prompts
                    .prompts
                    .iter()
                    .filter(|prompt| unedited_built_in(prompt))
                    .map(|prompt| prompt.source_id.clone())
                    .collect(),
                provider_secrets: provider_models
                    .provider_accounts
                    .iter()
                    .flat_map(|provider| {
                        provider.pending_secrets.iter().cloned().map(|secret| {
                            LegacyImportProviderSecretSource {
                                provider_account_id: provider.id,
                                secret,
                            }
                        })
                    })
                    .collect(),
                persona_ids: personas.personas.iter().map(|persona| persona.id).collect(),
                lorebook_ids: lorebooks
                    .lorebooks
                    .iter()
                    .map(|lorebook| lorebook.id)
                    .collect(),
                lorebook_entry_ids: lorebooks
                    .lorebooks
                    .iter()
                    .flat_map(|lorebook| lorebook.entries.iter().map(|entry| entry.id))
                    .collect(),
                asr_vocabulary_ids: asr
                    .vocabulary
                    .iter()
                    .map(|candidate| candidate.source_id)
                    .collect(),
                asr_correction_ids: asr
                    .corrections
                    .iter()
                    .map(|candidate| candidate.source_id)
                    .collect(),
                asr_ignored_suggestion_ids: asr
                    .ignored_suggestions
                    .iter()
                    .map(|candidate| candidate.source_id)
                    .collect(),
                asr_voice_example_ids: asr
                    .voice_examples
                    .iter()
                    .map(|candidate| candidate.source_id)
                    .collect(),
                media: media
                    .media
                    .iter()
                    .map(|candidate| lettuce_transfer::LegacyImportMediaSource {
                        relative_path: candidate.relative_path.clone(),
                        byte_len: candidate.byte_len,
                        content_hash: candidate.content_hash.clone(),
                    })
                    .collect(),
            },
            skips: {
                let mut skips = provider_models.skipped.clone();
                skips.extend(media.skipped.iter().cloned());
                skips.extend(personas.skipped.iter().cloned());
                skips.extend(lorebooks.skipped.iter().cloned());
                skips.extend(prompts.skipped.iter().cloned());
                skips.extend(later_skips.iter().cloned());
                skips.sort();
                skips
            },
            admitted_at,
        })
    }
}

fn valid_later_skips(plan: &LegacyImportPlan) -> bool {
    let sealed = [
        &plan.provider_models.skipped,
        &plan.prompts.skipped,
        &plan.personas.skipped,
        &plan.lorebooks.skipped,
        &plan.media.skipped,
    ]
    .into_iter()
    .flatten()
    .map(|skip| (skip.kind, skip.source_key.as_str()))
    .collect::<std::collections::BTreeSet<_>>();
    plan.later_skips
        .windows(2)
        .all(|pair| (pair[0].kind, &pair[0].source_key) < (pair[1].kind, &pair[1].source_key))
        && plan.later_skips.iter().all(|skip| {
            !skip.source_key.trim().is_empty()
                && !sealed.contains(&(skip.kind, skip.source_key.as_str()))
        })
}

fn validate_plan(
    inventory: &LegacyDatabaseInventory,
    provider_models: &LegacyProviderModelPlan,
    prompts: &LegacyPromptPlan,
    personas: &LegacyPersonaPlan,
    lorebooks: &LegacyLorebookPlan,
    asr: &LegacyAsrPlan,
    media: &LegacyMediaPlan,
) -> Result<(), LegacyImportRepositoryError> {
    let persona_count = u64::try_from(personas.personas.len())
        .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
    let lorebook_count = u64::try_from(lorebooks.lorebooks.len())
        .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
    let provider_count = provider_models
        .provider_accounts
        .iter()
        .filter(|provider| provider.origin == LegacyProviderAccountOrigin::Stored)
        .count();
    let provider_count =
        u64::try_from(provider_count).map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
    let model_count = u64::try_from(provider_models.model_profiles.len())
        .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
    let prompt_count = u64::try_from(prompts.prompts.len())
        .map_err(|_| LegacyImportRepositoryError::InvalidInput)?;
    let total_bytes = media.media.iter().try_fold(0_u64, |total, candidate| {
        total.checked_add(candidate.byte_len)
    });
    if inventory.schema_version == 0
        || inventory.personas != persona_count
        || inventory.lorebooks != lorebook_count
        || inventory.provider_accounts != provider_count
        || inventory.models != model_count
        || inventory.prompts != prompt_count
        || !valid_provider_model_plan(provider_models)
        || !valid_prompt_plan(prompts)
        || !valid_asr_plan(asr)
        || !valid_asr_media_plan(asr, media)
        || total_bytes != Some(media.total_bytes)
        || !valid_media_skips(media, personas, lorebooks)
        || !valid_persona_bindings(personas, lorebooks)
        || !valid_lorebook_skips(lorebooks)
    {
        return Err(LegacyImportRepositoryError::InvalidInput);
    }
    Ok(())
}

fn legacy_value_skip(skip: &lettuce_transfer::LegacyImportSkip, prefixes: &[&str]) -> bool {
    use lettuce_transfer::LegacyImportSkipReason::{MalformedLegacyValue, UnknownLegacyValue};
    const FALLBACKS: [(&str, lettuce_transfer::LegacyImportSkipReason); 23] = [
        ("provider_credentials.config", MalformedLegacyValue),
        (
            "provider_credentials.config.sproutUrl",
            MalformedLegacyValue,
        ),
        ("provider_credentials.headers", MalformedLegacyValue),
        ("provider_credentials.base_url", MalformedLegacyValue),
        ("provider_credentials.label", MalformedLegacyValue),
        ("models.display_name", MalformedLegacyValue),
        ("prompt_templates.name", MalformedLegacyValue),
        ("personas.title", MalformedLegacyValue),
        ("personas.is_default", MalformedLegacyValue),
        ("personas.nickname", MalformedLegacyValue),
        ("lorebooks.name", MalformedLegacyValue),
        ("provider_credentials.provider_id", UnknownLegacyValue),
        ("models.provider_id", UnknownLegacyValue),
        ("models.input_scopes", MalformedLegacyValue),
        ("models.output_scopes", MalformedLegacyValue),
        ("models.advanced_model_settings", MalformedLegacyValue),
        ("prompt_templates.prompt_type", UnknownLegacyValue),
        ("prompt_templates.entries", MalformedLegacyValue),
        ("personas.design_reference_image_ids", MalformedLegacyValue),
        ("personas.active_lorebook_ids", MalformedLegacyValue),
        ("lorebooks.keyword_detection_mode", UnknownLegacyValue),
        ("lorebook_entries.keywords", MalformedLegacyValue),
        ("lorebook_entries.keyword_match_mode", UnknownLegacyValue),
    ];
    skip.kind == lettuce_transfer::LegacyImportSkipKind::LegacyValue
        && skip.source_key.split_once(':').is_some_and(|(field, row)| {
            !row.trim().is_empty()
                && prefixes.iter().any(|prefix| field.starts_with(prefix))
                && FALLBACKS
                    .iter()
                    .any(|(allowed, reason)| *allowed == field && *reason == skip.reason)
        })
}

fn valid_prompt_plan(plan: &LegacyPromptPlan) -> bool {
    let prompt_ids = plan
        .prompts
        .iter()
        .map(|prompt| prompt.source_id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    prompt_ids.len() == plan.prompts.len()
        && plan
            .skipped
            .windows(2)
            .all(|pair| (pair[0].kind, &pair[0].source_key) < (pair[1].kind, &pair[1].source_key))
        && plan.skipped.iter().all(|skip| {
            legacy_value_skip(skip, &["prompt_templates."])
                || (skip.kind == lettuce_transfer::LegacyImportSkipKind::PromptReference
                    && skip.reason == lettuce_transfer::LegacyImportSkipReason::MissingPrompt
                    && plan.default_prompt_source_id.is_none()
                    && skip
                        .source_key
                        .strip_prefix("settings.prompt_template_id:")
                        .is_some_and(|stale| {
                            !stale.trim().is_empty() && !prompt_ids.contains(stale)
                        }))
                || (skip.kind == lettuce_transfer::LegacyImportSkipKind::PromptReference
                    && matches!(
                        skip.reason,
                        lettuce_transfer::LegacyImportSkipReason::MissingPrompt
                            | lettuce_transfer::LegacyImportSkipReason::IncompatibleReference
                    )
                    && skip.source_key.split_once(':').is_some_and(|(field, row)| {
                        !row.trim().is_empty()
                            && (field.starts_with("settings.advanced_settings.")
                                || field == "models.prompt_template_id")
                    }))
        })
        && plan.prompts.iter().all(|prompt| {
            !prompt.source_id.trim().is_empty()
                && prompt.purpose != lettuce_context::PromptPurpose::Undefined
                && prompt.created_at <= prompt.updated_at
                && prompt.entries.iter().all(|entry| {
                    !entry.source_id.trim().is_empty() && entry.draft.validate().is_ok()
                })
                && prompt
                    .entries
                    .iter()
                    .map(|entry| entry.source_id.as_str())
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    == prompt.entries.len()
        })
}

fn valid_asr_plan(plan: &LegacyAsrPlan) -> bool {
    let vocabulary_ids = plan
        .vocabulary
        .iter()
        .map(|candidate| candidate.source_id)
        .collect::<std::collections::BTreeSet<_>>();
    let correction_ids = plan
        .corrections
        .iter()
        .map(|candidate| candidate.source_id)
        .collect::<std::collections::BTreeSet<_>>();
    let ignored_ids = plan
        .ignored_suggestions
        .iter()
        .map(|candidate| candidate.source_id)
        .collect::<std::collections::BTreeSet<_>>();
    let voice_ids = plan
        .voice_examples
        .iter()
        .map(|candidate| candidate.source_id)
        .collect::<std::collections::BTreeSet<_>>();
    vocabulary_ids.len() == plan.vocabulary.len()
        && correction_ids.len() == plan.corrections.len()
        && ignored_ids.len() == plan.ignored_suggestions.len()
        && voice_ids.len() == plan.voice_examples.len()
        && vocabulary_ids.iter().all(|id| *id > 0)
        && correction_ids.iter().all(|id| *id > 0)
        && ignored_ids.iter().all(|id| *id > 0)
        && voice_ids.iter().all(|id| *id > 0)
        && plan.voice_examples.iter().all(|candidate| {
            candidate
                .vocabulary_source_id
                .is_none_or(|id| vocabulary_ids.contains(&id))
                && candidate
                    .correction_source_id
                    .is_none_or(|id| correction_ids.contains(&id))
        })
}

fn valid_asr_media_plan(asr: &LegacyAsrPlan, media: &LegacyMediaPlan) -> bool {
    let examples = asr
        .voice_examples
        .iter()
        .map(|candidate| (candidate.source_id, candidate.audio.locator.as_str()))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut found = std::collections::BTreeSet::new();
    for candidate in &media.media {
        for media_use in &candidate.uses {
            if let LegacyMediaUse::AsrVoiceExample { source_id } = media_use
                && (examples.get(source_id).copied() != Some(candidate.source_locator.as_str())
                    || !found.insert(*source_id))
            {
                return false;
            }
        }
    }
    found.len() == examples.len()
}

fn valid_lorebook_skips(lorebooks: &LegacyLorebookPlan) -> bool {
    lorebooks.lorebooks.iter().all(|lorebook| {
        lorebook.entries.iter().all(|entry| {
            entry.match_mode != LegacyKeywordMatchMode::Regex
                || entry.keywords.iter().all(|keyword| {
                    lettuce_context::validate_regex_keyword(keyword, entry.case_sensitive).is_ok()
                })
        })
    }) && lorebooks
        .skipped
        .windows(2)
        .all(|pair| (pair[0].kind, &pair[0].source_key) < (pair[1].kind, &pair[1].source_key))
        && lorebooks.skipped.iter().all(|skip| {
            legacy_value_skip(skip, &["lorebooks.", "lorebook_entries."])
                || skip.kind == lettuce_transfer::LegacyImportSkipKind::LorebookEntryKeyword
                    && skip.reason == lettuce_transfer::LegacyImportSkipReason::InvalidRegex
                    && skip
                        .source_key
                        .split_once(':')
                        .is_some_and(|(entry_id, index)| {
                            index
                                .parse::<usize>()
                                .is_ok_and(|parsed| parsed.to_string() == index)
                                && lorebooks.lorebooks.iter().any(|lorebook| {
                                    lorebook.entries.iter().any(|entry| {
                                        entry.id.to_string() == entry_id
                                            && entry.match_mode == LegacyKeywordMatchMode::Regex
                                    })
                                })
                        })
        })
}

fn valid_persona_bindings(personas: &LegacyPersonaPlan, lorebooks: &LegacyLorebookPlan) -> bool {
    let known = lorebooks
        .lorebooks
        .iter()
        .map(|lorebook| lorebook.id)
        .collect::<std::collections::BTreeSet<_>>();
    personas.personas.iter().all(|persona| {
        persona
            .active_lorebook_ids
            .iter()
            .all(|lorebook_id| known.contains(lorebook_id))
            && persona
                .active_lorebook_ids
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                == persona.active_lorebook_ids.len()
    }) && personas
        .skipped
        .windows(2)
        .all(|pair| (pair[0].kind, &pair[0].source_key) < (pair[1].kind, &pair[1].source_key))
        && personas.skipped.iter().all(|skip| {
            legacy_value_skip(skip, &["personas."])
                || skip.kind == lettuce_transfer::LegacyImportSkipKind::PersonaLorebookBinding
                    && skip.reason == lettuce_transfer::LegacyImportSkipReason::MissingLorebook
                    && skip
                        .source_key
                        .split_once(':')
                        .is_some_and(|(persona_id, lorebook_id)| {
                            personas.personas.iter().any(|persona| {
                                persona.id.to_string() == persona_id
                                    && persona
                                        .active_lorebook_ids
                                        .iter()
                                        .all(|bound| bound.to_string() != lorebook_id)
                            }) && !known.iter().any(|known| known.to_string() == lorebook_id)
                        })
        })
}

/// Attachments and playground images the media plan could not import:
/// missing or unusable files, labels it shortened, the reference limit.
fn recorded_conversation_or_playground_media(skip: &lettuce_transfer::LegacyImportSkip) -> bool {
    use lettuce_transfer::LegacyImportSkipReason::{MalformedLegacyValue, MissingMediaFile};
    skip.kind == lettuce_transfer::LegacyImportSkipKind::LegacyValue
        && matches!(skip.reason, MissingMediaFile | MalformedLegacyValue)
        && skip.source_key.split_once(':').is_some_and(|(field, row)| {
            !row.trim().is_empty()
                && matches!(
                    field,
                    "messages.attachments"
                        | "messages.attachments.filename"
                        | "messages.attachments.limit"
                        | "playground_generations.images"
                        | "sessions.background_image_path"
                        | "sessions.background_image_path.limit"
                        | "group_sessions.background_image_path"
                        | "group_sessions.background_image_path.limit"
                )
        })
}

fn valid_media_skips(
    media: &LegacyMediaPlan,
    personas: &LegacyPersonaPlan,
    lorebooks: &LegacyLorebookPlan,
) -> bool {
    use lettuce_transfer::LegacyImportSkipKind::{
        LorebookAvatar, PersonaAvatar, PersonaDesignReference,
    };
    let persona = |id: &str| {
        personas
            .personas
            .iter()
            .find(|persona| persona.id.to_string() == id)
    };
    media
        .skipped
        .windows(2)
        .all(|pair| (pair[0].kind, &pair[0].source_key) < (pair[1].kind, &pair[1].source_key))
        && media.skipped.iter().all(|skip| {
            recorded_conversation_or_playground_media(skip)
                || matches!(
                    skip.reason,
                    lettuce_transfer::LegacyImportSkipReason::MissingMediaFile
                        | lettuce_transfer::LegacyImportSkipReason::MalformedLegacyValue
                ) && match skip.kind {
                    PersonaAvatar => persona(&skip.source_key).is_some_and(|persona| {
                        persona.avatar.is_none() && persona.avatar_crop.is_none()
                    }),
                    PersonaDesignReference => {
                        skip.source_key
                            .split_once(':')
                            .is_some_and(|(id, locator)| {
                                persona(id).is_some_and(|persona| {
                                    persona
                                        .design_references
                                        .iter()
                                        .all(|reference| reference.locator != locator)
                                })
                            })
                    }
                    LorebookAvatar => lorebooks.lorebooks.iter().any(|lorebook| {
                        lorebook.id.to_string() == skip.source_key && lorebook.avatar.is_none()
                    }),
                    lettuce_transfer::LegacyImportSkipKind::CharacterMedia
                    | lettuce_transfer::LegacyImportSkipKind::GroupMedia => {
                        skip.source_key.split_once(':').is_some_and(|(id, slot)| {
                            uuid::Uuid::parse_str(id).is_ok() && !slot.is_empty()
                        })
                    }
                    _ => false,
                }
        })
}

fn valid_provider_model_plan(plan: &LegacyProviderModelPlan) -> bool {
    let provider_ids = plan
        .provider_accounts
        .iter()
        .map(|provider| provider.id)
        .collect::<std::collections::BTreeSet<_>>();
    let model_ids = plan
        .model_profiles
        .iter()
        .map(|model| model.id)
        .collect::<std::collections::BTreeSet<_>>();
    provider_ids.len() == plan.provider_accounts.len()
        && model_ids.len() == plan.model_profiles.len()
        && plan.provider_accounts.iter().all(|provider| {
            provider
                .pending_secrets
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                == provider.pending_secrets.len()
        })
        && plan
            .model_profiles
            .iter()
            .all(|model| provider_ids.contains(&model.provider_account_id))
        && plan
            .default_provider_account_id
            .is_none_or(|id| provider_ids.contains(&id))
        && plan
            .default_model_profile_id
            .is_none_or(|id| model_ids.contains(&id))
        && plan
            .skipped
            .windows(2)
            .all(|pair| (pair[0].kind, &pair[0].source_key) < (pair[1].kind, &pair[1].source_key))
        && plan.skipped.iter().all(|skip| {
            matches!(
                skip.kind,
                lettuce_transfer::LegacyImportSkipKind::SettingsDefaultProviderAccount
                    | lettuce_transfer::LegacyImportSkipKind::SettingsDefaultModelProfile
            ) || legacy_value_skip(skip, &["provider_credentials.", "models."])
                || (skip.kind == lettuce_transfer::LegacyImportSkipKind::ModelReference
                    && matches!(
                        skip.reason,
                        lettuce_transfer::LegacyImportSkipReason::MissingModelProfile
                            | lettuce_transfer::LegacyImportSkipReason::IncompatibleReference
                    )
                    && skip.source_key.split_once(':').is_some_and(|(field, row)| {
                        field.starts_with("settings.advanced_settings.") && !row.trim().is_empty()
                    }))
                || (skip.kind == lettuce_transfer::LegacyImportSkipKind::ModelProfile
                    && skip.reason
                        == lettuce_transfer::LegacyImportSkipReason::MissingProviderAccount
                    && skip
                        .source_key
                        .parse::<lettuce_types::ModelProfileId>()
                        .is_ok_and(|id| !model_ids.contains(&id)))
        })
}

fn write_skips(hash: &mut Fingerprint, skips: &[lettuce_transfer::LegacyImportSkip]) {
    hash.u64(skips.len() as u64);
    for skip in skips {
        hash.u32(match skip.kind {
            lettuce_transfer::LegacyImportSkipKind::SettingsDefaultProviderAccount => 2,
            lettuce_transfer::LegacyImportSkipKind::SettingsDefaultModelProfile => 3,
            lettuce_transfer::LegacyImportSkipKind::PersonaAvatar => 4,
            lettuce_transfer::LegacyImportSkipKind::PersonaDesignReference => 5,
            lettuce_transfer::LegacyImportSkipKind::LorebookAvatar => 6,
            lettuce_transfer::LegacyImportSkipKind::PersonaLorebookBinding => 7,
            lettuce_transfer::LegacyImportSkipKind::LorebookEntryKeyword => 8,
            lettuce_transfer::LegacyImportSkipKind::LegacyValue => 9,
            lettuce_transfer::LegacyImportSkipKind::ModelReference => 10,
            lettuce_transfer::LegacyImportSkipKind::PromptReference => 11,
            lettuce_transfer::LegacyImportSkipKind::SceneReference => 12,
            lettuce_transfer::LegacyImportSkipKind::ChatTemplateReference => 13,
            lettuce_transfer::LegacyImportSkipKind::LorebookReference => 14,
            lettuce_transfer::LegacyImportSkipKind::CharacterReference => 15,
            lettuce_transfer::LegacyImportSkipKind::PersonaReference => 16,
            lettuce_transfer::LegacyImportSkipKind::MessageVariantReference => 17,
            lettuce_transfer::LegacyImportSkipKind::ModelProfile => 18,
            lettuce_transfer::LegacyImportSkipKind::GroupProfile => 19,
            lettuce_transfer::LegacyImportSkipKind::GroupReference => 20,
            lettuce_transfer::LegacyImportSkipKind::CharacterMedia => 21,
            lettuce_transfer::LegacyImportSkipKind::GroupMedia => 22,
            lettuce_transfer::LegacyImportSkipKind::VoiceReference => 23,
            lettuce_transfer::LegacyImportSkipKind::SessionLink => 24,
            lettuce_transfer::LegacyImportSkipKind::MessageConflict => 25,
        });
        hash.text(&skip.source_key);
        hash.u32(match skip.reason {
            lettuce_transfer::LegacyImportSkipReason::MissingProviderAccount => 1,
            lettuce_transfer::LegacyImportSkipReason::MissingModelProfile => 2,
            lettuce_transfer::LegacyImportSkipReason::MissingMediaFile => 3,
            lettuce_transfer::LegacyImportSkipReason::MissingLorebook => 4,
            lettuce_transfer::LegacyImportSkipReason::InvalidRegex => 5,
            lettuce_transfer::LegacyImportSkipReason::MalformedLegacyValue => 6,
            lettuce_transfer::LegacyImportSkipReason::UnknownLegacyValue => 7,
            lettuce_transfer::LegacyImportSkipReason::MissingPrompt => 8,
            lettuce_transfer::LegacyImportSkipReason::MissingScene => 9,
            lettuce_transfer::LegacyImportSkipReason::MissingSceneVariant => 10,
            lettuce_transfer::LegacyImportSkipReason::MissingChatTemplate => 11,
            lettuce_transfer::LegacyImportSkipReason::MissingCharacter => 12,
            lettuce_transfer::LegacyImportSkipReason::MissingPersona => 13,
            lettuce_transfer::LegacyImportSkipReason::MissingMessageVariant => 14,
            lettuce_transfer::LegacyImportSkipReason::UndersizedGroup => 15,
            lettuce_transfer::LegacyImportSkipReason::MissingGroup => 16,
            lettuce_transfer::LegacyImportSkipReason::MissingUserVoice => 17,
            lettuce_transfer::LegacyImportSkipReason::IncompatibleReference => 18,
            lettuce_transfer::LegacyImportSkipReason::MissingSession => 19,
            lettuce_transfer::LegacyImportSkipReason::MissingMessage => 20,
            lettuce_transfer::LegacyImportSkipReason::NoForkPoint => 21,
        });
    }
}

struct Fingerprint(blake3::Hasher);

impl Fingerprint {
    fn new(domain: &str) -> Self {
        let mut hasher = blake3::Hasher::new();
        write_bytes(&mut hasher, domain.as_bytes());
        Self(hasher)
    }

    fn bytes(&mut self, value: &[u8]) {
        write_bytes(&mut self.0, value);
    }

    fn text(&mut self, value: &str) {
        self.bytes(value.as_bytes());
    }

    fn bool(&mut self, value: bool) {
        self.bytes(&[u8::from(value)]);
    }

    fn u32(&mut self, value: u32) {
        self.bytes(&value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.bytes(&value.to_le_bytes());
    }

    fn i32(&mut self, value: i32) {
        self.bytes(&value.to_le_bytes());
    }

    fn i64(&mut self, value: i64) {
        self.bytes(&value.to_le_bytes());
    }

    fn f64(&mut self, value: f64) {
        self.u64(value.to_bits());
    }

    fn option<T>(&mut self, value: Option<&T>, write: impl FnOnce(&mut Self, &T)) {
        self.bool(value.is_some());
        if let Some(value) = value {
            write(self, value);
        }
    }

    fn finish(self) -> ContentHash {
        ContentHash::parse(self.0.finalize().to_hex().to_string())
            .expect("BLAKE3 always produces a valid content hash")
    }
}

fn write_bytes(hasher: &mut blake3::Hasher, value: &[u8]) {
    hasher.update(&(value.len() as u64).to_le_bytes());
    hasher.update(value);
}

fn inventory_fingerprint(inventory: &LegacyDatabaseInventory) -> ContentHash {
    let mut hash = Fingerprint::new("lettuce-legacy-inventory-v1");
    hash.u32(inventory.schema_version);
    hash.u64(inventory.provider_accounts);
    hash.u64(inventory.models);
    hash.u64(inventory.prompts);
    hash.u64(inventory.personas);
    hash.u64(inventory.characters);
    hash.u64(inventory.lorebooks);
    hash.u64(inventory.chat_templates);
    hash.u64(inventory.direct_conversations);
    hash.u64(inventory.group_profiles);
    hash.u64(inventory.group_conversations);
    hash.finish()
}

pub(crate) fn plan_fingerprint(plan: &LegacyImportPlan) -> ContentHash {
    let LegacyImportPlan {
        provider_models,
        prompts,
        personas,
        lorebooks,
        asr,
        media,
        source_fingerprint,
        later_skips,
    } = plan;
    let mut hash = Fingerprint::new("lettuce-legacy-import-plan-v6");
    hash.u64(provider_models.provider_accounts.len() as u64);
    for provider in &provider_models.provider_accounts {
        hash.text(&provider.id.to_string());
        hash.u32(match provider.origin {
            LegacyProviderAccountOrigin::Stored => 1,
            LegacyProviderAccountOrigin::BuiltInLlamaCpp => 2,
        });
        hash.text(&provider.secret_owner_id.as_uuid().to_string());
        hash.text(&provider.provider_kind);
        hash.bytes(&serde_json::to_vec(&provider.protocol).expect("provider protocol serializes"));
        hash.text(&provider.label);
        hash.option(provider.endpoint.as_ref(), |hash, value| hash.text(value));
        hash.bool(provider.enabled);
        hash.bool(provider.streaming_enabled);
        hash.bool(provider.allow_invalid_tls);
        hash.option(provider.default_model.as_ref(), |hash, value| {
            hash.text(value)
        });
        hash.bytes(&serde_json::to_vec(&provider.config).expect("provider config serializes"));
        hash.u64(provider.pending_secrets.len() as u64);
        for secret in &provider.pending_secrets {
            match secret {
                LegacyPendingProviderSecret::ApiKey => hash.u32(1),
                LegacyPendingProviderSecret::Header { name } => {
                    hash.u32(2);
                    hash.text(name.as_str());
                }
                LegacyPendingProviderSecret::SproutApiKey => hash.u32(3),
            }
        }
        hash.u64(provider.deferred_config_fields.len() as u64);
        for field in &provider.deferred_config_fields {
            hash.text(field);
        }
        hash.i64(provider.created_at.get());
        hash.i64(provider.updated_at.get());
    }
    hash.u64(provider_models.model_profiles.len() as u64);
    for model in &provider_models.model_profiles {
        hash.text(&model.id.to_string());
        hash.text(&model.provider_account_id.to_string());
        hash.text(&model.source_provider_kind);
        hash.text(&model.source_provider_label);
        hash.text(&model.external_model_id);
        hash.text(&model.display_name);
        hash.bytes(&serde_json::to_vec(&model.kind).expect("model kind serializes"));
        hash.bytes(&serde_json::to_vec(&model.config).expect("model config serializes"));
        hash.option(model.prompt_template_id.as_ref(), |hash, value| {
            hash.text(value)
        });
        hash.option(model.deprecated_system_prompt.as_ref(), |hash, value| {
            hash.text(value)
        });
        hash.u64(model.deferred_advanced_fields.len() as u64);
        for field in &model.deferred_advanced_fields {
            hash.text(field);
        }
        hash.i64(model.created_at.get());
    }
    hash.option(
        provider_models.default_provider_account_id.as_ref(),
        |hash, value| hash.text(&value.to_string()),
    );
    hash.option(
        provider_models.default_model_profile_id.as_ref(),
        |hash, value| hash.text(&value.to_string()),
    );
    write_skips(&mut hash, &provider_models.skipped);
    hash.u64(prompts.prompts.len() as u64);
    for prompt in &prompts.prompts {
        hash.text(&prompt.source_id);
        hash.text(&prompt.name);
        hash.bytes(&serde_json::to_vec(&prompt.purpose).expect("prompt purpose serializes"));
        hash.u64(prompt.entries.len() as u64);
        for entry in &prompt.entries {
            hash.text(&entry.source_id);
            hash.bytes(&serde_json::to_vec(&entry.draft).expect("prompt entry serializes"));
        }
        hash.bool(prompt.condense);
        hash.i64(prompt.created_at.get());
        hash.i64(prompt.updated_at.get());
    }
    hash.option(prompts.default_prompt_source_id.as_ref(), |hash, value| {
        hash.text(value)
    });
    write_skips(&mut hash, &prompts.skipped);
    hash.option(prompts.deprecated_system_prompt.as_ref(), |hash, value| {
        hash.text(value)
    });
    hash.u64(personas.personas.len() as u64);
    for persona in &personas.personas {
        hash.text(&persona.id.to_string());
        hash.text(&persona.title);
        hash.text(&persona.description);
        hash.option(persona.nickname.as_ref(), |hash, value| hash.text(value));
        hash.option(persona.avatar.as_ref(), |hash, value| {
            hash.text(&value.locator)
        });
        hash.option(persona.avatar_crop.as_ref(), write_crop);
        hash.option(persona.design_description.as_ref(), |hash, value| {
            hash.text(value)
        });
        hash.u64(persona.design_references.len() as u64);
        for reference in &persona.design_references {
            hash.text(&reference.locator);
        }
        hash.option(persona.image_recommendation.as_ref(), write_recommendation);
        hash.u64(persona.active_lorebook_ids.len() as u64);
        for lorebook_id in &persona.active_lorebook_ids {
            hash.text(&lorebook_id.to_string());
        }
        hash.i64(persona.created_at.get());
        hash.i64(persona.updated_at.get());
    }
    hash.option(personas.default_persona_id.as_ref(), |hash, value| {
        hash.text(&value.to_string())
    });
    write_skips(&mut hash, &personas.skipped);
    hash.u64(lorebooks.lorebooks.len() as u64);
    for lorebook in &lorebooks.lorebooks {
        hash.text(&lorebook.id.to_string());
        hash.text(&lorebook.name);
        hash.option(lorebook.avatar.as_ref(), |hash, value| {
            hash.text(&value.locator)
        });
        hash.u32(match lorebook.detection_policy {
            LegacyLorebookDetectionPolicy::RecentMessageWindow => 1,
            LegacyLorebookDetectionPolicy::LatestUserMessage => 2,
        });
        hash.u64(lorebook.entries.len() as u64);
        for entry in &lorebook.entries {
            hash.text(&entry.id.to_string());
            hash.text(&entry.title);
            hash.bool(entry.enabled);
            hash.bool(entry.always_active);
            hash.u64(entry.keywords.len() as u64);
            for keyword in &entry.keywords {
                hash.text(keyword);
            }
            hash.bool(entry.case_sensitive);
            hash.u32(match entry.match_mode {
                LegacyKeywordMatchMode::Literal => 1,
                LegacyKeywordMatchMode::Regex => 2,
            });
            hash.text(&entry.content);
            hash.i32(entry.priority);
            hash.i32(entry.display_order);
            hash.i64(entry.created_at.get());
            hash.i64(entry.updated_at.get());
        }
        hash.i64(lorebook.created_at.get());
        hash.i64(lorebook.updated_at.get());
    }
    write_skips(&mut hash, &lorebooks.skipped);
    write_asr_plan(&mut hash, asr);
    write_skips(&mut hash, &media.skipped);
    hash.option(source_fingerprint.as_ref(), |hash, value| {
        hash.text(value.as_str())
    });
    write_skips(&mut hash, later_skips);
    hash.u64(media.media.len() as u64);
    for candidate in &media.media {
        hash.text(&candidate.relative_path);
        hash.text(&candidate.source_locator);
        hash.u64(candidate.byte_len);
        hash.text(candidate.content_hash.as_str());
        hash.u64(candidate.uses.len() as u64);
        for media_use in &candidate.uses {
            match media_use {
                LegacyMediaUse::PersonaAvatar { persona_id } => {
                    hash.u32(1);
                    hash.text(&persona_id.to_string());
                }
                LegacyMediaUse::PersonaDesignReference {
                    persona_id,
                    ordinal,
                } => {
                    hash.u32(2);
                    hash.text(&persona_id.to_string());
                    hash.u32(*ordinal);
                }
                LegacyMediaUse::LorebookAvatar { lorebook_id } => {
                    hash.u32(3);
                    hash.text(&lorebook_id.to_string());
                }
                LegacyMediaUse::CharacterBanner { character_id } => {
                    hash.u32(15);
                    hash.text(&character_id.to_string());
                }
                LegacyMediaUse::CharacterAvatar { character_id } => {
                    hash.u32(5);
                    hash.text(&character_id.to_string());
                }
                LegacyMediaUse::CharacterBackground { character_id } => {
                    hash.u32(6);
                    hash.text(&character_id.to_string());
                }
                LegacyMediaUse::CharacterDesignReference {
                    character_id,
                    ordinal,
                } => {
                    hash.u32(7);
                    hash.text(&character_id.to_string());
                    hash.u32(*ordinal);
                }
                LegacyMediaUse::CharacterSceneBackground {
                    character_id,
                    scene_id,
                } => {
                    hash.u32(8);
                    hash.text(&character_id.to_string());
                    hash.text(&scene_id.to_string());
                }
                LegacyMediaUse::GroupBackground { group_id } => {
                    hash.u32(9);
                    hash.text(&group_id.to_string());
                }
                LegacyMediaUse::GroupSceneBackground { group_id, scene_id } => {
                    hash.u32(10);
                    hash.text(&group_id.to_string());
                    hash.text(&scene_id.to_string());
                }
                LegacyMediaUse::AsrVoiceExample { source_id } => {
                    hash.u32(4);
                    hash.i64(*source_id);
                }
                LegacyMediaUse::MessageAttachment {
                    attachment_id,
                    audio,
                    label,
                } => {
                    hash.u32(11);
                    hash.text(attachment_id);
                    hash.u32(u32::from(*audio));
                    hash.option(label.as_ref(), |hash, value| hash.text(value));
                }
                LegacyMediaUse::PlaygroundImage {
                    generation_id,
                    ordinal,
                } => {
                    hash.u32(12);
                    hash.text(generation_id);
                    hash.u32(*ordinal);
                }
                LegacyMediaUse::ConversationBackground { session_id, group } => {
                    hash.u32(13);
                    hash.text(session_id);
                    hash.u32(u32::from(*group));
                }
            }
        }
    }
    hash.u64(media.total_bytes);
    hash.finish()
}

fn write_asr_plan(hash: &mut Fingerprint, plan: &LegacyAsrPlan) {
    hash.u64(plan.vocabulary.len() as u64);
    for candidate in &plan.vocabulary {
        hash.i64(candidate.source_id);
        hash.text(&candidate.term);
        hash.text(&candidate.normalized_term);
        hash.option(candidate.language.as_ref(), |hash, value| hash.text(value));
        hash.option(candidate.category.as_ref(), |hash, value| hash.text(value));
        hash.text(&candidate.scope);
        hash.i64(candidate.priority);
        hash.u64(candidate.use_count);
        hash.text(&candidate.created_at);
        hash.text(&candidate.updated_at);
    }
    hash.u64(plan.corrections.len() as u64);
    for candidate in &plan.corrections {
        hash.i64(candidate.source_id);
        hash.text(&candidate.wrong);
        hash.text(&candidate.normalized_wrong);
        hash.text(&candidate.correct);
        hash.text(&candidate.normalized_correct);
        hash.option(candidate.language.as_ref(), |hash, value| hash.text(value));
        hash.text(&candidate.scope);
        hash.f64(candidate.confidence);
        hash.u64(candidate.use_count);
        hash.u64(candidate.accepted_count);
        hash.u64(candidate.rejected_count);
        hash.u64(candidate.seen_count);
        hash.option(candidate.last_seen_at.as_ref(), |hash, value| {
            hash.text(value)
        });
        hash.bool(candidate.user_approved);
        hash.text(&candidate.created_at);
        hash.text(&candidate.updated_at);
    }
    hash.u64(plan.ignored_suggestions.len() as u64);
    for candidate in &plan.ignored_suggestions {
        hash.i64(candidate.source_id);
        hash.text(&candidate.wrong);
        hash.text(&candidate.normalized_wrong);
        hash.text(&candidate.correct);
        hash.text(&candidate.normalized_correct);
        hash.option(candidate.language.as_ref(), |hash, value| hash.text(value));
        hash.text(&candidate.scope);
        hash.u64(candidate.ignored_count);
        hash.text(&candidate.last_ignored_at);
        hash.text(&candidate.created_at);
        hash.text(&candidate.updated_at);
    }
    hash.u64(plan.voice_examples.len() as u64);
    for candidate in &plan.voice_examples {
        hash.i64(candidate.source_id);
        hash.text(&candidate.audio.locator);
        hash.text(&candidate.expected_text);
        hash.text(&candidate.normalized_expected_text);
        hash.option(candidate.whisper_output.as_ref(), |hash, value| {
            hash.text(value)
        });
        hash.option(
            candidate.normalized_whisper_output.as_ref(),
            |hash, value| hash.text(value),
        );
        hash.option(candidate.language.as_ref(), |hash, value| hash.text(value));
        hash.text(&candidate.scope);
        hash.option(candidate.vocabulary_source_id.as_ref(), |hash, value| {
            hash.i64(*value)
        });
        hash.option(candidate.correction_source_id.as_ref(), |hash, value| {
            hash.i64(*value)
        });
        hash.text(&candidate.created_at);
    }
}

fn write_crop(hash: &mut Fingerprint, crop: &LegacyCrop) {
    hash.f64(crop.x);
    hash.f64(crop.y);
    hash.f64(crop.scale);
}

fn write_recommendation(hash: &mut Fingerprint, recommendation: &LegacyImageRecommendation) {
    hash.text(&recommendation.model_name);
    hash.f64(recommendation.strength);
}

/// A legacy copy of one of the app's own prompts that the user never
/// edited: legacy kept `updated_at` equal to `created_at` until an edit.
fn unedited_built_in(prompt: &lettuce_transfer::LegacyPromptCandidate) -> bool {
    prompt.created_at == prompt.updated_at
        && crate::BuiltInPromptId::ALL
            .iter()
            .any(|id| id.key() == prompt.source_id)
}

#[cfg(test)]
mod tests {
    use std::{fs, str::FromStr};

    use lettuce_characters::{Persona, PersonaRepository};
    use lettuce_context::{
        LorebookRepository, PromptBehaviorVersion, PromptEntryDraft, PromptEntryPosition,
        PromptEntryRole, PromptLookupResult, PromptPurpose, PromptRepository,
    };
    use lettuce_models::{
        ModelProfile, ModelProfileConfig, ModelProfileRepository, ProviderAccount,
        ProviderAccountRepository, ProviderConfig, ProviderProtocol,
    };
    use lettuce_settings::{
        GlobalSettingsStore, HeaderName, InMemorySecretStore, SecretOwnerId, SecretRecord,
        SecretStore, SecretValue,
    };
    use lettuce_transfer::{
        LegacyAsrPlan, LegacyAsrVoiceExampleCandidate, LegacyDatabaseInventory,
        LegacyImportAssignment, LegacyImportPlan, LegacyImportRepository,
        LegacyImportRepositoryError, LegacyImportRunStatus, LegacyImportSecretCompletionRequest,
        LegacyLorebookCandidate, LegacyLorebookDetectionPolicy, LegacyLorebookPlan,
        LegacyMediaCandidate, LegacyMediaPlan, LegacyMediaReference, LegacyMediaUse,
        LegacyPendingProviderSecret, LegacyPersonaCandidate, LegacyPersonaPlan,
        LegacyPromptCandidate, LegacyPromptEntryCandidate, LegacyPromptPlan,
        LegacyProviderAccountCandidate, LegacyProviderAccountOrigin, LegacyProviderModelPlan,
    };
    use lettuce_types::{
        ContentHash, LegacyImportRunId, LorebookId, ModelProfileId, PersonaId, ProviderAccountId,
        Revision, TimestampMillis,
    };

    use crate::AppBackend;

    fn inventory() -> LegacyDatabaseInventory {
        LegacyDatabaseInventory {
            schema_version: 92,
            provider_accounts: 0,
            models: 0,
            prompts: 0,
            personas: 1,
            characters: 0,
            lorebooks: 0,
            chat_templates: 0,
            direct_conversations: 0,
            group_profiles: 0,
            group_conversations: 0,
        }
    }

    fn personas() -> LegacyPersonaPlan {
        LegacyPersonaPlan {
            skipped: Vec::new(),
            personas: vec![LegacyPersonaCandidate {
                id: PersonaId::new(),
                title: "Owner".to_owned(),
                description: "Imported owner profile".to_owned(),
                nickname: None,
                avatar: None,
                avatar_crop: None,
                design_description: None,
                design_references: Vec::new(),
                image_recommendation: None,
                active_lorebook_ids: Vec::new(),
                created_at: TimestampMillis::new(1),
                updated_at: TimestampMillis::new(2),
            }],
            default_persona_id: None,
        }
    }

    fn provider_models() -> LegacyProviderModelPlan {
        LegacyProviderModelPlan {
            skipped: Vec::new(),
            provider_accounts: Vec::new(),
            model_profiles: Vec::new(),
            default_provider_account_id: None,
            default_model_profile_id: None,
        }
    }

    fn prompts() -> LegacyPromptPlan {
        LegacyPromptPlan {
            skipped: Vec::new(),
            prompts: Vec::new(),
            default_prompt_source_id: None,
            deprecated_system_prompt: None,
        }
    }

    #[test]
    fn an_unusable_sprout_url_is_an_accepted_provider_skip() {
        let skip = lettuce_transfer::LegacyImportSkip {
            kind: lettuce_transfer::LegacyImportSkipKind::LegacyValue,
            source_key: "provider_credentials.config.sproutUrl:ollama-1".to_owned(),
            reason: lettuce_transfer::LegacyImportSkipReason::MalformedLegacyValue,
        };
        assert!(super::legacy_value_skip(
            &skip,
            &["provider_credentials.", "models."]
        ));
    }

    #[test]
    fn retired_engine_skips_are_accepted_provider_skips() {
        for field in ["provider_credentials.provider_id", "models.provider_id"] {
            let skip = lettuce_transfer::LegacyImportSkip {
                kind: lettuce_transfer::LegacyImportSkipKind::LegacyValue,
                source_key: format!("{field}:engine-1"),
                reason: lettuce_transfer::LegacyImportSkipReason::UnknownLegacyValue,
            };
            assert!(super::legacy_value_skip(
                &skip,
                &["provider_credentials.", "models."]
            ));
        }
    }

    #[test]
    fn stale_default_prompt_skip_requires_the_default_to_be_cleared() {
        let mut plan = prompts();
        plan.skipped = vec![lettuce_transfer::LegacyImportSkip {
            kind: lettuce_transfer::LegacyImportSkipKind::PromptReference,
            source_key: "settings.prompt_template_id:deleted-template".to_owned(),
            reason: lettuce_transfer::LegacyImportSkipReason::MissingPrompt,
        }];
        assert!(super::valid_prompt_plan(&plan));
        plan.default_prompt_source_id = Some("deleted-template".to_owned());
        assert!(!super::valid_prompt_plan(&plan));
    }

    #[test]
    fn cleared_settings_feature_references_pass_admission() {
        let mut prompt_plan = prompts();
        prompt_plan.skipped = vec![lettuce_transfer::LegacyImportSkip {
            kind: lettuce_transfer::LegacyImportSkipKind::PromptReference,
            source_key: "settings.advanced_settings.helpMeReplyRoleplayPromptTemplateId:direct"
                .to_owned(),
            reason: lettuce_transfer::LegacyImportSkipReason::IncompatibleReference,
        }];
        assert!(super::valid_prompt_plan(&prompt_plan));
        let mut provider_plan = provider_models();
        provider_plan.skipped = vec![lettuce_transfer::LegacyImportSkip {
            kind: lettuce_transfer::LegacyImportSkipKind::ModelReference,
            source_key: format!(
                "settings.advanced_settings.summarisationModelId:{}",
                lettuce_types::ModelProfileId::new()
            ),
            reason: lettuce_transfer::LegacyImportSkipReason::MissingModelProfile,
        }];
        assert!(super::valid_provider_model_plan(&provider_plan));
    }

    #[test]
    fn models_skipped_for_a_deleted_provider_must_be_absent_from_the_plan() {
        let skip = |id: String| lettuce_transfer::LegacyImportSkip {
            kind: lettuce_transfer::LegacyImportSkipKind::ModelProfile,
            source_key: id,
            reason: lettuce_transfer::LegacyImportSkipReason::MissingProviderAccount,
        };
        let mut plan = provider_models();
        plan.skipped = vec![skip(lettuce_types::ModelProfileId::new().to_string())];
        assert!(super::valid_provider_model_plan(&plan));
        if let Some(model) = provider_models().model_profiles.first() {
            plan.skipped = vec![skip(model.id.to_string())];
            assert!(!super::valid_provider_model_plan(&plan));
        }
    }

    fn asr() -> LegacyAsrPlan {
        LegacyAsrPlan {
            vocabulary: Vec::new(),
            corrections: Vec::new(),
            ignored_suggestions: Vec::new(),
            voice_examples: Vec::new(),
        }
    }

    fn import_plan(
        provider_models: &LegacyProviderModelPlan,
        personas: &LegacyPersonaPlan,
        lorebooks: &LegacyLorebookPlan,
        media: &LegacyMediaPlan,
    ) -> LegacyImportPlan {
        LegacyImportPlan {
            provider_models: provider_models.clone(),
            prompts: prompts(),
            personas: personas.clone(),
            lorebooks: lorebooks.clone(),
            asr: asr(),
            media: media.clone(),
            source_fingerprint: None,
            later_skips: Vec::new(),
        }
    }

    fn provider_plan() -> LegacyProviderModelPlan {
        let provider_id = ProviderAccountId::new();
        let model_id = ModelProfileId::new();
        let llama_id = ProviderAccountId::from_str("6c657474-7563-652d-6c6c-616d61637070")
            .expect("built-in llama account id");
        LegacyProviderModelPlan {
            skipped: Vec::new(),
            provider_accounts: vec![
                LegacyProviderAccountCandidate {
                    id: provider_id,
                    origin: LegacyProviderAccountOrigin::Stored,
                    secret_owner_id: SecretOwnerId::from_uuid(provider_id.as_uuid()),
                    provider_kind: "openai".to_owned(),
                    protocol: ProviderProtocol::OpenAiCompatible,
                    label: "Primary".to_owned(),
                    endpoint: None,
                    enabled: true,
                    streaming_enabled: true,
                    allow_invalid_tls: false,
                    default_model: None,
                    config: ProviderConfig::Standard,
                    pending_secrets: vec![
                        LegacyPendingProviderSecret::Header {
                            name: HeaderName::new("x-zeta-key").expect("header name"),
                        },
                        LegacyPendingProviderSecret::ApiKey,
                        LegacyPendingProviderSecret::Header {
                            name: HeaderName::new("x-alpha-key").expect("header name"),
                        },
                    ],
                    deferred_config_fields: Vec::new(),
                    created_at: TimestampMillis::new(1),
                    updated_at: TimestampMillis::new(2),
                },
                LegacyProviderAccountCandidate {
                    id: llama_id,
                    origin: LegacyProviderAccountOrigin::BuiltInLlamaCpp,
                    secret_owner_id: SecretOwnerId::from_uuid(llama_id.as_uuid()),
                    provider_kind: "llamacpp".to_owned(),
                    protocol: ProviderProtocol::LlamaCpp,
                    label: "llama.cpp (Local)".to_owned(),
                    endpoint: None,
                    enabled: true,
                    streaming_enabled: true,
                    allow_invalid_tls: false,
                    default_model: None,
                    config: ProviderConfig::Standard,
                    pending_secrets: Vec::new(),
                    deferred_config_fields: Vec::new(),
                    created_at: TimestampMillis::new(1),
                    updated_at: TimestampMillis::new(2),
                },
            ],
            model_profiles: vec![lettuce_transfer::LegacyModelProfileCandidate {
                id: model_id,
                provider_account_id: provider_id,
                source_provider_kind: "openai".to_owned(),
                source_provider_label: "Primary".to_owned(),
                external_model_id: "gpt-example".to_owned(),
                display_name: "Example Chat".to_owned(),
                kind: lettuce_models::ModelKind::Chat,
                config: ModelProfileConfig {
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
                prompt_template_id: Some("legacy-prompt".to_owned()),
                deprecated_system_prompt: Some("Retained in the legacy source".to_owned()),
                deferred_advanced_fields: vec!["legacy_sampling_extension".to_owned()],
                created_at: TimestampMillis::new(3),
            }],
            default_provider_account_id: Some(provider_id),
            default_model_profile_id: Some(model_id),
        }
    }

    #[test]
    fn provider_metadata_admission_replays_without_materializing_or_storing_secret_bytes() {
        let path = std::env::temp_dir().join(format!(
            "lettuce-app-legacy-provider-admission-{}.sqlite3",
            LegacyImportRunId::new()
        ));
        let backend = AppBackend::open(&path, TimestampMillis::new(10)).expect("open backend");
        let run_id = LegacyImportRunId::new();
        let providers = provider_plan();
        let inventory = LegacyDatabaseInventory {
            provider_accounts: 1,
            models: 1,
            ..inventory()
        };
        let personas = personas();
        let lorebooks = LegacyLorebookPlan {
            skipped: Vec::new(),
            lorebooks: Vec::new(),
        };
        let media = LegacyMediaPlan {
            skipped: Vec::new(),
            media: Vec::new(),
            total_bytes: 0,
        };
        let plan = import_plan(&providers, &personas, &lorebooks, &media);
        let admission = backend
            .legacy_import_admission()
            .admit(run_id, &inventory, &plan, TimestampMillis::new(20))
            .expect("admit provider metadata");
        assert_eq!(
            admission
                .assignments
                .iter()
                .filter(|assignment| matches!(
                    assignment,
                    LegacyImportAssignment::ProviderSecret { .. }
                ))
                .count(),
            3
        );
        assert_eq!(
            admission
                .assignments
                .iter()
                .filter(|assignment| matches!(
                    assignment,
                    LegacyImportAssignment::ProviderAccount { .. }
                ))
                .count(),
            2
        );
        backend
            .legacy_import_executor()
            .execute(&admission, &plan, TimestampMillis::new(30))
            .expect("materialize graph only");
        let replay = backend
            .legacy_import_admission()
            .admit(
                run_id,
                &inventory,
                &import_plan(&providers, &personas, &lorebooks, &media),
                TimestampMillis::new(40),
            )
            .expect("replay provider metadata");
        assert_eq!(replay.status, LegacyImportRunStatus::Importing);
        assert_eq!(replay.assignments, admission.assignments);
        let destination_provider_id = admission
            .assignments
            .iter()
            .find_map(|assignment| match assignment {
                LegacyImportAssignment::ProviderAccount { destination_id, .. } => {
                    Some(*destination_id)
                }
                _ => None,
            })
            .expect("provider assignment");
        assert!(
            ProviderAccountRepository::get(backend.database(), destination_provider_id)
                .expect("read destination provider")
                .is_none()
        );
        let mut changed = providers;
        changed.provider_accounts[0].label = "Changed".to_owned();
        assert_eq!(
            backend.legacy_import_admission().admit(
                run_id,
                &inventory,
                &import_plan(&changed, &personas, &lorebooks, &media),
                TimestampMillis::new(50),
            ),
            Err(LegacyImportRepositoryError::Conflict)
        );
        drop(backend);
        fs::remove_file(path).expect("remove database");
    }

    #[tokio::test]
    async fn provider_models_materialize_atomically_and_replay_after_reopen() {
        let path = std::env::temp_dir().join(format!(
            "lettuce-app-legacy-provider-materialization-{}.sqlite3",
            LegacyImportRunId::new()
        ));
        let secret_store = InMemorySecretStore::new();
        let run_id = LegacyImportRunId::new();
        let provider_models = provider_plan();
        let personas = personas();
        let lorebooks = LegacyLorebookPlan {
            skipped: Vec::new(),
            lorebooks: Vec::new(),
        };
        let media = LegacyMediaPlan {
            skipped: Vec::new(),
            media: Vec::new(),
            total_bytes: 0,
        };
        let plan = import_plan(&provider_models, &personas, &lorebooks, &media);
        let inventory = LegacyDatabaseInventory {
            provider_accounts: 1,
            models: 1,
            ..inventory()
        };
        let backend = AppBackend::open(&path, TimestampMillis::new(10)).expect("open backend");
        let admission = backend
            .legacy_import_admission()
            .admit(run_id, &inventory, &plan, TimestampMillis::new(20))
            .expect("admit import");
        backend
            .legacy_import_executor()
            .execute(&admission, &plan, TimestampMillis::new(30))
            .expect("materialize graph");

        let owners = admission
            .assignments
            .iter()
            .filter_map(|assignment| match assignment {
                LegacyImportAssignment::ProviderAccount {
                    legacy_id,
                    secret_owner_id,
                    ..
                } => Some((*legacy_id, *secret_owner_id)),
                _ => None,
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        for assignment in &admission.assignments {
            let LegacyImportAssignment::ProviderSecret {
                source,
                destination_ref,
            } = assignment
            else {
                continue;
            };
            let owner = owners[&source.provider_account_id];
            let purpose = source.secret.purpose(owner);
            let value = match &source.secret {
                LegacyPendingProviderSecret::ApiKey => "api-canary-value",
                LegacyPendingProviderSecret::Header { name } if name.as_str() == "x-alpha-key" => {
                    "alpha-canary-value"
                }
                LegacyPendingProviderSecret::Header { .. } => "zeta-canary-value",
                LegacyPendingProviderSecret::SproutApiKey => "sprout-canary-value",
            };
            let status = secret_store
                .put(
                    SecretRecord::new(*destination_ref, purpose),
                    SecretValue::new(value).expect("valid secret"),
                    None,
                )
                .await
                .expect("store secret");
            backend
                .database()
                .complete_secret(LegacyImportSecretCompletionRequest {
                    run_id,
                    source: source.clone(),
                    destination_ref: *destination_ref,
                    generation: status.generation,
                    completed_at: TimestampMillis::new(40),
                })
                .expect("complete secret");
        }

        let receipt = backend
            .legacy_provider_model_importer(&secret_store)
            .execute(&admission, &plan, TimestampMillis::new(50))
            .await
            .expect("materialize provider models");
        assert_eq!(receipt.provider_account_count, 2);
        assert_eq!(receipt.model_profile_count, 1);
        assert!(!receipt.replayed);
        let destination_provider_id = admission
            .assignments
            .iter()
            .find_map(|assignment| match assignment {
                LegacyImportAssignment::ProviderAccount {
                    legacy_id,
                    destination_id,
                    ..
                } if *legacy_id == provider_models.provider_accounts[0].id => Some(*destination_id),
                _ => None,
            })
            .expect("provider assignment");
        let destination_model_id = admission
            .assignments
            .iter()
            .find_map(|assignment| match assignment {
                LegacyImportAssignment::ModelProfile {
                    legacy_id,
                    destination_id,
                } if *legacy_id == provider_models.model_profiles[0].id => Some(*destination_id),
                _ => None,
            })
            .expect("model assignment");
        let account = ProviderAccountRepository::get(backend.database(), destination_provider_id)
            .expect("read provider")
            .expect("provider exists");
        assert_eq!(
            account.secret_owner_id,
            owners[&provider_models.provider_accounts[0].id]
        );
        assert!(account.api_key_ref.is_some());
        assert_eq!(
            account
                .secret_headers
                .iter()
                .map(|header| header.name.as_str())
                .collect::<Vec<_>>(),
            vec!["x-zeta-key", "x-alpha-key"]
        );
        let profile = ModelProfileRepository::get(backend.database(), destination_model_id)
            .expect("read model")
            .expect("model exists");
        assert_eq!(profile.provider_account_id, destination_provider_id);
        assert_eq!(profile.external_model_id, "gpt-example");
        assert_eq!(
            GlobalSettingsStore::load(backend.database())
                .expect("read settings")
                .default_model_profile_id,
            Some(destination_model_id)
        );
        drop(backend);

        let reopened = AppBackend::open(&path, TimestampMillis::new(60)).expect("reopen backend");
        let replayed_admission = reopened
            .legacy_import_admission()
            .admit(run_id, &inventory, &plan, TimestampMillis::new(70))
            .expect("replay admission");
        assert_eq!(replayed_admission.status, LegacyImportRunStatus::Partial);
        let replay = reopened
            .legacy_provider_model_importer(&secret_store)
            .execute(&replayed_admission, &plan, TimestampMillis::new(80))
            .await
            .expect("replay provider models");
        assert!(replay.replayed);
        drop(reopened);
        let sqlite_bytes = fs::read(&path).expect("read database bytes");
        for canary in [
            "api-canary-value",
            "alpha-canary-value",
            "zeta-canary-value",
        ] {
            assert!(
                !sqlite_bytes
                    .windows(canary.len())
                    .any(|window| window == canary.as_bytes())
            );
        }
        fs::remove_file(path).expect("remove database");
    }

    #[tokio::test]
    async fn unedited_legacy_built_in_prompts_become_the_current_built_ins() {
        let path = std::env::temp_dir().join(format!(
            "lettuce-app-legacy-built-in-prompts-{}.sqlite3",
            LegacyImportRunId::new()
        ));
        let candidate = |source_id: &str, purpose, updated_at| LegacyPromptCandidate {
            source_id: source_id.to_owned(),
            name: "Legacy copy".to_owned(),
            purpose,
            entries: vec![LegacyPromptEntryCandidate {
                source_id: "entry".to_owned(),
                draft: PromptEntryDraft {
                    built_in_entry_key: None,
                    name: "System".to_owned(),
                    role: PromptEntryRole::System,
                    content: "Legacy text".to_owned(),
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
            created_at: TimestampMillis::new(5),
            updated_at: TimestampMillis::new(updated_at),
        };
        let prompt_plan = LegacyPromptPlan {
            skipped: Vec::new(),
            prompts: vec![
                candidate("prompt_app_default", PromptPurpose::DirectChat, 5),
                candidate(
                    "prompt_app_group_chat_roleplay",
                    PromptPurpose::GroupChatRoleplay,
                    9,
                ),
            ],
            default_prompt_source_id: Some("prompt_app_default".to_owned()),
            deprecated_system_prompt: None,
        };
        let plan = LegacyImportPlan {
            provider_models: provider_models(),
            prompts: prompt_plan,
            personas: personas(),
            lorebooks: LegacyLorebookPlan {
                skipped: Vec::new(),
                lorebooks: Vec::new(),
            },
            asr: asr(),
            media: LegacyMediaPlan {
                skipped: Vec::new(),
                media: Vec::new(),
                total_bytes: 0,
            },
            source_fingerprint: None,
            later_skips: Vec::new(),
        };
        let inventory = LegacyDatabaseInventory {
            prompts: 2,
            ..inventory()
        };
        let run_id = LegacyImportRunId::new();
        let backend = AppBackend::open(&path, TimestampMillis::new(1)).expect("open backend");
        let admission = backend
            .legacy_import_admission()
            .admit(run_id, &inventory, &plan, TimestampMillis::new(20))
            .expect("admit import");
        let destination = |source_id: &str| {
            admission
                .assignments
                .iter()
                .find_map(|assignment| match assignment {
                    LegacyImportAssignment::Prompt {
                        legacy_id,
                        destination_id,
                    } if legacy_id == source_id => Some(*destination_id),
                    _ => None,
                })
                .expect("prompt assignment")
        };
        backend
            .legacy_import_executor()
            .execute(&admission, &plan, TimestampMillis::new(30))
            .expect("materialize graph");
        backend
            .legacy_provider_model_importer(&InMemorySecretStore::new())
            .execute(&admission, &plan, TimestampMillis::new(40))
            .await
            .expect("materialize prompts");
        let lookup =
            |id, purpose| match PromptRepository::lookup_exact(backend.database(), id, purpose)
                .expect("read prompt")
            {
                PromptLookupResult::Available { document } => document,
                other => panic!("unexpected prompt lookup: {other:?}"),
            };
        let unedited = lookup(destination("prompt_app_default"), PromptPurpose::DirectChat);
        assert!(matches!(
            &unedited.provenance,
            lettuce_context::PromptProvenance::BuiltIn { key, .. } if key == "prompt_app_default"
        ));
        assert!(
            unedited
                .entries
                .iter()
                .all(|entry| entry.content != "Legacy text")
        );
        let edited = lookup(
            destination("prompt_app_group_chat_roleplay"),
            PromptPurpose::GroupChatRoleplay,
        );
        assert_eq!(edited.behavior_version, PromptBehaviorVersion::LegacyV1);
        assert_eq!(edited.entries[0].content, "Legacy text");
        assert_eq!(
            GlobalSettingsStore::load(backend.database())
                .expect("load settings")
                .default_prompt_document_id,
            Some(destination("prompt_app_default"))
        );
        drop(backend);

        let reopened = AppBackend::open(&path, TimestampMillis::new(50)).expect("reopen backend");
        let replayed = reopened
            .legacy_import_admission()
            .admit(run_id, &inventory, &plan, TimestampMillis::new(60))
            .expect("replay admission");
        assert_eq!(replayed.assignments, admission.assignments);
        fs::remove_file(path).expect("remove database");
    }

    #[tokio::test]
    async fn prompts_materialize_with_app_default_and_replay_after_reopen() {
        let path = std::env::temp_dir().join(format!(
            "lettuce-app-legacy-prompt-materialization-{}.sqlite3",
            LegacyImportRunId::new()
        ));
        let source_id = "legacy-direct-prompt".to_owned();
        let prompt_plan = LegacyPromptPlan {
            skipped: Vec::new(),
            prompts: vec![LegacyPromptCandidate {
                source_id: source_id.clone(),
                name: "Imported Direct Prompt".to_owned(),
                purpose: PromptPurpose::DirectChat,
                entries: vec![LegacyPromptEntryCandidate {
                    source_id: "system-entry".to_owned(),
                    draft: PromptEntryDraft {
                        built_in_entry_key: None,
                        name: "System".to_owned(),
                        role: PromptEntryRole::System,
                        content: "Preserve this prompt".to_owned(),
                        enabled: false,
                        injection_position: PromptEntryPosition::Relative,
                        depth: 0,
                        conditional_min_messages: None,
                        interval_turns: None,
                        system_prompt: true,
                        conditions: None,
                        payload: None,
                    },
                }],
                condense: true,
                created_at: TimestampMillis::new(11),
                updated_at: TimestampMillis::new(12),
            }],
            default_prompt_source_id: Some(source_id.clone()),
            deprecated_system_prompt: Some("retained only in evidence".to_owned()),
        };
        let provider_models = provider_models();
        let personas = personas();
        let lorebooks = LegacyLorebookPlan {
            skipped: Vec::new(),
            lorebooks: Vec::new(),
        };
        let media = LegacyMediaPlan {
            skipped: Vec::new(),
            media: Vec::new(),
            total_bytes: 0,
        };
        let plan = LegacyImportPlan {
            provider_models: provider_models.clone(),
            prompts: prompt_plan.clone(),
            personas: personas.clone(),
            lorebooks: lorebooks.clone(),
            asr: asr(),
            media: media.clone(),
            source_fingerprint: None,
            later_skips: Vec::new(),
        };
        let inventory = LegacyDatabaseInventory {
            prompts: 1,
            ..inventory()
        };
        let run_id = LegacyImportRunId::new();
        let backend = AppBackend::open(&path, TimestampMillis::new(1)).expect("open backend");
        let admission = backend
            .legacy_import_admission()
            .admit(run_id, &inventory, &plan, TimestampMillis::new(20))
            .expect("admit import");
        let destination_id = admission
            .assignments
            .iter()
            .find_map(|assignment| match assignment {
                LegacyImportAssignment::Prompt {
                    legacy_id,
                    destination_id,
                } if legacy_id == &source_id => Some(*destination_id),
                _ => None,
            })
            .expect("prompt assignment");
        backend
            .legacy_import_executor()
            .execute(&admission, &plan, TimestampMillis::new(30))
            .expect("materialize graph");
        let receipt = backend
            .legacy_provider_model_importer(&InMemorySecretStore::new())
            .execute(&admission, &plan, TimestampMillis::new(40))
            .await
            .expect("materialize prompts");
        assert_eq!(receipt.prompt_count, 1);
        let document = match PromptRepository::lookup_exact(
            backend.database(),
            destination_id,
            PromptPurpose::DirectChat,
        )
        .expect("read prompt")
        {
            PromptLookupResult::Available { document } => document,
            other => panic!("unexpected prompt lookup: {other:?}"),
        };
        assert_eq!(document.behavior_version, PromptBehaviorVersion::LegacyV1);
        assert_eq!(document.entries[0].content, "Preserve this prompt");
        assert!(!document.entries[0].enabled);
        assert!(document.entries[0].system_prompt);
        assert_eq!(
            GlobalSettingsStore::load(backend.database())
                .expect("load settings")
                .default_prompt_document_id,
            Some(destination_id)
        );
        drop(backend);

        let reopened = AppBackend::open(&path, TimestampMillis::new(50)).expect("reopen backend");
        let replayed_admission = reopened
            .legacy_import_admission()
            .admit(run_id, &inventory, &plan, TimestampMillis::new(60))
            .expect("replay admission");
        let replay = reopened
            .legacy_provider_model_importer(&InMemorySecretStore::new())
            .execute(&replayed_admission, &plan, TimestampMillis::new(70))
            .await
            .expect("replay prompts");
        assert!(replay.replayed);
        assert_eq!(replay.prompt_count, 1);
        fs::remove_file(path).expect("remove database");
    }

    #[tokio::test]
    async fn provider_materialization_without_secret_receipts_writes_nothing() {
        let path = std::env::temp_dir().join(format!(
            "lettuce-app-legacy-provider-missing-secrets-{}.sqlite3",
            LegacyImportRunId::new()
        ));
        let backend = AppBackend::open(&path, TimestampMillis::new(10)).expect("open backend");
        let provider_models = provider_plan();
        let personas = personas();
        let lorebooks = LegacyLorebookPlan {
            skipped: Vec::new(),
            lorebooks: Vec::new(),
        };
        let media = LegacyMediaPlan {
            skipped: Vec::new(),
            media: Vec::new(),
            total_bytes: 0,
        };
        let plan = import_plan(&provider_models, &personas, &lorebooks, &media);
        let admission = backend
            .legacy_import_admission()
            .admit(
                LegacyImportRunId::new(),
                &LegacyDatabaseInventory {
                    provider_accounts: 1,
                    models: 1,
                    ..inventory()
                },
                &plan,
                TimestampMillis::new(20),
            )
            .expect("admit import");
        backend
            .legacy_import_executor()
            .execute(&admission, &plan, TimestampMillis::new(30))
            .expect("materialize graph");
        let empty_store = InMemorySecretStore::new();
        assert_eq!(
            backend
                .legacy_provider_model_importer(&empty_store)
                .execute(&admission, &plan, TimestampMillis::new(40))
                .await,
            Err(crate::LegacyProviderModelImportError::SecretChanged)
        );
        for destination_id in admission
            .assignments
            .iter()
            .filter_map(|assignment| match assignment {
                LegacyImportAssignment::ProviderAccount { destination_id, .. } => {
                    Some(*destination_id)
                }
                _ => None,
            })
        {
            assert!(
                ProviderAccountRepository::get(backend.database(), destination_id)
                    .expect("read provider")
                    .is_none()
            );
        }
        assert_eq!(
            GlobalSettingsStore::load(backend.database())
                .expect("read settings")
                .default_model_profile_id,
            None
        );
        drop(backend);
        fs::remove_file(path).expect("remove database");
    }

    #[tokio::test]
    async fn provider_destination_collision_rolls_back_accounts_models_and_default() {
        let path = std::env::temp_dir().join(format!(
            "lettuce-app-legacy-provider-collision-{}.sqlite3",
            LegacyImportRunId::new()
        ));
        let backend = AppBackend::open(&path, TimestampMillis::new(10)).expect("open backend");
        let mut provider_models = provider_plan();
        for provider in &mut provider_models.provider_accounts {
            provider.pending_secrets.clear();
        }
        let personas = personas();
        let lorebooks = LegacyLorebookPlan {
            skipped: Vec::new(),
            lorebooks: Vec::new(),
        };
        let media = LegacyMediaPlan {
            skipped: Vec::new(),
            media: Vec::new(),
            total_bytes: 0,
        };
        let plan = import_plan(&provider_models, &personas, &lorebooks, &media);
        let admission = backend
            .legacy_import_admission()
            .admit(
                LegacyImportRunId::new(),
                &LegacyDatabaseInventory {
                    provider_accounts: 1,
                    models: 1,
                    ..inventory()
                },
                &plan,
                TimestampMillis::new(20),
            )
            .expect("admit import");
        backend
            .legacy_import_executor()
            .execute(&admission, &plan, TimestampMillis::new(30))
            .expect("materialize graph");
        let assignments = admission
            .assignments
            .iter()
            .filter_map(|assignment| match assignment {
                LegacyImportAssignment::ProviderAccount {
                    legacy_id,
                    destination_id,
                    secret_owner_id,
                } => Some((*legacy_id, (*destination_id, *secret_owner_id))),
                _ => None,
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        let collision_candidate = &provider_models.provider_accounts[1];
        let (collision_id, collision_owner) = assignments[&collision_candidate.id];
        ProviderAccountRepository::upsert(
            backend.database(),
            ProviderAccount {
                id: collision_id,
                secret_owner_id: collision_owner,
                provider_kind: collision_candidate.provider_kind.clone(),
                protocol: collision_candidate.protocol,
                label: "Existing collision".to_owned(),
                endpoint: collision_candidate.endpoint.clone(),
                enabled: true,
                streaming_enabled: true,
                allow_invalid_tls: false,
                api_key_ref: None,
                secret_headers: Vec::new(),
                config: collision_candidate.config.clone(),
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(35),
                updated_at: TimestampMillis::new(35),
            },
            None,
        )
        .expect("create collision");
        let store = InMemorySecretStore::new();
        assert_eq!(
            backend
                .legacy_provider_model_importer(&store)
                .execute(&admission, &plan, TimestampMillis::new(40))
                .await,
            Err(crate::LegacyProviderModelImportError::Repository(
                LegacyImportRepositoryError::Conflict
            ))
        );
        let first_destination_id = assignments[&provider_models.provider_accounts[0].id].0;
        assert!(
            ProviderAccountRepository::get(backend.database(), first_destination_id)
                .expect("read rolled back provider")
                .is_none()
        );
        let destination_model_id = admission
            .assignments
            .iter()
            .find_map(|assignment| match assignment {
                LegacyImportAssignment::ModelProfile { destination_id, .. } => {
                    Some(*destination_id)
                }
                _ => None,
            })
            .expect("model assignment");
        assert!(
            ModelProfileRepository::get(backend.database(), destination_model_id)
                .expect("read rolled back model")
                .is_none()
        );
        assert_eq!(
            GlobalSettingsStore::load(backend.database())
                .expect("read settings")
                .default_model_profile_id,
            None
        );
        drop(backend);
        fs::remove_file(path).expect("remove database");
    }

    #[tokio::test]
    async fn authored_default_survives_a_legacy_provider_import() {
        let path = std::env::temp_dir().join(format!(
            "lettuce-app-legacy-provider-default-conflict-{}.sqlite3",
            LegacyImportRunId::new()
        ));
        let backend = AppBackend::open(&path, TimestampMillis::new(10)).expect("open backend");
        let existing_provider = ProviderAccountRepository::upsert(
            backend.database(),
            ProviderAccount {
                id: ProviderAccountId::new(),
                secret_owner_id: SecretOwnerId::new(),
                provider_kind: "existing".to_owned(),
                protocol: ProviderProtocol::OpenAiCompatible,
                label: "Existing Provider".to_owned(),
                endpoint: None,
                enabled: true,
                streaming_enabled: true,
                allow_invalid_tls: false,
                api_key_ref: None,
                secret_headers: Vec::new(),
                config: ProviderConfig::Standard,
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(11),
                updated_at: TimestampMillis::new(11),
            },
            None,
        )
        .expect("create existing provider");
        let existing_model = ModelProfileRepository::upsert(
            backend.database(),
            ModelProfile {
                id: ModelProfileId::new(),
                provider_account_id: existing_provider.id,
                external_model_id: "existing-model".to_owned(),
                display_name: "Existing Model".to_owned(),
                kind: lettuce_models::ModelKind::Chat,
                config: provider_plan().model_profiles[0].config.clone(),
                revision: Revision::INITIAL,
                created_at: TimestampMillis::new(12),
                updated_at: TimestampMillis::new(12),
            },
            None,
        )
        .expect("create existing model");
        let settings = GlobalSettingsStore::load(backend.database()).expect("load settings");
        GlobalSettingsStore::save(
            backend.database(),
            settings.settings,
            Some(existing_model.id),
            settings.revision,
        )
        .expect("select authored default");

        let mut provider_models = provider_plan();
        for provider in &mut provider_models.provider_accounts {
            provider.pending_secrets.clear();
        }
        let personas = personas();
        let lorebooks = LegacyLorebookPlan {
            skipped: Vec::new(),
            lorebooks: Vec::new(),
        };
        let media = LegacyMediaPlan {
            skipped: Vec::new(),
            media: Vec::new(),
            total_bytes: 0,
        };
        let plan = import_plan(&provider_models, &personas, &lorebooks, &media);
        let admission = backend
            .legacy_import_admission()
            .admit(
                LegacyImportRunId::new(),
                &LegacyDatabaseInventory {
                    provider_accounts: 1,
                    models: 1,
                    ..inventory()
                },
                &plan,
                TimestampMillis::new(20),
            )
            .expect("admit import");
        backend
            .legacy_import_executor()
            .execute(&admission, &plan, TimestampMillis::new(30))
            .expect("materialize graph");
        let store = InMemorySecretStore::new();
        backend
            .legacy_provider_model_importer(&store)
            .execute(&admission, &plan, TimestampMillis::new(40))
            .await
            .expect("materialize providers next to the authored default");
        for destination_id in admission
            .assignments
            .iter()
            .filter_map(|assignment| match assignment {
                LegacyImportAssignment::ProviderAccount { destination_id, .. } => {
                    Some(*destination_id)
                }
                _ => None,
            })
        {
            assert!(
                ProviderAccountRepository::get(backend.database(), destination_id)
                    .expect("read imported provider")
                    .is_some()
            );
        }
        assert_eq!(
            GlobalSettingsStore::load(backend.database())
                .expect("read settings")
                .default_model_profile_id,
            Some(existing_model.id)
        );
        drop(backend);
        fs::remove_file(path).expect("remove database");
    }

    #[test]
    fn admission_seals_cleared_defaults_and_pruned_media() {
        use lettuce_transfer::{LegacyImportSkip, LegacyImportSkipKind, LegacyImportSkipReason};
        let path = std::env::temp_dir().join(format!(
            "lettuce-app-legacy-import-skips-{}.sqlite3",
            LegacyImportRunId::new()
        ));
        let run_id = LegacyImportRunId::new();
        let inventory = inventory();
        let personas = personas();
        let lorebooks = LegacyLorebookPlan {
            skipped: Vec::new(),
            lorebooks: Vec::new(),
        };
        let media = LegacyMediaPlan {
            skipped: Vec::new(),
            media: Vec::new(),
            total_bytes: 0,
        };
        let mut models = provider_models();
        let malformed_headers =
            format!("provider_credentials.headers:{}", ProviderAccountId::new());
        models.skipped = vec![
            LegacyImportSkip {
                kind: LegacyImportSkipKind::SettingsDefaultModelProfile,
                source_key: ModelProfileId::new().to_string(),
                reason: LegacyImportSkipReason::MissingModelProfile,
            },
            LegacyImportSkip {
                kind: LegacyImportSkipKind::LegacyValue,
                source_key: malformed_headers.clone(),
                reason: LegacyImportSkipReason::MalformedLegacyValue,
            },
        ];
        models.skipped.sort();
        let media = LegacyMediaPlan {
            skipped: vec![LegacyImportSkip {
                kind: LegacyImportSkipKind::PersonaAvatar,
                source_key: personas.personas[0].id.to_string(),
                reason: LegacyImportSkipReason::MissingMediaFile,
            }],
            ..media
        };
        let backend = AppBackend::open(&path, TimestampMillis::new(10)).expect("open backend");
        let admitted = backend
            .legacy_import_admission()
            .admit(
                run_id,
                &inventory,
                &import_plan(&models, &personas, &lorebooks, &media),
                TimestampMillis::new(20),
            )
            .expect("admit with a cleared default");
        let mut expected = models.skipped.clone();
        expected.extend(media.skipped.iter().cloned());
        expected.sort();
        assert_eq!(admitted.skips, expected);
        let mut unknown_headers = models.clone();
        for skip in &mut unknown_headers.skipped {
            if skip.source_key == malformed_headers {
                skip.reason = LegacyImportSkipReason::UnknownLegacyValue;
            }
        }
        assert_eq!(
            backend.legacy_import_admission().admit(
                LegacyImportRunId::new(),
                &inventory,
                &import_plan(&unknown_headers, &personas, &lorebooks, &media),
                TimestampMillis::new(25),
            ),
            Err(LegacyImportRepositoryError::InvalidInput)
        );
        let mut unpruned = personas.clone();
        unpruned.personas[0].avatar = Some(lettuce_transfer::LegacyMediaReference {
            locator: "still-here.webp".into(),
        });
        assert_eq!(
            backend.legacy_import_admission().admit(
                LegacyImportRunId::new(),
                &inventory,
                &import_plan(&models, &unpruned, &lorebooks, &media),
                TimestampMillis::new(30),
            ),
            Err(LegacyImportRepositoryError::InvalidInput)
        );
        drop(backend);
        fs::remove_file(path).expect("remove database");
    }

    #[test]
    fn persona_bindings_to_missing_lorebooks_are_reconciled_before_admission() {
        use lettuce_transfer::{LegacyImportSkip, LegacyImportSkipKind, LegacyImportSkipReason};
        let path = std::env::temp_dir().join(format!(
            "lettuce-app-legacy-import-bindings-{}.sqlite3",
            LegacyImportRunId::new()
        ));
        let run_id = LegacyImportRunId::new();
        let inventory = inventory();
        let lorebooks = LegacyLorebookPlan {
            skipped: Vec::new(),
            lorebooks: Vec::new(),
        };
        let media = LegacyMediaPlan {
            media: Vec::new(),
            total_bytes: 0,
            skipped: Vec::new(),
        };
        let missing = lettuce_types::LorebookId::new();
        let mut personas = personas();
        personas.personas[0].active_lorebook_ids = vec![missing, missing];
        let backend = AppBackend::open(&path, TimestampMillis::new(10)).expect("open backend");
        assert_eq!(
            backend.legacy_import_admission().admit(
                run_id,
                &inventory,
                &import_plan(&provider_models(), &personas, &lorebooks, &media),
                TimestampMillis::new(20),
            ),
            Err(LegacyImportRepositoryError::InvalidInput)
        );
        lettuce_transfer::reconcile_legacy_persona_lorebooks(&mut personas, &lorebooks);
        assert!(personas.personas[0].active_lorebook_ids.is_empty());
        let expected = vec![LegacyImportSkip {
            kind: LegacyImportSkipKind::PersonaLorebookBinding,
            source_key: format!("{}:{missing}", personas.personas[0].id),
            reason: LegacyImportSkipReason::MissingLorebook,
        }];
        assert_eq!(personas.skipped, expected);
        let admitted = backend
            .legacy_import_admission()
            .admit(
                run_id,
                &inventory,
                &import_plan(&provider_models(), &personas, &lorebooks, &media),
                TimestampMillis::new(20),
            )
            .expect("admit reconciled personas");
        assert_eq!(admitted.skips, expected);
        drop(backend);
        fs::remove_file(path).expect("remove database");
    }

    #[test]
    fn regex_keywords_legacy_could_never_match_are_pruned_and_recorded() {
        use lettuce_transfer::{
            LegacyImportSkip, LegacyImportSkipKind, LegacyImportSkipReason, LegacyKeywordMatchMode,
            LegacyLorebookCandidate, LegacyLorebookEntryCandidate,
        };
        let entry = |match_mode, keywords: &[&str]| LegacyLorebookEntryCandidate {
            id: lettuce_types::LorebookEntryId::new(),
            title: "Entry".into(),
            enabled: true,
            always_active: false,
            keywords: keywords
                .iter()
                .map(|keyword| (*keyword).to_owned())
                .collect(),
            secondary_keywords: Vec::new(),
            secondary_logic: Default::default(),
            case_sensitive: false,
            match_mode,
            content: "Lore".into(),
            priority: 0,
            display_order: 0,
            created_at: TimestampMillis::new(1),
            updated_at: TimestampMillis::new(1),
        };
        let regex_entry = entry(LegacyKeywordMatchMode::Regex, &["hero.*", "(", "[a-"]);
        let literal_entry = entry(LegacyKeywordMatchMode::Literal, &["("]);
        let regex_id = regex_entry.id;
        let mut lorebooks = LegacyLorebookPlan {
            lorebooks: vec![LegacyLorebookCandidate {
                id: lettuce_types::LorebookId::new(),
                name: "World".into(),
                avatar: None,
                detection_policy: LegacyLorebookDetectionPolicy::RecentMessageWindow,
                entries: vec![regex_entry, literal_entry],
                created_at: TimestampMillis::new(1),
                updated_at: TimestampMillis::new(1),
            }],
            skipped: Vec::new(),
        };
        lettuce_transfer::reconcile_legacy_lorebook_keywords(&mut lorebooks);
        assert_eq!(lorebooks.lorebooks[0].entries[0].keywords, ["hero.*"]);
        assert_eq!(lorebooks.lorebooks[0].entries[1].keywords, ["("]);
        let skip = |index: usize| LegacyImportSkip {
            kind: LegacyImportSkipKind::LorebookEntryKeyword,
            source_key: format!("{regex_id}:{index}"),
            reason: LegacyImportSkipReason::InvalidRegex,
        };
        assert_eq!(lorebooks.skipped, vec![skip(1), skip(2)]);
        assert!(super::valid_lorebook_skips(&lorebooks));
        lorebooks.lorebooks[0].entries[0].keywords.push("(".into());
        assert!(!super::valid_lorebook_skips(&lorebooks));
    }

    #[test]
    fn backend_admission_replays_and_rejects_changed_source_content() {
        let path = std::env::temp_dir().join(format!(
            "lettuce-app-legacy-import-{}.sqlite3",
            LegacyImportRunId::new()
        ));
        let run_id = LegacyImportRunId::new();
        let inventory = inventory();
        let personas = personas();
        let lorebooks = LegacyLorebookPlan {
            skipped: Vec::new(),
            lorebooks: Vec::new(),
        };
        let media = LegacyMediaPlan {
            skipped: Vec::new(),
            media: Vec::new(),
            total_bytes: 0,
        };
        let backend = AppBackend::open(&path, TimestampMillis::new(10)).expect("open backend");
        let first = backend
            .legacy_import_admission()
            .admit(
                run_id,
                &inventory,
                &import_plan(&provider_models(), &personas, &lorebooks, &media),
                TimestampMillis::new(20),
            )
            .expect("admit import");
        let replay = backend
            .legacy_import_admission()
            .admit(
                run_id,
                &inventory,
                &import_plan(&provider_models(), &personas, &lorebooks, &media),
                TimestampMillis::new(30),
            )
            .expect("replay import");
        assert!(replay.replayed);
        assert_eq!(replay.assignments, first.assignments);
        assert_eq!(replay.admitted_at, TimestampMillis::new(20));

        let mut changed = personas;
        changed.personas[0].description = "Changed owner profile".to_owned();
        assert_eq!(
            backend.legacy_import_admission().admit(
                run_id,
                &inventory,
                &import_plan(&provider_models(), &changed, &lorebooks, &media),
                TimestampMillis::new(40),
            ),
            Err(LegacyImportRepositoryError::Conflict)
        );
        drop(backend);
        fs::remove_file(path).expect("remove database");
    }

    #[test]
    fn asr_admission_seals_row_content_links_and_voice_media() {
        let path = std::env::temp_dir().join(format!(
            "lettuce-app-legacy-asr-admission-{}.sqlite3",
            LegacyImportRunId::new()
        ));
        let run_id = LegacyImportRunId::new();
        let mut plan = import_plan(
            &provider_models(),
            &personas(),
            &LegacyLorebookPlan {
                skipped: Vec::new(),
                lorebooks: Vec::new(),
            },
            &LegacyMediaPlan {
                skipped: Vec::new(),
                media: Vec::new(),
                total_bytes: 0,
            },
        );
        plan.asr
            .voice_examples
            .push(LegacyAsrVoiceExampleCandidate {
                source_id: 9,
                audio: LegacyMediaReference {
                    locator: "/retained/voice.wav".to_owned(),
                },
                expected_text: "Lettuce AI".to_owned(),
                normalized_expected_text: "lettuce ai".to_owned(),
                whisper_output: None,
                normalized_whisper_output: None,
                language: Some("en".to_owned()),
                scope: "global".to_owned(),
                vocabulary_source_id: None,
                correction_source_id: None,
                created_at: "2026-01-01 00:00:00".to_owned(),
            });
        plan.media = LegacyMediaPlan {
            skipped: Vec::new(),
            media: vec![LegacyMediaCandidate {
                relative_path: "asr/voice-examples/9.wav".to_owned(),
                source_locator: "/retained/voice.wav".to_owned(),
                byte_len: 42,
                content_hash: ContentHash::parse("12".repeat(32)).expect("media hash"),
                uses: vec![LegacyMediaUse::AsrVoiceExample { source_id: 9 }],
            }],
            total_bytes: 42,
        };
        let backend = AppBackend::open(&path, TimestampMillis::new(1)).expect("open backend");
        let mut missing_media = plan.clone();
        missing_media.media = LegacyMediaPlan {
            skipped: Vec::new(),
            media: Vec::new(),
            total_bytes: 0,
        };
        assert_eq!(
            backend.legacy_import_admission().admit(
                LegacyImportRunId::new(),
                &inventory(),
                &missing_media,
                TimestampMillis::new(2),
            ),
            Err(LegacyImportRepositoryError::InvalidInput)
        );
        let admission = backend
            .legacy_import_admission()
            .admit(run_id, &inventory(), &plan, TimestampMillis::new(2))
            .expect("admit ASR plan");
        assert!(admission.assignments.iter().any(|assignment| matches!(
            assignment,
            LegacyImportAssignment::AsrVoiceExample { legacy_id: 9, .. }
        )));
        assert!(admission.assignments.iter().any(|assignment| matches!(
            assignment,
            LegacyImportAssignment::Media { relative_path, .. }
                if relative_path == "asr/voice-examples/9.wav"
        )));
        let graph_receipt = backend
            .legacy_import_executor()
            .execute(&admission, &plan, TimestampMillis::new(3))
            .expect("materialize graph before voice audio");
        assert_eq!(graph_receipt.persona_count, 1);
        let replay = backend
            .legacy_import_admission()
            .admit(run_id, &inventory(), &plan, TimestampMillis::new(3))
            .expect("replay ASR plan");
        assert!(replay.replayed);
        assert_eq!(replay.assignments, admission.assignments);
        plan.asr.voice_examples[0].scope = "workspace".to_owned();
        assert_eq!(
            backend.legacy_import_admission().admit(
                run_id,
                &inventory(),
                &plan,
                TimestampMillis::new(4),
            ),
            Err(LegacyImportRepositoryError::Conflict)
        );
        drop(backend);
        fs::remove_file(path).expect("remove database");
    }

    #[test]
    fn legacy_import_evidence_round_trips_through_backup_restore() {
        let path = std::env::temp_dir().join(format!(
            "lettuce-app-legacy-evidence-backup-{}.sqlite3",
            LegacyImportRunId::new()
        ));
        let backend = AppBackend::open(&path, TimestampMillis::new(10)).expect("open backend");
        let media = LegacyMediaPlan {
            skipped: Vec::new(),
            media: Vec::new(),
            total_bytes: 0,
        };
        let books = LegacyLorebookPlan {
            skipped: Vec::new(),
            lorebooks: Vec::new(),
        };
        let plan = import_plan(&provider_models(), &personas(), &books, &media);
        let admission = backend
            .legacy_import_admission()
            .admit(
                LegacyImportRunId::new(),
                &inventory(),
                &plan,
                TimestampMillis::new(20),
            )
            .expect("admit legacy import");
        backend
            .legacy_import_executor()
            .execute(&admission, &plan, TimestampMillis::new(30))
            .expect("execute legacy import");
        let graph =
            lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(backend.database())
                .expect("export graph");
        assert_eq!(graph.legacy_imports.runs.len(), 1);
        assert!(graph.legacy_imports.runs[0].results.is_some());
        let restored = lettuce_database::Database::open_in_memory().expect("restore target");
        lettuce_transfer::ProviderBackupRestoreWriter::restore_provider_backup_graph(
            &restored,
            &graph,
            &[],
        )
        .expect("restore graph");
        let round_trip =
            lettuce_transfer::ProviderBackupSource::read_provider_backup_graph(&restored)
                .expect("read restored graph");
        assert_eq!(round_trip.legacy_imports, graph.legacy_imports);
    }

    #[test]
    fn empty_media_graph_completes_and_collision_rolls_back_all_new_rows() {
        let path = std::env::temp_dir().join(format!(
            "lettuce-app-legacy-graph-rollback-{}.sqlite3",
            LegacyImportRunId::new()
        ));
        let backend = AppBackend::open(&path, TimestampMillis::new(10)).expect("open backend");
        let empty_media = LegacyMediaPlan {
            skipped: Vec::new(),
            media: Vec::new(),
            total_bytes: 0,
        };
        let empty_personas = personas();
        let empty_books = LegacyLorebookPlan {
            skipped: Vec::new(),
            lorebooks: Vec::new(),
        };
        let empty_run = LegacyImportRunId::new();
        let empty_plan = import_plan(
            &provider_models(),
            &empty_personas,
            &empty_books,
            &empty_media,
        );
        let empty_admission = backend
            .legacy_import_admission()
            .admit(
                empty_run,
                &inventory(),
                &empty_plan,
                TimestampMillis::new(20),
            )
            .expect("admit empty media import");
        let empty_receipt = backend
            .legacy_import_executor()
            .execute(&empty_admission, &empty_plan, TimestampMillis::new(30))
            .expect("complete empty media import");
        assert_eq!(
            (empty_receipt.persona_count, empty_receipt.lorebook_count),
            (1, 0)
        );

        let source_persona_id = PersonaId::new();
        let source_book_id = LorebookId::new();
        let collision_personas = LegacyPersonaPlan {
            skipped: Vec::new(),
            personas: vec![LegacyPersonaCandidate {
                id: source_persona_id,
                title: "Collision Source".to_owned(),
                description: "This graph must roll back.".to_owned(),
                nickname: None,
                avatar: None,
                avatar_crop: None,
                design_description: None,
                design_references: Vec::new(),
                image_recommendation: None,
                active_lorebook_ids: vec![source_book_id],
                created_at: TimestampMillis::new(40),
                updated_at: TimestampMillis::new(41),
            }],
            default_persona_id: Some(source_persona_id),
        };
        let collision_books = LegacyLorebookPlan {
            skipped: Vec::new(),
            lorebooks: vec![LegacyLorebookCandidate {
                id: source_book_id,
                name: "Rollback Book".to_owned(),
                avatar: None,
                detection_policy: LegacyLorebookDetectionPolicy::RecentMessageWindow,
                entries: Vec::new(),
                created_at: TimestampMillis::new(40),
                updated_at: TimestampMillis::new(41),
            }],
        };
        let collision_inventory = LegacyDatabaseInventory {
            lorebooks: 1,
            ..inventory()
        };
        let collision_run = LegacyImportRunId::new();
        let collision_plan = import_plan(
            &provider_models(),
            &collision_personas,
            &collision_books,
            &empty_media,
        );
        let collision_admission = backend
            .legacy_import_admission()
            .admit(
                collision_run,
                &collision_inventory,
                &collision_plan,
                TimestampMillis::new(50),
            )
            .expect("admit collision graph");
        let destination_persona_id = collision_admission
            .assignments
            .iter()
            .find_map(|assignment| match assignment {
                LegacyImportAssignment::Persona {
                    legacy_id,
                    destination_id,
                } if *legacy_id == source_persona_id => Some(*destination_id),
                _ => None,
            })
            .expect("persona assignment");
        let destination_book_id = collision_admission
            .assignments
            .iter()
            .find_map(|assignment| match assignment {
                LegacyImportAssignment::Lorebook {
                    legacy_id,
                    destination_id,
                } if *legacy_id == source_book_id => Some(*destination_id),
                _ => None,
            })
            .expect("lorebook assignment");
        PersonaRepository::create(
            backend.database(),
            Persona::new(
                destination_persona_id,
                "Existing Persona".to_owned(),
                "Preexisting collision row".to_owned(),
                TimestampMillis::new(45),
            )
            .expect("valid collision persona"),
        )
        .expect("create collision");
        assert_eq!(
            backend.legacy_import_executor().execute(
                &collision_admission,
                &collision_plan,
                TimestampMillis::new(60),
            ),
            Err(LegacyImportRepositoryError::Conflict)
        );
        assert!(
            LorebookRepository::get(backend.database(), destination_book_id)
                .expect("read rolled back lorebook")
                .is_none()
        );
        let replayed_admission = backend
            .legacy_import_admission()
            .admit(
                collision_run,
                &collision_inventory,
                &import_plan(
                    &provider_models(),
                    &collision_personas,
                    &collision_books,
                    &empty_media,
                ),
                TimestampMillis::new(70),
            )
            .expect("read rolled back admission");
        assert_eq!(replayed_admission.status, LegacyImportRunStatus::Admitted);
        let default = PersonaRepository::get_default_snapshot(backend.database())
            .expect("read unchanged default");
        assert_eq!(default.state.persona_id, None);
        drop(backend);
        fs::remove_file(path).expect("remove database");
    }
}
