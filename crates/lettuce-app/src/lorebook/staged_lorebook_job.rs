use lettuce_context::{LifecycleStatus, PromptDocument, PromptPurpose};
use lettuce_conversations::ResolvedInferenceProfile;
use lettuce_creation::{
    StagedLorebookCoherenceChange, StagedLorebookCoherenceRun, StagedLorebookDraftEdit,
    StagedLorebookEntryDraft, StagedLorebookPlanningRun, StagedLorebookProject,
    StagedLorebookRepository, StagedLorebookRepositoryError, StagedLorebookSourceExcerpt,
};
use lettuce_jobs::{
    CancellationPolicy, IdempotencyKey, JobKind, JobPriority, JobSnapshot, JobSpec, JobStore,
    JobSubject, OutcomeRef, RecoveryPolicy, ResourceClass, StoreError, SubjectKind,
};
use lettuce_models::{CapabilityStatus, Modality};
use lettuce_types::{CreationWorkflowId, LorebookEntryId, RequestId, Revision, TimestampMillis};

pub fn select_staged_lorebook_settings(
    settings: &lettuce_settings::StoredGlobalSettings,
    overrides: &lettuce_settings::LorebookGeneratorSelection,
    builtins: &crate::BuiltInPromptIds,
) -> lettuce_settings::LorebookGeneratorSelection {
    settings.settings.lorebook_generator.select(
        overrides,
        settings.default_model_profile_id,
        &lettuce_settings::LorebookGeneratorSelection {
            model_profile_id: None,
            planner_prompt_id: Some(builtins.lorebook_generator_planner),
            writer_prompt_id: Some(builtins.lorebook_generator_writer),
            refine_prompt_id: Some(builtins.lorebook_generator_refine),
            coherence_prompt_id: Some(builtins.lorebook_generator_coherence),
        },
    )
}

/// `LOREBOOK_GENERATOR_DEFAULTS` over the model's lorebook generator slot;
/// the generator settings' output cap applies where the slot sets none.
/// llama.cpp gets no context length, so the runtime picks its automatic one.
pub fn staged_lorebook_parameter_defaults(
    settings: &lettuce_settings::LorebookGeneratorSettings,
    slot: &lettuce_models::FeatureGenerationParameters,
    protocol: lettuce_models::ProviderProtocol,
    global: &lettuce_models::ModelSettingsLayer,
) -> lettuce_models::ChatParameterResolutionInput {
    let mut parameters = crate::feature_parameter_input(
        slot,
        crate::LOREBOOK_GENERATOR_DEFAULTS,
        crate::FeatureRequestFields::Sampling,
        protocol,
        global,
    );
    if !matches!(
        parameters.operation.max_output_tokens,
        lettuce_models::ParameterOverride::Set(_)
    ) {
        parameters.operation.max_output_tokens =
            lettuce_models::ParameterOverride::Set(settings.output_tokens());
    }
    if protocol == lettuce_models::ProviderProtocol::LlamaCpp {
        parameters.operation.context_length = lettuce_models::ParameterOverride::Clear;
    }
    parameters
}

#[derive(Debug, Clone)]
pub struct StagedLorebookAdmissionRequest<'a> {
    pub request_id: RequestId,
    pub project_id: CreationWorkflowId,
    pub brief: String,
    pub initial_lorebook_name: Option<String>,
    pub target_count: u32,
    pub excerpts: Vec<StagedLorebookSourceExcerpt>,
    pub planner_profile: ResolvedInferenceProfile,
    pub planner_prompt: &'a PromptDocument,
    pub configured_inputs: Option<lettuce_creation::StagedLorebookConfiguredInputs>,
    pub now: TimestampMillis,
}

#[derive(Debug, Clone)]
pub struct StagedLorebookConfiguredRequest {
    pub request_id: RequestId,
    pub project_id: CreationWorkflowId,
    pub brief: String,
    pub initial_lorebook_name: Option<String>,
    pub target_count: Option<u32>,
    pub excerpts: Vec<StagedLorebookSourceExcerpt>,
    pub overrides: lettuce_settings::LorebookGeneratorSelection,
    pub safety_policy: lettuce_conversations::SafetyContext,
    pub now: TimestampMillis,
}

