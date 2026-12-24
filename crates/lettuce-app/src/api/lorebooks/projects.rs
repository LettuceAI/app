use super::jobs::{
    failure, prompt, request_id, text_model, text_profile, with_api_replay, with_job_replay,
};
use super::revision;
use crate::api::{
    ApiContext,
    error::{api_error, parse_id},
};
use lettuce_contracts::{self as dto, ApiError, ApiErrorCode};
use lettuce_creation::{
    StagedLorebookPlanningRun, StagedLorebookRepository, StagedLorebookStage as Stage,
};
use lettuce_jobs::JobState;
use lettuce_settings::GlobalSettingsStore;
use lettuce_types::{CreationWorkflowId, LorebookEntryId, PageRequest, RequestId};

fn load(context: &ApiContext, project: &str) -> Result<StagedLorebookPlanningRun, ApiError> {
    parse_id::<CreationWorkflowId>(project, "project_id")?;
    let db = context.backend().database();
    let id = db
        .staged_lorebook_request_for_project(project)
        .map_err(failure)?;
    db.load_staged_lorebook(id).map_err(failure)
}

fn view(
    context: &ApiContext,
    run: &StagedLorebookPlanningRun,
) -> Result<dto::LorebookProjectView, ApiError> {
    let db = context.backend().database();
    let jobs = db.lorebook_project_jobs(run.project.id).map_err(failure)?;
    let deleted = run
        .project
        .commit_receipt
        .as_ref()
        .map(|receipt| {
            lettuce_context::LorebookRepository::get(db, receipt.lorebook_id)
                .map(|book| book.is_none())
                .map_err(failure)
        })
        .transpose()?
        .unwrap_or(false);
    let queued = db
        .lorebook_project_queued_plan_ids(run.project.id)
        .map_err(failure)?;
    render_project_view(context, run, jobs, deleted, queued)
}

fn transaction_view(
    context: &ApiContext,
    scope: &lettuce_database::ApiOperationTransaction<'_, '_>,
    run: &StagedLorebookPlanningRun,
) -> Result<dto::LorebookProjectView, ApiError> {
    let jobs = scope
        .lorebook_project_jobs(run.project.id)
        .map_err(failure)?;
    let deleted = run
        .project
        .commit_receipt
        .as_ref()
        .map(|receipt| {
            scope
                .lorebook_exists(receipt.lorebook_id)
                .map(|exists| !exists)
                .map_err(failure)
        })
        .transpose()?
        .unwrap_or(false);
    let queued = scope
        .lorebook_project_queued_plan_ids(run.project.id)
        .map_err(failure)?;
    render_project_view(context, run, jobs, deleted, queued)
}