impl StagedLorebookAdmissionRequest<'_> {
    pub fn with_sources(
        mut self,
        sources: &[lettuce_creation::StagedLorebookSourceInput<'_>],
    ) -> Result<Self, lettuce_creation::StagedLorebookSourceError> {
        self.excerpts = lettuce_creation::prepare_staged_lorebook_sources(sources)?;
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StagedLorebookAdmission {
    pub run: StagedLorebookPlanningRun,
    pub job: JobSnapshot,
    pub created: bool,
}

#[derive(Debug, Clone)]
pub struct StagedLorebookCoherenceRequest<'a> {
    pub request_id: RequestId,
    pub project_request_id: RequestId,
    pub profile: ResolvedInferenceProfile,
    pub prompt: &'a PromptDocument,
    pub now: TimestampMillis,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StagedLorebookCoherenceAdmission {
    pub run: StagedLorebookPlanningRun,
    pub job: JobSnapshot,
    pub created: bool,
}

#[derive(Debug, Clone)]
pub struct StagedLorebookConfiguredCoherenceRequest {
    pub request_id: RequestId,
    pub project_request_id: RequestId,
    pub overrides: lettuce_settings::LorebookGeneratorSelection,
    pub safety_policy: lettuce_conversations::SafetyContext,
    pub now: TimestampMillis,
}

#[derive(Debug, thiserror::Error)]
pub enum StagedLorebookAdmissionError {
    #[error("staged lorebook admission input is invalid: {reason}")]
    InvalidInput { reason: String },
    #[error("no lorebook generator model is configured")]
    MissingModel,
    #[error("selected lorebook generator prompt does not exist")]
    MissingPrompt,
    #[error("lorebook generator settings could not be loaded: {0}")]
    Settings(#[from] lettuce_settings::GlobalSettingsStoreError),
    #[error("lorebook generator model could not be loaded: {0}")]
    Model(#[from] lettuce_models::ModelRepositoryError),
    #[error("lorebook generator model could not be resolved: {0}")]
    Profile(#[from] lettuce_models::ChatProfileResolutionError),
    #[error("lorebook generator prompt could not be loaded: {0}")]
    Prompt(#[from] lettuce_context::PromptRepositoryError),
    #[error("staged lorebook persistence failed: {0}")]
    Repository(#[from] StagedLorebookRepositoryError),
    #[error("staged lorebook job persistence failed: {0}")]
    Job(#[from] StoreError),
}

#[derive(Debug)]
pub struct StagedLorebookCoordinator<'a, R: ?Sized, J: ?Sized> {
    repository: &'a R,
    jobs: &'a J,
    operation: Option<(String, String)>,
    expected_project_revision: Option<Revision>,
}

impl<'a, R: ?Sized, J: ?Sized> StagedLorebookCoordinator<'a, R, J> {
    #[must_use]
    pub const fn new(repository: &'a R, jobs: &'a J) -> Self {
        Self {
            repository,
            jobs,
            operation: None,
            expected_project_revision: None,
        }
    }
    pub fn with_project_revision(mut self, expected: Revision) -> Self {
        self.expected_project_revision = Some(expected);
        self
    }

    pub fn with_operation(mut self, key: String, digest: String) -> Self {
        self.operation = Some((key, digest));
        self
    }
}

impl<
    R: crate::LorebookJobAdmission
        + StagedLorebookRepository
        + crate::generation::runtime_text::RuntimeTextSource
        + ?Sized,
    J: JobStore + ?Sized,
> StagedLorebookCoordinator<'_, R, J>
{
    pub(crate) fn resolve_configured_stage(
        &self,
        overrides: &lettuce_settings::LorebookGeneratorSelection,
        builtins: &crate::BuiltInPromptIds,
        purpose: PromptPurpose,
        safety_policy: lettuce_conversations::SafetyContext,
    ) -> Result<(ResolvedInferenceProfile, PromptDocument, u32), StagedLorebookAdmissionError>
    where
        R: lettuce_settings::GlobalSettingsStore
            + lettuce_models::ModelProfileRepository
            + lettuce_models::ProviderAccountRepository
            + lettuce_models::GlobalModelSettingsRepository
            + lettuce_context::PromptRepository,
    {
        let settings = lettuce_settings::GlobalSettingsStore::load(self.repository)?;
        let selected = select_staged_lorebook_settings(&settings, overrides, builtins);
        let prompt_id = match purpose {
            PromptPurpose::LorebookGeneratorPlanner => selected.planner_prompt_id,
            PromptPurpose::LorebookGeneratorWriter => selected.writer_prompt_id,
            PromptPurpose::LorebookGeneratorRefine => selected.refine_prompt_id,
            PromptPurpose::LorebookGeneratorCoherence => selected.coherence_prompt_id,
            _ => {
                return Err(StagedLorebookAdmissionError::InvalidInput {
                    reason: "prompt purpose is not a lorebook generator purpose".to_owned(),
                });
            }
        }
        .ok_or(StagedLorebookAdmissionError::MissingPrompt)?;
        let model = lettuce_models::ModelProfileRepository::get(
            self.repository,
            selected
                .model_profile_id
                .ok_or(StagedLorebookAdmissionError::MissingModel)?,
        )?
        .ok_or(lettuce_models::ModelRepositoryError::NotFound)?;
        let account = lettuce_models::ProviderAccountRepository::get(
            self.repository,
            model.provider_account_id,
        )?
        .ok_or(lettuce_models::ModelRepositoryError::AccountMissing)?;
        let prompt = lettuce_context::PromptRepository::get(self.repository, prompt_id)?
            .ok_or(StagedLorebookAdmissionError::MissingPrompt)?;
        if prompt.status != LifecycleStatus::Active || prompt.purpose != purpose {
            return Err(StagedLorebookAdmissionError::InvalidInput {
                reason: "prompt is inactive or has the wrong purpose".to_owned(),
            });
        }
        let chat_profile = lettuce_models::resolve_chat_profile(
            &lettuce_models::ExpectedModelIdentity {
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
            &staged_lorebook_parameter_defaults(
                &settings.settings.lorebook_generator,
                &model.config.feature_parameters.lorebook_generator,
                account.protocol,
                &lettuce_models::GlobalModelSettingsRepository::global_model_settings(
                    self.repository,
                )?
                .0,
            ),
            &lettuce_models::ChatRequirements::default(),
        )?;
        Ok((
            ResolvedInferenceProfile {
                chat_profile,
                tool_policy: lettuce_conversations::ToolPolicy::Required,
                output_policy: lettuce_conversations::OutputPolicy::Plain,
                safety_policy,
                correlation_id: None,
            },
            prompt,
            settings.settings.lorebook_generator.target_count(),
        ))
    }

    pub(crate) fn project_overrides(
        &self,
        project_request_id: RequestId,
        overrides: &lettuce_settings::LorebookGeneratorSelection,
    ) -> Result<lettuce_settings::LorebookGeneratorSelection, StagedLorebookAdmissionError> {
        let project = self.repository.load_staged_lorebook(project_request_id)?;
        let settings = lettuce_settings::LorebookGeneratorSettings {
            selection: project
                .configured_inputs
                .map(|inputs| inputs.overrides)
                .unwrap_or_default(),
            ..Default::default()
        };
        Ok(settings.select(overrides, None, &Default::default()))
    }

    pub fn admit_configured(
        &self,
        request: StagedLorebookConfiguredRequest,
        builtins: &crate::BuiltInPromptIds,
    ) -> Result<StagedLorebookAdmission, StagedLorebookAdmissionError>
    where
        R: lettuce_settings::GlobalSettingsStore
            + lettuce_models::ModelProfileRepository
            + lettuce_models::ProviderAccountRepository
            + lettuce_models::GlobalModelSettingsRepository
            + lettuce_context::PromptRepository,
    {
        let configured_inputs = lettuce_creation::StagedLorebookConfiguredInputs {
            overrides: request.overrides.clone(),
            target_count: request.target_count,
        };
        if self.operation.is_none() {
            match self.repository.load_staged_lorebook(request.request_id) {
                Ok(run) => {
                    let project = StagedLorebookProject::create(
                        request.project_id,
                        request.brief,
                        request.initial_lorebook_name,
                        request
                            .target_count
                            .map(|count| {
                                count.clamp(
                                    lettuce_creation::MIN_STAGED_LOREBOOK_TARGET_COUNT,
                                    lettuce_creation::MAX_STAGED_LOREBOOK_TARGET_COUNT,
                                )
                            })
                            .unwrap_or(run.project.target_count),
                        request.excerpts,
                        request.now,
                    )
                    .map_err(|error| {
                        StagedLorebookAdmissionError::InvalidInput {
                            reason: error.to_string(),
                        }
                    })?;
                    let mut expected = run.clone();
                    expected.project = project;
                    expected.configured_inputs = Some(configured_inputs);
                    expected.planner_profile.safety_policy = request.safety_policy;
                    if !same_admission(&run, &expected) {
                        return Err(StagedLorebookRepositoryError::Conflict.into());
                    }
                    let job = self.jobs.get(run.job_id)?.ok_or(
                        StagedLorebookAdmissionError::InvalidInput {
                            reason: "job of the run is missing from the store".to_owned(),
                        },
                    )?;
                    validate_job(&run, &job)?;
                    return Ok(StagedLorebookAdmission {
                        run,
                        job,
                        created: false,
                    });
                }
                Err(StagedLorebookRepositoryError::NotFound) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let (planner_profile, prompt, target_count) = self.resolve_configured_stage(
            &request.overrides,
            builtins,
            PromptPurpose::LorebookGeneratorPlanner,
            request.safety_policy,
        )?;
        self.admit(StagedLorebookAdmissionRequest {
            request_id: request.request_id,
            project_id: request.project_id,
            brief: request.brief,
            initial_lorebook_name: request.initial_lorebook_name,
            target_count: request
                .target_count
                .map(|count| {
                    count.clamp(
                        lettuce_creation::MIN_STAGED_LOREBOOK_TARGET_COUNT,
                        lettuce_creation::MAX_STAGED_LOREBOOK_TARGET_COUNT,
                    )
                })
                .unwrap_or(target_count),
            excerpts: request.excerpts,
            planner_profile,
            planner_prompt: &prompt,
            configured_inputs: Some(configured_inputs),
            now: request.now,
        })
    }

    pub fn admit(
        &self,
        request: StagedLorebookAdmissionRequest<'_>,
    ) -> Result<StagedLorebookAdmission, StagedLorebookAdmissionError> {
        validate_request(&request)?;
        let project = StagedLorebookProject::create(
            request.project_id,
            request.brief.clone(),
            request.initial_lorebook_name.clone(),
            request.target_count,
            request.excerpts.clone(),
            request.now,
        )
        .map_err(|error| StagedLorebookAdmissionError::InvalidInput {
            reason: error.to_string(),
        })?;
        if self.operation.is_none() {
            match self.repository.load_staged_lorebook(request.request_id) {
                Ok(run) => {
                    let expected = run_from(&request, run.job_id, project);
                    if !same_admission(&run, &expected) {
                        return Err(StagedLorebookRepositoryError::Conflict.into());
                    }
                    let job = self.jobs.get(run.job_id)?.ok_or(
                        StagedLorebookAdmissionError::InvalidInput {
                            reason: "job of the run is missing from the store".to_owned(),
                        },
                    )?;
                    validate_job(&run, &job)?;
                    return Ok(StagedLorebookAdmission {
                        run,
                        job,
                        created: false,
                    });
                }
                Err(StagedLorebookRepositoryError::NotFound) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let spec = JobSpec::new(
            JobKind::CreationRun,
            JobSubject::new(SubjectKind::CreationProject, request.project_id.to_string()).map_err(
                |error| StagedLorebookAdmissionError::InvalidInput {
                    reason: error.to_string(),
                },
            )?,
            OutcomeRef::Request(request.request_id),
        )
        .with_idempotency_key(
            IdempotencyKey::new(format!("staged-lorebook-{}", request.request_id)).map_err(
                |error| StagedLorebookAdmissionError::InvalidInput {
                    reason: error.to_string(),
                },
            )?,
        )
        .with_resources(vec![
            ResourceClass::Network,
            ResourceClass::ModelLoad,
            ResourceClass::DiskRead,
            ResourceClass::DiskWrite,
            ResourceClass::Cpu,
        ])
        .with_priority(JobPriority::Interactive)
        .with_policies(RecoveryPolicy::Restart, CancellationPolicy::Cooperative);
        let run = run_from(&request, lettuce_types::JobId::new(), project);
        let (job, created, input) = self
            .repository
            .admit_lorebook_job(
                spec,
                lettuce_database::LorebookJobInput::Planner(Box::new(run)),
                self.operation
                    .as_ref()
                    .map(|(key, digest)| (key.as_str(), digest.as_str())),
            )
            .map_err(|error| match error {
                StoreError::InvalidData { reason } => StagedLorebookAdmissionError::Repository(
                    StagedLorebookRepositoryError::Invalid { reason },
                ),
                error => StagedLorebookAdmissionError::Job(error),
            })?;
        let lettuce_database::LorebookJobInput::Planner(run) = input else {
            return Err(StagedLorebookAdmissionError::InvalidInput {
                reason: "stored job input is not a planner run".to_owned(),
            });
        };
        let run = *run;
        let admitted = lettuce_jobs::CreateJobResult { job, created };
        validate_job(&run, &admitted.job)?;
        Ok(StagedLorebookAdmission {
            run,
            job: admitted.job,
            created: admitted.created,
        })
    }

    pub fn start_planning(
        &self,
        request_id: RequestId,
        expected_revision: Revision,
        now: TimestampMillis,
    ) -> Result<StagedLorebookPlanningRun, StagedLorebookAdmissionError> {
        self.repository
            .start_staged_lorebook_planning(request_id, expected_revision, now)
            .map_err(Into::into)
    }

    pub fn approve_outline(
        &self,
        request_id: RequestId,
        expected_revision: Revision,
        now: TimestampMillis,
    ) -> Result<StagedLorebookPlanningRun, StagedLorebookAdmissionError> {
        self.repository
            .approve_staged_lorebook_outline(request_id, expected_revision, now)
            .map_err(Into::into)
    }

    pub fn edit_draft(
        &self,
        request_id: RequestId,
        expected_revision: Revision,
        edit: StagedLorebookDraftEdit,
        now: TimestampMillis,
    ) -> Result<StagedLorebookPlanningRun, StagedLorebookAdmissionError> {
        self.repository
            .edit_staged_lorebook_draft(request_id, expected_revision, edit, now)
            .map_err(Into::into)
    }

    pub fn set_draft_approved(
        &self,
        request_id: RequestId,
        expected_revision: Revision,
        plan_id: LorebookEntryId,
        approved: bool,
        now: TimestampMillis,
    ) -> Result<StagedLorebookPlanningRun, StagedLorebookAdmissionError> {
        self.repository
            .set_staged_lorebook_draft_approved(
                request_id,
                expected_revision,
                plan_id,
                approved,
                now,
            )
            .map_err(Into::into)
    }

    pub fn submit_coherence(
        &self,
        request_id: RequestId,
        expected_revision: Revision,
        proposals: Vec<StagedLorebookCoherenceChange>,
        now: TimestampMillis,
    ) -> Result<StagedLorebookPlanningRun, StagedLorebookAdmissionError> {
        self.repository
            .submit_staged_lorebook_coherence(request_id, expected_revision, proposals, now)
            .map_err(Into::into)
    }

    pub fn apply_coherence(
        &self,
        request_id: RequestId,
        expected_revision: Revision,
        accepted_change_ids: Vec<String>,
        now: TimestampMillis,
    ) -> Result<StagedLorebookPlanningRun, StagedLorebookAdmissionError> {
        self.repository
            .apply_staged_lorebook_coherence(
                request_id,
                expected_revision,
                accepted_change_ids,
                now,
            )
            .map_err(Into::into)
    }

    pub fn commit(
        &self,
        request: lettuce_creation::StagedLorebookCommitRequest,
    ) -> Result<lettuce_creation::StagedLorebookCommitReceipt, StagedLorebookAdmissionError> {
        self.repository
            .commit_staged_lorebook(request)
            .map_err(Into::into)
    }

    pub fn edit_outline(
        &self,
        request_id: RequestId,
        expected_revision: Revision,
        outline: Vec<lettuce_creation::StagedLorebookEntryPlan>,
        now: TimestampMillis,
    ) -> Result<StagedLorebookPlanningRun, StagedLorebookAdmissionError> {
        self.repository
            .edit_staged_lorebook_outline(request_id, expected_revision, outline, now)
            .map_err(Into::into)
    }

    pub fn retry_planner(
        &self,
        request_id: RequestId,
        retry_id: RequestId,
        expected_revision: Revision,
        now: TimestampMillis,
    ) -> Result<StagedLorebookPlanningRun, StagedLorebookAdmissionError> {
        self.repository
            .retry_staged_lorebook_planner(request_id, retry_id, expected_revision, now)
            .map_err(Into::into)
    }

    pub fn cancel(
        &self,
        request_id: RequestId,
        expected_revision: Revision,
        now: TimestampMillis,
    ) -> Result<StagedLorebookPlanningRun, StagedLorebookAdmissionError> {
        self.repository
            .cancel_staged_lorebook(request_id, expected_revision, now)
            .map_err(Into::into)
    }

    pub fn admit_configured_coherence(
        &self,
        request: StagedLorebookConfiguredCoherenceRequest,
        builtins: &crate::BuiltInPromptIds,
    ) -> Result<StagedLorebookCoherenceAdmission, StagedLorebookAdmissionError>
    where
        R: lettuce_settings::GlobalSettingsStore
            + lettuce_models::ModelProfileRepository
            + lettuce_models::ProviderAccountRepository
            + lettuce_models::GlobalModelSettingsRepository
            + lettuce_context::PromptRepository,
    {
        let project = self
            .repository
            .load_staged_lorebook(request.project_request_id)?;
        if self
            .expected_project_revision
            .is_some_and(|expected| expected != project.project.revision)
        {
            return Err(StagedLorebookAdmissionError::Repository(
                StagedLorebookRepositoryError::Conflict,
            ));
        }
        if let Some(run) = project
            .coherence_runs
            .iter()
            .find(|run| run.request_id == request.request_id)
        {
            if run.created_at != request.now
                || run.profile.safety_policy != request.safety_policy
                || run.configured_overrides.as_ref() != Some(&request.overrides)
            {
                return Err(StagedLorebookRepositoryError::Conflict.into());
            }
            let job =
                self.jobs
                    .get(run.job_id)?
                    .ok_or(StagedLorebookAdmissionError::InvalidInput {
                        reason: "job of the run is missing from the store".to_owned(),
                    })?;
            return Ok(StagedLorebookCoherenceAdmission {
                run: project,
                job,
                created: false,
            });
        }
        let overrides = self.project_overrides(request.project_request_id, &request.overrides)?;
        let (profile, prompt, _) = self.resolve_configured_stage(
            &overrides,
            builtins,
            PromptPurpose::LorebookGeneratorCoherence,
            request.safety_policy,
        )?;
        self.admit_coherence_with_overrides(
            StagedLorebookCoherenceRequest {
                request_id: request.request_id,
                project_request_id: request.project_request_id,
                profile,
                prompt: &prompt,
                now: request.now,
            },
            Some(request.overrides),
        )
    }

    pub fn admit_coherence(
        &self,
        request: StagedLorebookCoherenceRequest<'_>,
    ) -> Result<StagedLorebookCoherenceAdmission, StagedLorebookAdmissionError> {
        self.admit_coherence_with_overrides(request, None)
    }

    fn admit_coherence_with_overrides(
        &self,
        request: StagedLorebookCoherenceRequest<'_>,
        configured_overrides: Option<lettuce_settings::LorebookGeneratorSelection>,
    ) -> Result<StagedLorebookCoherenceAdmission, StagedLorebookAdmissionError> {
        validate_coherence_request(&request)?;
        let project = self
            .repository
            .load_staged_lorebook(request.project_request_id)?;
        if self
            .expected_project_revision
            .is_some_and(|expected| expected != project.project.revision)
        {
            return Err(StagedLorebookAdmissionError::Repository(
                StagedLorebookRepositoryError::Conflict,
            ));
        }
        if let Some(stored) = project
            .coherence_runs
            .iter()
            .find(|run| run.request_id == request.request_id)
        {
            if !same_coherence_request(stored, &request)
                || configured_overrides.as_ref().is_some_and(|overrides| {
                    stored.configured_overrides.as_ref() != Some(overrides)
                })
            {
                return Err(StagedLorebookRepositoryError::Conflict.into());
            }
            let job = self.jobs.get(stored.job_id)?.ok_or(
                StagedLorebookAdmissionError::InvalidInput {
                    reason: "job of the run is missing from the store".to_owned(),
                },
            )?;
            return Ok(StagedLorebookCoherenceAdmission {
                run: project,
                job,
                created: false,
            });
        }
        if project.project.stage != lettuce_creation::StagedLorebookStage::DraftsReady {
            return Err(StagedLorebookAdmissionError::InvalidInput {
                reason: "the project is not in the drafts-ready stage".to_owned(),
            });
        }
        let drafted_entries = format_drafted_entries(
            &project.project.drafts,
            &crate::generation::runtime_text::RuntimeText::load(
                self.repository,
                crate::BuiltInPromptId::LorebookRuntime,
            )
            .map_err(|error| StagedLorebookAdmissionError::InvalidInput {
                reason: error.to_string(),
            })?,
        )?;
        if drafted_entries.is_empty() {
            return Err(StagedLorebookAdmissionError::InvalidInput {
                reason: "the project has no drafted entries to review".to_owned(),
            });
        }
        let spec = JobSpec::new(
            JobKind::CreationRun,
            JobSubject::new(SubjectKind::CreationProject, project.project.id.to_string()).map_err(
                |error| StagedLorebookAdmissionError::InvalidInput {
                    reason: error.to_string(),
                },
            )?,
            OutcomeRef::Request(request.request_id),
        )
        .with_idempotency_key(
            IdempotencyKey::new(format!("staged-lorebook-coherence-{}", request.request_id))
                .map_err(|error| StagedLorebookAdmissionError::InvalidInput {
                    reason: error.to_string(),
                })?,
        )
        .with_resources(vec![
            ResourceClass::Network,
            ResourceClass::ModelLoad,
            ResourceClass::DiskRead,
            ResourceClass::DiskWrite,
            ResourceClass::Cpu,
        ])
        .with_priority(JobPriority::Interactive)
        .with_policies(RecoveryPolicy::Restart, CancellationPolicy::Cooperative);
        let coherence = StagedLorebookCoherenceRun {
            prompt_snapshot: Some(request.prompt.clone()),
            configured_overrides,
            request_id: request.request_id,
            job_id: lettuce_types::JobId::new(),
            project_revision: project.project.revision,
            profile: request.profile,
            prompt_id: request.prompt.id,
            prompt_name: request.prompt.name.clone(),
            prompt_revision: request.prompt.revision,
            drafted_entries,
            created_at: request.now,
            attempt: None,
        };
        let (job, created, _) = self.repository.admit_lorebook_job(
            spec,
            lettuce_database::LorebookJobInput::Coherence {
                project_request_id: request.project_request_id,
                run: Box::new(coherence),
            },
            self.operation
                .as_ref()
                .map(|(key, digest)| (key.as_str(), digest.as_str())),
        )?;
        let admitted = lettuce_jobs::CreateJobResult { job, created };
        let run = self
            .repository
            .load_staged_lorebook(request.project_request_id)?;
        Ok(StagedLorebookCoherenceAdmission {
            run,
            job: admitted.job,
            created: admitted.created,
        })
    }
}

fn validate_coherence_request(
    request: &StagedLorebookCoherenceRequest<'_>,
) -> Result<(), StagedLorebookAdmissionError> {
    if request.prompt.validate().is_err()
        || request.prompt.status != LifecycleStatus::Active
        || request.prompt.purpose != PromptPurpose::LorebookGeneratorCoherence
        || request
            .profile
            .chat_profile
            .capabilities
            .input_modalities
            .get(Modality::Text)
            != CapabilityStatus::Supported
        || request
            .profile
            .chat_profile
            .capabilities
            .output_modalities
            .get(Modality::Text)
            != CapabilityStatus::Supported
    {
        return Err(StagedLorebookAdmissionError::InvalidInput {
            reason: "the model lacks text input or text output".to_owned(),
        });
    }
    Ok(())
}

fn same_coherence_request(
    run: &StagedLorebookCoherenceRun,
    request: &StagedLorebookCoherenceRequest<'_>,
) -> bool {
    run.request_id == request.request_id
        && run.profile == request.profile
        && run.prompt_id == request.prompt.id
        && run.prompt_revision == request.prompt.revision
        && run.created_at == request.now
}

fn format_drafted_entries(
    drafts: &[StagedLorebookEntryDraft],
    text: &crate::generation::runtime_text::RuntimeText,
) -> Result<String, StagedLorebookAdmissionError> {
    use lettuce_context::PromptVariable as Variable;
    let fragment = |key: &str, variables: Vec<(Variable, String)>| {
        text.render_with(key, variables).map_err(|error| {
            StagedLorebookAdmissionError::InvalidInput {
                reason: error.to_string(),
            }
        })
    };
    let none = fragment("lorebook_none", Vec::new())?;
    if drafts.is_empty() {
        return Ok(none);
    }
    Ok(drafts
        .iter()
        .enumerate()
        .map(|(index, draft)| {
            fragment(
                "staged_drafted_entry",
                vec![
                    (Variable::ItemNumber, (index + 1).to_string()),
                    (Variable::EntryIndex, index.to_string()),
                    (Variable::EntryTitle, draft.title.clone()),
                    (
                        Variable::EntryKeywords,
                        if draft.keywords.is_empty() {
                            none.clone()
                        } else {
                            draft.keywords.join(", ")
                        },
                    ),
                    (Variable::EntryAlwaysActive, draft.always_active.to_string()),
                    (Variable::EntryContent, draft.content.clone()),
                ],
            )
        })
        .collect::<Result<Vec<_>, _>>()?
        .join("\n\n---\n\n"))
}

fn same_admission(
    stored: &StagedLorebookPlanningRun,
    expected: &StagedLorebookPlanningRun,
) -> bool {
    stored.request_id == expected.request_id
        && stored.configured_inputs == expected.configured_inputs
        && stored.job_id == expected.job_id
        && stored.planner_profile == expected.planner_profile
        && stored.planner_prompt_id == expected.planner_prompt_id
        && stored.planner_prompt_revision == expected.planner_prompt_revision
        && stored.project.id == expected.project.id
        && stored.project.brief == expected.project.brief
        && stored.project.initial_lorebook_name == expected.project.initial_lorebook_name
        && stored.project.target_count == expected.project.target_count
        && stored.project.excerpts == expected.project.excerpts
        && stored.project.created_at == expected.project.created_at
}

fn validate_request(
    request: &StagedLorebookAdmissionRequest<'_>,
) -> Result<(), StagedLorebookAdmissionError> {
    if request.planner_prompt.validate().is_err()
        || request.planner_prompt.status != LifecycleStatus::Active
        || request.planner_prompt.purpose != PromptPurpose::LorebookGeneratorPlanner
        || request
            .planner_profile
            .chat_profile
            .capabilities
            .input_modalities
            .get(Modality::Text)
            != CapabilityStatus::Supported
        || request
            .planner_profile
            .chat_profile
            .capabilities
            .output_modalities
            .get(Modality::Text)
            != CapabilityStatus::Supported
    {
        return Err(StagedLorebookAdmissionError::InvalidInput {
            reason: "the model lacks text input or text output".to_owned(),
        });
    }
    Ok(())
}

fn run_from(
    request: &StagedLorebookAdmissionRequest<'_>,
    job_id: lettuce_types::JobId,
    project: StagedLorebookProject,
) -> StagedLorebookPlanningRun {
    StagedLorebookPlanningRun {
        request_id: request.request_id,
        job_id,
        project,
        planner_profile: request.planner_profile.clone(),
        planner_prompt_id: request.planner_prompt.id,
        planner_prompt_name: request.planner_prompt.name.clone(),
        planner_prompt_revision: request.planner_prompt.revision,
        planner_prompt_snapshot: Some(request.planner_prompt.clone()),
        configured_inputs: request.configured_inputs.clone(),
        writer_batch_inputs: None,
        planner_attempt: None,
        planner_retries: Vec::new(),
        coherence_runs: Vec::new(),
    }
}

fn validate_job(
    run: &StagedLorebookPlanningRun,
    job: &JobSnapshot,
) -> Result<(), StagedLorebookAdmissionError> {
    if job.id != run.job_id
        || job.kind != JobKind::CreationRun
        || job.subject.kind != SubjectKind::CreationProject
        || job.subject.id.as_str() != run.project.id.to_string()
    {
        return Err(StagedLorebookAdmissionError::InvalidInput {
            reason: "job differs from the run in id, kind, state or subject".to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use lettuce_models::{
        ChatParameterProfile, FeatureGenerationParameters, ModelSettingsLayer, ParameterOverride,
        ProviderProtocol,
    };

    use super::staged_lorebook_parameter_defaults;

    #[test]
    fn llama_cpp_staged_lorebook_runs_leave_the_context_to_the_runtime() {
        let global = ModelSettingsLayer {
            chat_parameters: ChatParameterProfile {
                context_length: Some(4096),
                ..ChatParameterProfile::default()
            },
            ..ModelSettingsLayer::default()
        };
        let settings = lettuce_settings::LorebookGeneratorSettings::default();
        let slot = FeatureGenerationParameters::default();
        let local = staged_lorebook_parameter_defaults(
            &settings,
            &slot,
            ProviderProtocol::LlamaCpp,
            &global,
        );
        assert_eq!(local.operation.context_length, ParameterOverride::Clear);
        let remote = staged_lorebook_parameter_defaults(
            &settings,
            &slot,
            ProviderProtocol::OpenAiCompatible,
            &global,
        );
        assert_eq!(remote.operation.context_length, ParameterOverride::Inherit);
    }
}