fn render_project_view(
    context: &ApiContext,
    run: &StagedLorebookPlanningRun,
    jobs: Vec<lettuce_jobs::JobSnapshot>,
    lorebook_deleted: bool,
    queued_plans: Vec<LorebookEntryId>,
) -> Result<dto::LorebookProjectView, ApiError> {
    let project = &run.project;
    let queued_plans = queued_plans
        .into_iter()
        .collect::<std::collections::HashSet<_>>();
    let planner = jobs
        .iter()
        .find(|job| job.id == run.job_id)
        .ok_or_else(|| api_error(ApiErrorCode::Internal, "planner job missing"))?;
    let failed = matches!(
        planner.state,
        JobState::Failed | JobState::Interrupted | JobState::Cancelled
    ) && project.stage == Stage::Planning;
    let plan_failure = failed
        .then(|| {
            planner.error.as_ref().map(|error| dto::JobFailureDto {
                entity_import: None,
                code: crate::api::jobs::failure_code(error.code),
                retryable: error.retryable,
                reason: crate::api::jobs::failure_reason(error.message.as_str()),
                model: None,
                hugging_face: None,
                ollama: None,
                image: None,
                speech: None,
            })
        })
        .flatten();
    let active_job_ids = jobs
        .iter()
        .filter(|job| !job.state.is_terminal())
        .map(|job| job.id.to_string())
        .collect();
    let active_phase = jobs
        .iter()
        .filter(|job| !job.state.is_terminal())
        .filter_map(|job| {
            let key = job.idempotency_key.as_ref()?.as_str();
            if key.starts_with("staged-lorebook-coherence-") {
                Some((4, dto::LorebookProjectPhase::Coherence))
            } else if key.starts_with("staged-lorebook-refine-") {
                Some((3, dto::LorebookProjectPhase::Refining))
            } else if key.starts_with("staged-lorebook-writer-") {
                Some((2, dto::LorebookProjectPhase::Writing))
            } else {
                Some((1, dto::LorebookProjectPhase::Planning))
            }
        })
        .max_by_key(|(priority, _)| *priority)
        .map(|(_, phase)| phase);
    let coherence_changes = project
        .coherence_proposals
        .iter()
        .map(|change| {
            use dto::LorebookCoherenceChangeView as D;
            use lettuce_creation::StagedLorebookCoherenceChange as C;
            match change {
                C::MergeKeys {
                    id,
                    plan_id,
                    remove_keys,
                    reason,
                } => D::MergeKeys {
                    id: id.clone(),
                    plan_id: plan_id.to_string(),
                    remove_keys: remove_keys.clone(),
                    reason: reason.clone(),
                },
                C::RenameTerm {
                    id,
                    old_term,
                    new_term,
                    target_plan_ids,
                    reason,
                } => D::RenameTerm {
                    id: id.clone(),
                    old_term: old_term.clone(),
                    new_term: new_term.clone(),
                    plan_ids: target_plan_ids
                        .as_ref()
                        .map(|ids| ids.iter().map(ToString::to_string).collect()),
                    reason: reason.clone(),
                },
                C::FlagContradiction {
                    id,
                    plan_ids,
                    description,
                } => D::FlagContradiction {
                    id: id.clone(),
                    plan_ids: plan_ids.iter().map(ToString::to_string).collect(),
                    description: description.clone(),
                },
                C::ToggleAlwaysActive {
                    id,
                    plan_id,
                    new_value,
                    reason,
                } => D::ToggleAlwaysActive {
                    id: id.clone(),
                    plan_id: plan_id.to_string(),
                    new_value: *new_value,
                    reason: reason.clone(),
                },
            }
        })
        .collect();
    Ok(dto::LorebookProjectView {
        project_id: project.id.to_string(),
        brief: project.brief.clone(),
        lorebook_name: project.initial_lorebook_name.clone(),
        cover: project.cover_asset_id.map(|id| context.image_asset_ref(id)),
        target_count: project.target_count,
        stage: if failed {
            dto::LorebookProjectStage::PlanFailed
        } else {
            match project.stage {
                Stage::Created => dto::LorebookProjectStage::Created,
                Stage::Planning => dto::LorebookProjectStage::Planning,
                Stage::AwaitingOutlineApproval => {
                    dto::LorebookProjectStage::AwaitingOutlineApproval
                }
                Stage::Drafting => dto::LorebookProjectStage::Drafting,
                Stage::DraftsReady => dto::LorebookProjectStage::DraftsReady,
                Stage::CoherenceReview => dto::LorebookProjectStage::CoherenceReview,
                Stage::Committed => dto::LorebookProjectStage::Committed,
                Stage::Cancelled => dto::LorebookProjectStage::Cancelled,
            }
        },
        sources: project
            .excerpts
            .iter()
            .map(|source| dto::LorebookProjectSourceView {
                source_id: source.source_id.clone(),
                label: source.label.clone(),
                document: source.asset_id.map(|id| context.asset_ref(id)),
                text: source.asset_id.is_none().then(|| source.content.clone()),
            })
            .collect(),
        outline: project
            .outline
            .iter()
            .map(|plan| dto::LorebookPlanView {
                plan_id: plan.id.to_string(),
                title: plan.title.clone(),
                category: plan.category.clone(),
                proposed_keys: plan.proposed_keys.clone(),
                rationale: plan.rationale.clone(),
                source_refs: plan.source_refs.clone(),
            })
            .collect(),
        drafts: project
            .drafts
            .iter()
            .map(|draft| dto::LorebookDraftView {
                plan_id: draft.plan_id.to_string(),
                title: draft.title.clone(),
                keywords: draft.keywords.clone(),
                content: draft.content.clone(),
                always_active: draft.always_active,
                status: match draft.status {
                    lettuce_creation::StagedLorebookDraftStatus::Pending => {
                        dto::LorebookDraftStatus::Pending
                    }
                    lettuce_creation::StagedLorebookDraftStatus::Drafting => {
                        if queued_plans.contains(&draft.plan_id) {
                            dto::LorebookDraftStatus::Pending
                        } else {
                            dto::LorebookDraftStatus::Drafting
                        }
                    }
                    lettuce_creation::StagedLorebookDraftStatus::Drafted => {
                        dto::LorebookDraftStatus::Drafted
                    }
                    lettuce_creation::StagedLorebookDraftStatus::Approved => {
                        dto::LorebookDraftStatus::Approved
                    }
                    lettuce_creation::StagedLorebookDraftStatus::Failed => {
                        dto::LorebookDraftStatus::Failed
                    }
                },
                revisions: draft
                    .revisions
                    .iter()
                    .map(|revision| dto::LorebookDraftRevisionView {
                        feedback: revision.feedback.clone(),
                        content: revision.content.clone(),
                        at: revision.timestamp.get(),
                    })
                    .collect(),
            })
            .collect(),
        coherence_changes,
        commit: project
            .commit_receipt
            .as_ref()
            .map(|receipt| {
                Ok::<_, ApiError>(dto::LorebookProjectCommitView {
                    lorebook_id: receipt.lorebook_id.to_string(),
                    lorebook_name: receipt.lorebook_name.clone(),
                    lorebook_deleted,
                    entry_ids: receipt
                        .created_entry_ids
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                })
            })
            .transpose()?,
        active_job_ids,
        active_phase,
        plan_failure,
        revision: project.revision.get(),
        created_at: project.created_at.get(),
        updated_at: project.updated_at.get(),
    })
}

pub async fn lorebook_project_create(
    context: &ApiContext,
    request: dto::LorebookProjectCreateRequest,
) -> Result<dto::LorebookProjectView, ApiError> {
    let digest = crate::api::jobs::local::digest(&request)?;
    let id = request_id(
        "lorebook_project_create",
        &request.client_operation_id,
        &request,
    )?;
    let project_id = CreationWorkflowId::from_uuid(id.as_uuid());
    context
        .blocking(move |context| {
            let operation_key = request.client_operation_id.clone();
            with_api_replay(
                context,
                "lorebook_project_create",
                &operation_key,
                &digest,
                || {
                    let db = context.backend().database();
                    let source_labels = request
                        .sources
                        .iter()
                        .map(|source| match source {
                            dto::LorebookProjectSourceInput::Text { label, .. } => {
                                Ok(label.clone())
                            }
                            dto::LorebookProjectSourceInput::Document { asset_id } => {
                                let asset = context
                                    .media()
                                    .ok_or_else(|| {
                                        api_error(
                                            ApiErrorCode::Unavailable,
                                            "media store unavailable",
                                        )
                                    })?
                                    .open_ready(parse_id(asset_id, "asset_id")?)
                                    .map_err(failure)?
                                    .asset;
                                Ok(asset
                                    .provenance
                                    .source_label
                                    .filter(|label| !label.trim().is_empty())
                                    .unwrap_or_else(|| asset_id.clone()))
                            }
                        })
                        .collect::<Result<Vec<_>, ApiError>>()?;
                    let sources = request
                        .sources
                        .iter()
                        .zip(&source_labels)
                        .map(|(source, label)| match source {
                            dto::LorebookProjectSourceInput::Text { text, .. } => {
                                Ok(crate::StagedLorebookIntakeSource::Text { label, body: text })
                            }
                            dto::LorebookProjectSourceInput::Document { asset_id } => {
                                Ok(crate::StagedLorebookIntakeSource::Document {
                                    asset_id: parse_id(asset_id, "asset_id")?,
                                    label,
                                })
                            }
                        })
                        .collect::<Result<Vec<_>, ApiError>>()?;
                    let excerpts = if sources.iter().any(|source| {
                        matches!(source, crate::StagedLorebookIntakeSource::Document { .. })
                    }) {
                        crate::prepare_staged_lorebook_intake(
                            context.media().ok_or_else(|| {
                                api_error(ApiErrorCode::Unavailable, "media store unavailable")
                            })?,
                            &sources,
                        )
                        .map_err(failure)?
                    } else {
                        let inputs = sources
                            .iter()
                            .filter_map(|source| match source {
                                crate::StagedLorebookIntakeSource::Text { label, body } => {
                                    Some(lettuce_creation::StagedLorebookSourceInput::Text {
                                        label,
                                        body,
                                    })
                                }
                                _ => None,
                            })
                            .collect::<Vec<_>>();
                        lettuce_creation::prepare_staged_lorebook_sources(&inputs)
                            .map_err(failure)?
                    };
                    let stored = GlobalSettingsStore::load(db).map_err(failure)?;
                    let mut project = lettuce_creation::StagedLorebookProject::create(
                        project_id,
                        request.brief,
                        request.lorebook_name,
                        request
                            .target_count
                            .unwrap_or(stored.settings.lorebook_generator.target_count()),
                        excerpts,
                        context.now(),
                    )
                    .map_err(failure)?;
                    project.cover_asset_id = request
                        .cover_asset_id
                        .as_deref()
                        .map(|id| parse_id(id, "cover_asset_id"))
                        .transpose()?;
                    let project = db
                        .commit_api_operation(
                            "lorebook_project_create",
                            &request.client_operation_id,
                            &digest,
                            context.now(),
                            |scope| {
                                scope
                                    .create_lorebook_project(project)
                                    .map(|project| pending_view(context, &project))
                                    .map_err(|error| super::Failure(failure(error)))
                            },
                        )
                        .map_err(|error| error.0)?;
                    Ok(project)
                },
            )
        })
        .await
}

fn pending_view(
    context: &ApiContext,
    project: &lettuce_creation::StagedLorebookProject,
) -> dto::LorebookProjectView {
    dto::LorebookProjectView {
        project_id: project.id.to_string(),
        brief: project.brief.clone(),
        lorebook_name: project.initial_lorebook_name.clone(),
        cover: project.cover_asset_id.map(|id| context.image_asset_ref(id)),
        target_count: project.target_count,
        stage: if project.stage == Stage::Cancelled {
            dto::LorebookProjectStage::Cancelled
        } else {
            dto::LorebookProjectStage::Created
        },
        sources: project
            .excerpts
            .iter()
            .map(|source| dto::LorebookProjectSourceView {
                source_id: source.source_id.clone(),
                label: source.label.clone(),
                document: source.asset_id.map(|id| context.asset_ref(id)),
                text: source.asset_id.is_none().then(|| source.content.clone()),
            })
            .collect(),
        outline: vec![],
        drafts: vec![],
        coherence_changes: vec![],
        commit: None,
        active_job_ids: vec![],
        active_phase: None,
        plan_failure: None,
        revision: project.revision.get(),
        created_at: project.created_at.get(),
        updated_at: project.updated_at.get(),
    }
}

fn project_view(
    context: &ApiContext,
    project_id: &str,
) -> Result<dto::LorebookProjectView, ApiError> {
    let id = parse_id(project_id, "project_id")?;
    if let Some(project) = context
        .backend()
        .database()
        .pending_lorebook_project(id)
        .map_err(failure)?
    {
        return Ok(pending_view(context, &project));
    }
    view(context, &load(context, project_id)?)
}

pub async fn lorebook_project_get(
    context: &ApiContext,
    request: dto::LorebookProjectGetRequest,
) -> Result<dto::LorebookProjectView, ApiError> {
    context
        .blocking(move |context| project_view(context, &request.project_id))
        .await
}

pub async fn lorebook_projects_list(
    context: &ApiContext,
    request: dto::LorebookProjectsListRequest,
) -> Result<dto::LorebookProjectPage, ApiError> {
    context
        .blocking(move |context| {
            let page = context
                .backend()
                .database()
                .lorebook_project_page(PageRequest {
                    cursor: request.cursor,
                    limit: crate::api::mapping::page_limit(request.limit),
                })
                .map_err(failure)?;
            let items = page
                .items
                .iter()
                .map(|id| {
                    project_view(context, &id.to_string()).map(|view| dto::LorebookProjectSummary {
                        project_id: view.project_id,
                        brief: view.brief,
                        lorebook_name: view.lorebook_name,
                        stage: view.stage,
                        updated_at: view.updated_at,
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(dto::LorebookProjectPage {
                items,
                next_cursor: page.next_cursor,
            })
        })
        .await
}

pub async fn lorebook_project_plan(
    context: &ApiContext,
    request: dto::LorebookProjectJobRequest,
) -> Result<dto::JobAccepted, ApiError> {
    let digest = crate::api::jobs::local::digest(&request)?;
    let retry = request_id(
        "lorebook_project_plan",
        &request.client_operation_id,
        &request,
    )?;
    let expected = revision(request.expected_revision, "expected_revision")?;
    let job = context
        .blocking(move |context| {
            let operation_key = request.client_operation_id.clone();
            with_api_replay(
                context,
                "lorebook_project_plan",
                &operation_key,
                &digest,
                || {
                    let db = context.backend().database();
                    if let Some(receipt) = db
                        .lookup_api_operation("lorebook_project_plan", &request.client_operation_id)
                        .map_err(failure)?
                    {
                        if receipt.request_digest != digest {
                            return Err(api_error(
                                ApiErrorCode::Conflict,
                                "the operation key was reused",
                            ));
                        }
                        return serde_json::from_value(receipt.result).map_err(failure);
                    }
                    let project_id = parse_id(&request.project_id, "project_id")?;
                    if let Some(project) =
                        db.pending_lorebook_project(project_id).map_err(failure)?
                    {
                        if project.revision != expected {
                            return Err(api_error(
                                ApiErrorCode::Conflict,
                                "the project changed since it was read",
                            ));
                        }
                        let stored = GlobalSettingsStore::load(db).map_err(failure)?;
                        let selected = crate::select_staged_lorebook_settings(
                            &stored,
                            &Default::default(),
                            context.backend().built_in_prompt_ids(),
                        );
                        let profile = text_profile(
                            context,
                            stored
                                .settings
                                .lorebook_generator
                                .selection
                                .model_profile_id,
                            true,
                        )?;
                        let prompt = prompt(
                            context,
                            selected.planner_prompt_id.ok_or_else(|| {
                                api_error(ApiErrorCode::Unavailable, "planner prompt missing")
                            })?,
                            lettuce_context::PromptPurpose::LorebookGeneratorPlanner,
                        )?;
                        let project = project.start_planning(context.now()).map_err(failure)?;
                        let id = RequestId::from_uuid(project.id.as_uuid());
                        let spec = lettuce_jobs::JobSpec::new(
                            lettuce_jobs::JobKind::CreationRun,
                            lettuce_jobs::JobSubject::new(
                                lettuce_jobs::SubjectKind::CreationProject,
                                project.id.to_string(),
                            )
                            .map_err(failure)?,
                            lettuce_jobs::OutcomeRef::Request(id),
                        )
                        .with_idempotency_key(
                            lettuce_jobs::IdempotencyKey::new(format!("staged-lorebook-{id}"))
                                .map_err(failure)?,
                        )
                        .with_resources(vec![
                            lettuce_jobs::ResourceClass::Network,
                            lettuce_jobs::ResourceClass::ModelLoad,
                            lettuce_jobs::ResourceClass::DiskRead,
                            lettuce_jobs::ResourceClass::DiskWrite,
                            lettuce_jobs::ResourceClass::Cpu,
                        ])
                        .with_priority(lettuce_jobs::JobPriority::Interactive)
                        .with_policies(
                            lettuce_jobs::RecoveryPolicy::Restart,
                            lettuce_jobs::CancellationPolicy::Cooperative,
                        );
                        let run = StagedLorebookPlanningRun {
                            request_id: id,
                            job_id: lettuce_types::JobId::new(),
                            project,
                            planner_profile: profile,
                            planner_prompt_id: prompt.id,
                            planner_prompt_name: prompt.name.clone(),
                            planner_prompt_revision: prompt.revision,
                            planner_prompt_snapshot: Some(prompt),
                            configured_inputs: None,
                            writer_batch_inputs: None,
                            planner_attempt: None,
                            planner_retries: vec![],
                            coherence_runs: vec![],
                        };
                        return db
                            .commit_api_operation(
                                "lorebook_project_plan",
                                &request.client_operation_id,
                                &digest,
                                context.now(),
                                |scope| {
                                    scope
                                        .plan_pending_lorebook_project(expected, spec, run)
                                        .map_err(|error| super::Failure(failure(error)))
                                },
                            )
                            .map_err(|error| error.0);
                    }
                    let run = load(context, &request.project_id)?;
                    context
                        .backend()
                        .database()
                        .commit_api_operation(
                            "lorebook_project_plan",
                            &request.client_operation_id,
                            &digest,
                            context.now(),
                            |scope| {
                                let next = if run.project.stage == Stage::Created {
                                    scope.start_staged_lorebook_planning(
                                        run.request_id,
                                        expected,
                                        context.now(),
                                    )
                                } else {
                                    scope.retry_staged_lorebook_planner(
                                        run.request_id,
                                        retry,
                                        expected,
                                        context.now(),
                                    )
                                }
                                .map_err(|error| super::Failure(failure(error)))?;
                                Ok::<_, super::Failure>(next.job_id)
                            },
                        )
                        .map_err(|error| error.0)
                },
            )
        })
        .await?;
    context.jobs().wake();
    Ok(dto::JobAccepted {
        job_id: job.to_string(),
    })
}

pub async fn lorebook_project_outline_update(
    context: &ApiContext,
    request: dto::LorebookProjectOutlineUpdateRequest,
) -> Result<dto::LorebookProjectView, ApiError> {
    let digest = crate::api::jobs::local::digest(&request)?;
    let expected = revision(request.expected_revision, "expected_revision")?;
    let outline = request
        .outline
        .into_iter()
        .enumerate()
        .map(|(ordinal, plan)| {
            Ok(lettuce_creation::StagedLorebookEntryPlan {
                id: plan
                    .plan_id
                    .as_deref()
                    .map(|id| parse_id(id, "plan_id"))
                    .transpose()?
                    .unwrap_or_else(LorebookEntryId::new),
                ordinal: u32::try_from(ordinal).map_err(failure)?,
                title: plan.title,
                category: plan.category,
                proposed_keys: plan.proposed_keys,
                rationale: plan.rationale,
                source_refs: plan.source_refs,
            })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    context
        .blocking(move |context| {
            let run = load(context, &request.project_id)?;
            let next = context
                .backend()
                .database()
                .commit_api_operation(
                    "lorebook_project_outline_update",
                    &request.client_operation_id,
                    &digest,
                    context.now(),
                    |scope| {
                        scope
                            .edit_staged_lorebook_outline(
                                run.request_id,
                                expected,
                                outline,
                                context.now(),
                            )
                            .map_err(|error| super::Failure(failure(error)))
                            .and_then(|next| {
                                transaction_view(context, scope, &next).map_err(super::Failure)
                            })
                    },
                )
                .map_err(|error| error.0)?;
            Ok(next)
        })
        .await
}

pub async fn lorebook_project_outline_approve(
    context: &ApiContext,
    request: dto::LorebookProjectRevisionRequest,
) -> Result<dto::LorebookProjectView, ApiError> {
    let digest = crate::api::jobs::local::digest(&request)?;
    let expected = revision(request.expected_revision, "expected_revision")?;
    context
        .blocking(move |context| {
            let run = load(context, &request.project_id)?;
            let next = context
                .backend()
                .database()
                .commit_api_operation(
                    "lorebook_project_outline_approve",
                    &request.client_operation_id,
                    &digest,
                    context.now(),
                    |scope| {
                        scope
                            .approve_staged_lorebook_outline(
                                run.request_id,
                                expected,
                                context.now(),
                            )
                            .map_err(|error| super::Failure(failure(error)))
                            .and_then(|next| {
                                transaction_view(context, scope, &next).map_err(super::Failure)
                            })
                    },
                )
                .map_err(|error| error.0)?;
            Ok(next)
        })
        .await
}

pub async fn lorebook_project_draft_update(
    context: &ApiContext,
    request: dto::LorebookProjectDraftUpdateRequest,
) -> Result<dto::LorebookProjectView, ApiError> {
    let digest = crate::api::jobs::local::digest(&request)?;
    let expected = revision(request.expected_revision, "expected_revision")?;
    let plan_id = parse_id(&request.plan_id, "plan_id")?;
    context
        .blocking(move |context| {
            let run = load(context, &request.project_id)?;
            let edit = lettuce_creation::StagedLorebookDraftEdit {
                plan_id,
                title: request.title,
                keywords: request.keywords,
                content: request.content,
                always_active: request.always_active,
            };
            let next = context
                .backend()
                .database()
                .commit_api_operation(
                    "lorebook_project_draft_update",
                    &request.client_operation_id,
                    &digest,
                    context.now(),
                    |scope| {
                        scope
                            .edit_staged_lorebook_draft(
                                run.request_id,
                                expected,
                                edit,
                                context.now(),
                            )
                            .map_err(|error| super::Failure(failure(error)))
                            .and_then(|next| {
                                transaction_view(context, scope, &next).map_err(super::Failure)
                            })
                    },
                )
                .map_err(|error| error.0)?;
            Ok(next)
        })
        .await
}

pub async fn lorebook_project_draft_set_approved(
    context: &ApiContext,
    request: dto::LorebookProjectDraftApprovalRequest,
) -> Result<dto::LorebookProjectView, ApiError> {
    let digest = crate::api::jobs::local::digest(&request)?;
    let expected = revision(request.expected_revision, "expected_revision")?;
    let plan_id = parse_id(&request.plan_id, "plan_id")?;
    context
        .blocking(move |context| {
            let run = load(context, &request.project_id)?;
            let next = context
                .backend()
                .database()
                .commit_api_operation(
                    "lorebook_project_draft_set_approved",
                    &request.client_operation_id,
                    &digest,
                    context.now(),
                    |scope| {
                        scope
                            .set_staged_lorebook_draft_approved(
                                run.request_id,
                                expected,
                                plan_id,
                                request.approved,
                                context.now(),
                            )
                            .map_err(|error| super::Failure(failure(error)))
                            .and_then(|next| {
                                transaction_view(context, scope, &next).map_err(super::Failure)
                            })
                    },
                )
                .map_err(|error| error.0)?;
            Ok(next)
        })
        .await
}

pub async fn lorebook_project_coherence_apply(
    context: &ApiContext,
    request: dto::LorebookProjectCoherenceApplyRequest,
) -> Result<dto::LorebookProjectView, ApiError> {
    let digest = crate::api::jobs::local::digest(&request)?;
    let expected = revision(request.expected_revision, "expected_revision")?;
    context
        .blocking(move |context| {
            let run = load(context, &request.project_id)?;
            let next = context
                .backend()
                .database()
                .commit_api_operation(
                    "lorebook_project_coherence_apply",
                    &request.client_operation_id,
                    &digest,
                    context.now(),
                    |scope| {
                        scope
                            .apply_staged_lorebook_coherence(
                                run.request_id,
                                expected,
                                request.accepted_change_ids,
                                context.now(),
                            )
                            .map_err(|error| super::Failure(failure(error)))
                            .and_then(|next| {
                                transaction_view(context, scope, &next).map_err(super::Failure)
                            })
                    },
                )
                .map_err(|error| error.0)?;
            Ok(next)
        })
        .await
}

pub async fn lorebook_project_cancel(
    context: &ApiContext,
    request: dto::LorebookProjectRevisionRequest,
) -> Result<dto::LorebookProjectView, ApiError> {
    let digest = crate::api::jobs::local::digest(&request)?;
    let expected = revision(request.expected_revision, "expected_revision")?;
    context
        .blocking(move |context| {
            let id = parse_id(&request.project_id, "project_id")?;
            let db = context.backend().database();
            if db.pending_lorebook_project(id).map_err(failure)?.is_some() {
                let next = db
                    .commit_api_operation(
                        "lorebook_project_cancel",
                        &request.client_operation_id,
                        &digest,
                        context.now(),
                        |scope| {
                            scope
                                .cancel_pending_lorebook_project(id, expected, context.now())
                                .map_err(|error| super::Failure(failure(error)))
                        },
                    )
                    .map_err(|error| error.0)?;
                return Ok(pending_view(context, &next));
            }
            let run = load(context, &request.project_id)?;
            let next = context
                .backend()
                .database()
                .commit_api_operation(
                    "lorebook_project_cancel",
                    &request.client_operation_id,
                    &digest,
                    context.now(),
                    |scope| {
                        scope
                            .cancel_staged_lorebook(run.request_id, expected, context.now())
                            .map_err(|error| super::Failure(failure(error)))
                            .and_then(|next| {
                                transaction_view(context, scope, &next).map_err(super::Failure)
                            })
                    },
                )
                .map_err(|error| error.0)?;
            Ok(next)
        })
        .await
}

pub async fn lorebook_generator_defaults(
    context: &ApiContext,
) -> Result<dto::LorebookGeneratorDefaults, ApiError> {
    context
        .blocking(|context| {
            let settings =
                GlobalSettingsStore::load(context.backend().database()).map_err(failure)?;
            let model_problem = match text_model(
                context,
                settings
                    .settings
                    .lorebook_generator
                    .selection
                    .model_profile_id,
            ) {
                Ok(_) => None,
                Err(error) => match error.details {
                    Some(dto::ApiErrorDetails::LorebookModelUnavailable { reason }) => Some(reason),
                    _ => return Err(error),
                },
            };
            Ok(dto::LorebookGeneratorDefaults {
                target_count: settings.settings.lorebook_generator.target_count(),
                min_target_count: lettuce_creation::MIN_STAGED_LOREBOOK_TARGET_COUNT,
                max_target_count: lettuce_creation::MAX_STAGED_LOREBOOK_TARGET_COUNT,
                output_tokens: settings.settings.lorebook_generator.output_tokens(),
                model_problem,
            })
        })
        .await
}

pub(super) fn overrides(
    context: &ApiContext,
) -> Result<lettuce_settings::LorebookGeneratorSelection, ApiError> {
    let stored = GlobalSettingsStore::load(context.backend().database()).map_err(failure)?;
    let mut selected = crate::select_staged_lorebook_settings(
        &stored,
        &Default::default(),
        context.backend().built_in_prompt_ids(),
    );
    selected.model_profile_id = Some(
        text_profile(
            context,
            stored
                .settings
                .lorebook_generator
                .selection
                .model_profile_id,
            true,
        )?
        .chat_profile
        .model_profile_id,
    );
    Ok(selected)
}

pub(super) fn admit_batch(
    context: &ApiContext,
    client_operation_id: &str,
    digest: &str,
    run: &StagedLorebookPlanningRun,
    expected: lettuce_types::Revision,
    inputs: lettuce_creation::StagedLorebookWriterBatchInputs,
    writers: Vec<(lettuce_jobs::NewJob, lettuce_database::LorebookJobInput)>,
) -> Result<dto::LorebookProjectBatchAccepted, ApiError> {
    admit_writers(
        context,
        (client_operation_id, "lorebook_project_draft_next"),
        digest,
        run,
        expected,
        inputs,
        writers,
    )
}

fn admit_writers(
    context: &ApiContext,
    operation: (&str, &str),
    digest: &str,
    run: &StagedLorebookPlanningRun,
    expected: lettuce_types::Revision,
    inputs: lettuce_creation::StagedLorebookWriterBatchInputs,
    writers: Vec<(lettuce_jobs::NewJob, lettuce_database::LorebookJobInput)>,
) -> Result<dto::LorebookProjectBatchAccepted, ApiError> {
    context
        .backend()
        .database()
        .commit_api_operation(operation.1, operation.0, digest, context.now(), |scope| {
            (if operation.1 == "lorebook_project_write_all" {
                scope.admit_staged_lorebook_all(
                    run.request_id,
                    expected,
                    inputs,
                    writers,
                    context.now(),
                )
            } else {
                scope.admit_staged_lorebook_batch(
                    run.request_id,
                    expected,
                    inputs,
                    writers,
                    context.now(),
                )
            })
            .map(|jobs| dto::LorebookProjectBatchAccepted {
                job_ids: jobs.into_iter().map(|id| id.to_string()).collect(),
            })
            .map_err(|error| {
                super::Failure(match error {
                    lettuce_jobs::StoreError::AlreadyActive => batch_running(
                        scope
                            .lorebook_project_jobs(run.project.id)
                            .unwrap_or_default()
                            .iter()
                            .filter(|job| !job.state.is_terminal())
                            .map(|job| job.id.to_string())
                            .collect(),
                    ),
                    error => failure(error),
                })
            })
        })
        .map_err(|error| error.0)
}

fn batch_running(job_ids: Vec<String>) -> ApiError {
    ApiError {
        code: ApiErrorCode::Busy,
        message: "a writer batch is running".into(),
        details: Some(dto::ApiErrorDetails::LorebookBatchRunning { job_ids }),
    }
}

pub async fn lorebook_project_draft_next(
    context: &ApiContext,
    request: dto::LorebookProjectJobRequest,
) -> Result<dto::LorebookProjectBatchAccepted, ApiError> {
    draft_entries(context, request, false).await
}

pub async fn lorebook_project_write_all(
    context: &ApiContext,
    request: dto::LorebookProjectJobRequest,
) -> Result<dto::LorebookProjectBatchAccepted, ApiError> {
    draft_entries(context, request, true).await
}

async fn draft_entries(
    context: &ApiContext,
    request: dto::LorebookProjectJobRequest,
    all: bool,
) -> Result<dto::LorebookProjectBatchAccepted, ApiError> {
    let command = if all {
        "lorebook_project_write_all"
    } else {
        "lorebook_project_draft_next"
    };
    let digest = crate::api::jobs::local::digest(&request)?;
    let expected = revision(request.expected_revision, "expected_revision")?;
    let result = context
        .blocking(move |context| {
            let operation_key = request.client_operation_id.clone();
            with_api_replay(context, command, &operation_key, &digest, || {
                let db = context.backend().database();
                if let Some(receipt) = db
                    .lookup_api_operation(command, &request.client_operation_id)
                    .map_err(failure)?
                {
                    if receipt.request_digest != digest {
                        return Err(api_error(
                            ApiErrorCode::Conflict,
                            "the operation key was reused",
                        ));
                    }
                    return serde_json::from_value(receipt.result).map_err(failure);
                }
                let run = load(context, &request.project_id)?;
                if run.project.drafts.iter().any(|draft| {
                    draft.status == lettuce_creation::StagedLorebookDraftStatus::Drafting
                }) {
                    return Err(batch_running(view(context, &run)?.active_job_ids));
                }
                if run.project.revision != expected {
                    return Err(api_error(
                        ApiErrorCode::Conflict,
                        "the project changed since it was read",
                    ));
                }
                let selected = overrides(context)?;
                prompt(
                    context,
                    selected.writer_prompt_id.ok_or_else(|| {
                        api_error(ApiErrorCode::Unavailable, "writer prompt missing")
                    })?,
                    lettuce_context::PromptPurpose::LorebookGeneratorWriter,
                )?;
                let coordinator = context.backend().staged_lorebook_writer_coordinator();
                let (inputs, writers) = (if all {
                    coordinator.prepare_atomic_all(
                        &run,
                        &selected,
                        context.backend().built_in_prompt_ids(),
                        context.now(),
                    )
                } else {
                    coordinator.prepare_atomic_batch(
                        &run,
                        &selected,
                        context.backend().built_in_prompt_ids(),
                        context.now(),
                    )
                })
                .map_err(failure)?;
                if all {
                    admit_writers(
                        context,
                        (&request.client_operation_id, command),
                        &digest,
                        &run,
                        expected,
                        inputs,
                        writers,
                    )
                } else {
                    admit_batch(
                        context,
                        &request.client_operation_id,
                        &digest,
                        &run,
                        expected,
                        inputs,
                        writers,
                    )
                }
            })
        })
        .await?;
    context.jobs().wake();
    Ok(result)
}

pub async fn lorebook_project_stop(
    context: &ApiContext,
    request: dto::LorebookProjectRevisionRequest,
) -> Result<dto::LorebookProjectView, ApiError> {
    let digest = crate::api::jobs::local::digest(&request)?;
    let expected = revision(request.expected_revision, "expected_revision")?;
    let view = context
        .blocking(move |context| {
            let run = load(context, &request.project_id)?;
            let db = context.backend().database();
            let result = db
                .commit_api_operation(
                    "lorebook_project_stop",
                    &request.client_operation_id,
                    &digest,
                    context.now(),
                    |scope| {
                        scope
                            .stop_staged_lorebook(run.request_id, expected, context.now())
                            .map_err(|error| super::Failure(failure(error)))
                            .and_then(|next| {
                                transaction_view(context, scope, &next).map_err(super::Failure)
                            })
                    },
                )
                .map_err(|error| error.0)?;
            for id in &result.active_job_ids {
                context.jobs().cancel_running(parse_id(id, "job_id")?);
            }
            Ok(result)
        })
        .await?;
    context.jobs().wake();
    Ok(view)
}

pub async fn lorebook_project_refine(
    context: &ApiContext,
    request: dto::LorebookProjectRefineRequest,
) -> Result<dto::JobAccepted, ApiError> {
    let key = crate::api::jobs::local::operation_key(
        "lorebook_project_refine",
        &request.client_operation_id,
    )?;
    let digest = crate::api::jobs::local::digest(&request)?;
    let id = request_id(
        "lorebook_project_refine",
        &request.client_operation_id,
        &request,
    )?;
    let expected = revision(request.expected_revision, "expected_revision")?;
    let plan_id: LorebookEntryId = parse_id(&request.plan_id, "plan_id")?;
    let job = context
        .blocking(move |context| {
            with_job_replay(context, &key, &digest, || {
                let run = load(context, &request.project_id)?;
                let selected = overrides(context)?;
                prompt(
                    context,
                    selected.refine_prompt_id.ok_or_else(|| {
                        api_error(ApiErrorCode::Unavailable, "refine prompt missing")
                    })?,
                    lettuce_context::PromptPurpose::LorebookGeneratorRefine,
                )?;
                context
                    .backend()
                    .staged_lorebook_writer_coordinator()
                    .with_operation(key.clone(), digest.clone())
                    .with_project_revision(expected)
                    .prepare_and_admit_configured_refinement(
                        crate::StagedLorebookConfiguredRefineRequest {
                            request_id: id,
                            project_request_id: run.request_id,
                            plan_id,
                            feedback: request.feedback,
                            overrides: selected,
                            safety_policy: lettuce_conversations::SafetyContext::Standard,
                            now: context.now(),
                        },
                        context.backend().built_in_prompt_ids(),
                    )
                    .map(|admission| admission.job.id)
                    .map_err(failure)
            })
        })
        .await?;
    context.jobs().wake();
    Ok(dto::JobAccepted {
        job_id: job.to_string(),
    })
}

pub async fn lorebook_project_coherence(
    context: &ApiContext,
    request: dto::LorebookProjectJobRequest,
) -> Result<dto::JobAccepted, ApiError> {
    let key = crate::api::jobs::local::operation_key(
        "lorebook_project_coherence",
        &request.client_operation_id,
    )?;
    let digest = crate::api::jobs::local::digest(&request)?;
    let id = request_id(
        "lorebook_project_coherence",
        &request.client_operation_id,
        &request,
    )?;
    let expected = revision(request.expected_revision, "expected_revision")?;
    let job = context
        .blocking(move |context| {
            with_job_replay(context, &key, &digest, || {
                let run = load(context, &request.project_id)?;
                if run.project.revision != expected {
                    return Err(api_error(ApiErrorCode::Conflict, "the project changed"));
                }
                let selected = overrides(context)?;
                prompt(
                    context,
                    selected.coherence_prompt_id.ok_or_else(|| {
                        api_error(ApiErrorCode::Unavailable, "coherence prompt missing")
                    })?,
                    lettuce_context::PromptPurpose::LorebookGeneratorCoherence,
                )?;
                context
                    .backend()
                    .staged_lorebook_coordinator()
                    .with_operation(key.clone(), digest.clone())
                    .with_project_revision(expected)
                    .admit_configured_coherence(
                        crate::StagedLorebookConfiguredCoherenceRequest {
                            request_id: id,
                            project_request_id: run.request_id,
                            overrides: selected,
                            safety_policy: lettuce_conversations::SafetyContext::Standard,
                            now: context.now(),
                        },
                        context.backend().built_in_prompt_ids(),
                    )
                    .map(|admission| admission.job.id)
                    .map_err(failure)
            })
        })
        .await?;
    context.jobs().wake();
    Ok(dto::JobAccepted {
        job_id: job.to_string(),
    })
}

pub async fn lorebook_project_commit(
    context: &ApiContext,
    request: dto::LorebookProjectCommitRequest,
) -> Result<dto::LorebookProjectCommitView, ApiError> {
    let id = request_id(
        "lorebook_project_commit",
        &request.client_operation_id,
        &request,
    )?;
    let digest = crate::api::jobs::local::digest(&request)?;
    let expected = revision(request.expected_revision, "expected_revision")?;
    let target = match request.target {
        dto::LorebookProjectCommitTarget::NewLorebook { name } => {
            lettuce_creation::StagedLorebookCommitTarget::New {
                id: lettuce_types::LorebookId::from_uuid(id.as_uuid()),
                name,
            }
        }
        dto::LorebookProjectCommitTarget::ExistingLorebook {
            lorebook_id,
            expected_revision,
        } => lettuce_creation::StagedLorebookCommitTarget::Existing {
            id: parse_id(&lorebook_id, "lorebook_id")?,
            expected_revision: revision(expected_revision, "target.expected_revision")?,
        },
    };
    let receipt = context
        .blocking(move |context| {
            let run = load(context, &request.project_id)?;
            let receipt = context
                .backend()
                .database()
                .commit_api_operation(
                    "lorebook_project_commit",
                    &request.client_operation_id,
                    &digest,
                    context.now(),
                    |scope| {
                        scope
                            .commit_staged_lorebook(lettuce_creation::StagedLorebookCommitRequest {
                                project_request_id: run.request_id,
                                expected_project_revision: expected,
                                target,
                                now: context.now(),
                            })
                            .map(|receipt| dto::LorebookProjectCommitView {
                                lorebook_id: receipt.lorebook_id.to_string(),
                                lorebook_name: receipt.lorebook_name,
                                lorebook_deleted: false,
                                entry_ids: receipt
                                    .created_entry_ids
                                    .into_iter()
                                    .map(|id| id.to_string())
                                    .collect(),
                            })
                            .map_err(|error| super::Failure(failure(error)))
                    },
                )
                .map_err(|error| error.0)?;
            Ok(receipt)
        })
        .await?;
    Ok(receipt)
}
