use std::collections::HashMap;

use lettuce_contracts::{self as dto, ApiError, ApiErrorCode};
use lettuce_conversations::{ConversationKind, ConversationReader};
use lettuce_jobs::handle::CancellationToken;
use lettuce_jobs::{JobCatalog, JobKind, JobListFilter, JobSnapshot, JobState};
use lettuce_memory::{
    MemoryOrigin, MemoryReadRepository, MemoryReadScope, MemoryRepository, MemorySummaryUnit,
    MemorySummaryUnitKind, MemorySummaryUnitRepository, MemorySummaryUnitScope, MemoryToolOutcome,
    plan_summary_adoption,
};
use lettuce_settings::GlobalSettingsStore;
use lettuce_types::{PageLimit, PageRequest};

use crate::api::error::{IntoApiError, api_error, parse_id};
use crate::api::{ApiContext, memory::memory_error};

fn origin(value: MemoryOrigin) -> dto::MemoryOrigin {
    match value {
        MemoryOrigin::User => dto::MemoryOrigin::User,
        MemoryOrigin::Model => dto::MemoryOrigin::Model,
        MemoryOrigin::Import => dto::MemoryOrigin::Import,
    }
}

fn part_kind(kind: MemorySummaryUnitKind) -> Option<dto::MemorySummaryPartKind> {
    match kind {
        MemorySummaryUnitKind::Seed => Some(dto::MemorySummaryPartKind::Seed),
        MemorySummaryUnitKind::Cycle => Some(dto::MemorySummaryPartKind::Cycle),
        MemorySummaryUnitKind::Chapter => Some(dto::MemorySummaryPartKind::Chapter),
        MemorySummaryUnitKind::Reset => None,
    }
}

fn part_view(
    database: &lettuce_database::Database,
    unit: &MemorySummaryUnit,
) -> Result<Option<dto::MemorySummaryPartView>, ApiError> {
    let Some(kind) = part_kind(unit.kind) else {
        return Ok(None);
    };
    Ok(Some(dto::MemorySummaryPartView {
        id: Some(unit.id.to_string()),
        kind,
        level: unit.level,
        origin: origin(unit.origin),
        message_start: unit.window_start,
        message_end: unit.window_end,
        text: unit.text.clone(),
        token_count: Some(unit.token_count),
        pending: false,
        source_count: database
            .summary_unit_input_count(unit.id)
            .map_err(memory_error)?,
    }))
}

pub async fn memory_summary_part_sources(
    context: &ApiContext,
    request: dto::MemorySummaryPartSourcesRequest,
) -> Result<Vec<dto::MemorySummaryPartView>, ApiError> {
    let conversation_id: lettuce_types::ConversationId =
        parse_id(&request.conversation_id, "conversation_id")?;
    let part_id: lettuce_types::MemorySummaryUnitId = parse_id(&request.part_id, "part_id")?;
    context
        .blocking(move |context| {
            let database = context.backend().database();
            let conversation = ConversationReader::get(database, conversation_id)
                .map_err(IntoApiError::into_api_error)?
                .conversation;
            let space = database
                .get_for_branch(conversation_id, conversation.active_branch_id)
                .map_err(memory_error)?
                .ok_or_else(|| {
                    api_error(ApiErrorCode::NotFound, "conversation memory is missing")
                })?;
            let unit = database
                .summary_unit(part_id)
                .map_err(memory_error)?
                .filter(|unit| {
                    unit.scope
                        == MemorySummaryUnitScope {
                            space_id: space.id,
                            conversation_id,
                            branch_id: conversation.active_branch_id,
                        }
                })
                .ok_or_else(|| {
                    api_error(
                        ApiErrorCode::NotFound,
                        "the summary part is not in this chat",
                    )
                })?;
            let mut views = Vec::new();
            for input in database
                .summary_unit_inputs(unit.id)
                .map_err(memory_error)?
            {
                views.extend(part_view(database, &input)?);
            }
            Ok(views)
        })
        .await
}

fn summary_parts(
    context: &ApiContext,
    scope: &MemoryReadScope,
    dynamic: &lettuce_settings::DynamicMemorySettings,
) -> Result<dto::MemorySummaryPartsView, ApiError> {
    let parts: Vec<MemorySummaryUnit> = context
        .backend()
        .database()
        .active_summary_units(
            MemorySummaryUnitScope {
                space_id: scope.memory.id,
                conversation_id: scope.conversation_id,
                branch_id: scope.branch_id,
            },
            None,
        )
        .map_err(memory_error)?
        .into_iter()
        .filter(|unit| unit.kind != MemorySummaryUnitKind::Reset)
        .collect();
    let database = context.backend().database();
    let stored = |unit: &MemorySummaryUnit| part_view(database, unit);
    let views = match &scope.summary {
        None => Vec::new(),
        Some(published) => {
            match plan_summary_adoption(&parts, &published.text, scope.summary_cursor) {
                None => parts
                    .iter()
                    .map(stored)
                    .collect::<Result<Vec<_>, ApiError>>()?
                    .into_iter()
                    .flatten()
                    .collect(),
                Some(adoption) => {
                    let mut views = parts[..adoption.start]
                        .iter()
                        .map(stored)
                        .collect::<Result<Vec<_>, ApiError>>()?
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>();
                    if let Some(kind) = part_kind(adoption.kind) {
                        views.push(dto::MemorySummaryPartView {
                            id: None,
                            kind,
                            level: adoption.level,
                            origin: origin(published.origin),
                            message_start: adoption.window_start,
                            message_end: adoption.window_end,
                            token_count: context.embedding().count_tokens(&adoption.text).ok(),
                            text: adoption.text,
                            pending: true,
                            source_count: 0,
                        });
                    }
                    for unit in &parts[adoption.end..] {
                        views.extend(stored(unit)?);
                    }
                    views
                }
            }
        }
    };
    Ok(dto::MemorySummaryPartsView {
        parts: views,
        token_budget: dynamic.summary_token_budget,
        chapter_size: dynamic.summary_chapter_size,
        message_count: scope.message_count,
    })
}

pub(super) fn category(value: lettuce_memory::MemoryCategory) -> dto::MemoryCategory {
    use dto::MemoryCategory as D;
    use lettuce_memory::MemoryCategory as M;
    match value {
        M::CharacterTrait => D::CharacterTrait,
        M::Relationship => D::Relationship,
        M::PlotEvent => D::PlotEvent,
        M::WorldDetail => D::WorldDetail,
        M::Preference => D::Preference,
        M::Other => D::Other,
        M::Milestone => D::Milestone,
        M::Boundary => D::Boundary,
        M::Profile => D::Profile,
        M::Routine => D::Routine,
        M::Episodic => D::Episodic,
        M::EmotionalSnapshot => D::EmotionalSnapshot,
    }
}

pub(super) fn latest_memory_job(
    context: &ApiContext,
    scope: &MemoryReadScope,
) -> Result<Option<JobSnapshot>, ApiError> {
    let database = context.backend().database();
    let mut cursor = None;
    loop {
        let page = database
            .list_jobs(&JobListFilter {
                kinds: vec![JobKind::MemoryExtraction],
                states: vec![],
                subject: None,
                page: PageRequest {
                    limit: PageLimit::new(200),
                    cursor,
                },
            })
            .map_err(IntoApiError::into_api_error)?;
        for job in page.items {
            let Ok(conversation) = job.subject.id.as_str().parse() else {
                continue;
            };
            if !scope.space_conversations.contains(&conversation) {
                continue;
            }
            let detail = database
                .job_detail(job.id)
                .map_err(|_| {
                    api_error(
                        ApiErrorCode::Internal,
                        "memory job detail could not be read",
                    )
                })?
                .ok_or_else(|| {
                    api_error(ApiErrorCode::Internal, "memory job admission is missing")
                })?;
            let batch =
                crate::companion::companion_memory_job::decode_memory_admission(detail.detail)
                    .map_err(|_| {
                        api_error(ApiErrorCode::Internal, "memory job admission is invalid")
                    })?;
            if batch.branch_id == scope.branch_id {
                return Ok(Some(job));
            }
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return Ok(None),
        }
    }
}

pub(crate) fn failure(job: &JobSnapshot) -> Option<dto::MemoryFailureCode> {
    let error = job.error.as_ref()?;
    use dto::MemoryFailureCode as F;
    Some(match error.message.as_str() {
        "embedding-model-unavailable" => F::EmbeddingUnavailable,
        "memory-model-required" => F::ModelMissing,
        "memory-model-invalid" => F::ModelInvalid,
        "memory-prompt-required" => F::PromptMissing,
        "memory-settings-invalid" => F::SettingsInvalid,
        "companion-memory-provider-unavailable" => F::ProviderUnavailable,
        "companion-memory-provider-rejected" => F::ProviderRejected,
        "companion-memory-invalid-response" => F::InvalidResponse,
        "companion-memory-empty-response" => F::EmptyResponse,
        "companion-memory-round-limit" => F::RoundLimit,
        "companion-memory-tool-failed" => F::ToolFailed,
        "companion-memory-recovery-failed" => F::StorageFailure,
        _ => match error.code {
            lettuce_jobs::JobErrorCode::LeaseLost => F::LeaseLost,
            lettuce_jobs::JobErrorCode::TimedOut => F::TimedOut,
            lettuce_jobs::JobErrorCode::StorageFailure => F::StorageFailure,
            _ => F::Internal,
        },
    })
}

pub(crate) fn cycle_status(state: JobState) -> dto::MemoryCycleStatus {
    match state {
        JobState::Queued => dto::MemoryCycleStatus::Queued,
        JobState::Claimed
        | JobState::Running
        | JobState::CancellationRequested
        | JobState::CleaningUp => dto::MemoryCycleStatus::Processing,
        JobState::Succeeded => dto::MemoryCycleStatus::Complete,
        JobState::Failed => dto::MemoryCycleStatus::Failed,
        JobState::Cancelled => dto::MemoryCycleStatus::Cancelled,
        JobState::Interrupted => dto::MemoryCycleStatus::Interrupted,
    }
}

pub async fn memory_get(
    context: &ApiContext,
    request: dto::ConversationRequest,
) -> Result<dto::MemoryView, ApiError> {
    let conversation_id = parse_id(&request.conversation_id, "conversation_id")?;
    context
        .blocking(move |context| {
            let database = context.backend().database();
            let conversation = ConversationReader::get(database, conversation_id)
                .map_err(IntoApiError::into_api_error)?
                .conversation;
            database
                .get_for_branch(conversation_id, conversation.active_branch_id)
                .map_err(memory_error)?
                .ok_or_else(|| {
                    api_error(ApiErrorCode::NotFound, "conversation memory is missing")
                })?;
            let scope = recount_and_read(context, |context| {
                context
                    .backend()
                    .database()
                    .read_memory_scope(conversation_id, conversation.revision)
            })?;
            memory_view(context, &conversation, scope)
        })
        .await
}

pub async fn group_companion_memory_get(
    context: &ApiContext,
    request: dto::GroupCompanionMemoryGetRequest,
) -> Result<dto::MemoryView, ApiError> {
    let conversation_id = parse_id(&request.conversation_id, "conversation_id")?;
    let character_id: lettuce_types::CharacterId = parse_id(&request.character_id, "character_id")?;
    context
        .blocking(move |context| {
            let database = context.backend().database();
            let conversation = super::live_conversation(database, conversation_id)?;
            let space = super::perspective_member_space(
                database,
                &conversation,
                character_id,
                "character_id",
            )?;
            let scope = recount_and_read(context, |context| {
                context.backend().database().read_memory_scope_for_space(
                    conversation_id,
                    conversation.revision,
                    space,
                )
            })?;
            memory_view(context, &conversation, scope)
        })
        .await
}

fn recount_and_read<F>(context: &ApiContext, read: F) -> Result<MemoryReadScope, ApiError>
where
    F: Fn(&ApiContext) -> Result<MemoryReadScope, lettuce_memory::MemoryRepositoryError>,
{
    let before = read(context).map_err(memory_error)?;
    crate::recount_unknown_memory_tokens(
        context.embedding().as_ref(),
        context.backend().database(),
        &before.memory,
        before.summary.as_ref(),
        &CancellationToken::new(),
    )
    .map_err(|error| api_error(ApiErrorCode::Internal, error.to_string()))?;
    read(context).map_err(memory_error)
}

fn memory_view(
    context: &ApiContext,
    conversation: &lettuce_conversations::Conversation,
    scope: MemoryReadScope,
) -> Result<dto::MemoryView, ApiError> {
    let database = context.backend().database();
    let stored = GlobalSettingsStore::load(database)
        .map_err(|error| api_error(ApiErrorCode::Internal, error.to_string()))?;
    let dynamic = if matches!(conversation.kind, ConversationKind::Group(_)) {
        stored.settings.effective_group_dynamic_memory()
    } else {
        &stored.settings.dynamic_memory
    };
    let latest =
        latest_memory_job(context, &scope)?.filter(|job| scope.dismissed_job != Some(job.id));
    let failure = latest.as_ref().and_then(failure);
    let mut labels = HashMap::new();
    let mut text_labels = HashMap::new();
    for cycle in &scope.cycles {
        if cycle.reverted {
            continue;
        }
        let label = format!(
            "{}-{}",
            cycle.run.summary_window.start, cycle.run.summary_window.end
        );
        for result in &cycle.results {
            if let MemoryToolOutcome::Created {
                id,
                short_id,
                memories,
            } = &result.outcome
            {
                labels.insert(*id, label.clone());
                if let Some(item) = memories.iter().find(|item| item.short_id == *short_id) {
                    text_labels.insert(item.text.clone(), label.clone());
                }
            }
        }
    }
    let chapters = dynamic.chapter_summaries_enabled
        && crate::companion::companion_memory_host::dynamic_memory_on(
            database,
            conversation,
            &stored.settings,
        )
        .map_err(IntoApiError::into_api_error)?;
    let summary_parts = chapters
        .then(|| summary_parts(context, &scope, dynamic))
        .transpose()?;
    let since = scope.message_count.saturating_sub(scope.summary_cursor);
    Ok(dto::MemoryView {
        summary_parts,
        revision: scope.memory.revision.get(),
        allowed_categories: super::allowed_categories(database, conversation)?
            .into_iter()
            .map(category)
            .collect(),
        items: scope
            .memory
            .items
            .into_iter()
            .map(|item| dto::MemoryItemView {
                id: item.id.to_string(),
                short_id: item.short_id.to_string(),
                cycle_label: labels
                    .get(&item.id)
                    .or_else(|| text_labels.get(&item.text))
                    .cloned(),
                text: item.text,
                category: item.category.map(category),
                origin: origin(item.origin),
                pinned: item.is_pinned,
                temperature: if item.is_cold {
                    dto::MemoryTemperature::Cold
                } else {
                    dto::MemoryTemperature::Hot
                },
                observed_at: item.observed_at.map(|at| at.get()),
                observed_time_precision: item.observed_time_precision,
                token_count: item.token_count,
            })
            .collect(),
        summary: scope.summary.map(|summary| dto::MemorySummaryView {
            text: summary.text,
            origin: origin(summary.origin),
            token_count: summary.token_count,
        }),
        status: dto::MemoryStatusView {
            run_mode: match dynamic.run_mode {
                lettuce_settings::MemoryRunMode::Auto => dto::MemoryRunMode::Auto,
                lettuce_settings::MemoryRunMode::AskFirst => dto::MemoryRunMode::AskFirst,
                lettuce_settings::MemoryRunMode::Manual => dto::MemoryRunMode::Manual,
            },
            interval: dynamic.summary_message_interval.max(1),
            messages_since_last_cycle: since,
            messages_until_next_cycle: u64::from(dynamic.summary_message_interval.max(1))
                .saturating_sub(since),
            total_conversation_messages: scope.message_count,
            pending_approval_count: scope
                .approval
                .as_ref()
                .filter(|approval| approval.pending)
                .map(|approval| approval.prompted_message_count),
            skipped: scope
                .approval
                .as_ref()
                .is_some_and(|approval| approval.skipped),
            latest_cycle_status: latest.as_ref().map(|job| cycle_status(job.state)),
            latest_job_id: latest.map(|job| job.id.to_string()),
            failure,
            paused_reason: (failure == Some(dto::MemoryFailureCode::LeaseLost))
                .then_some(dto::MemoryPausedReason::LeaseLost),
        },
    })
}

#[cfg(test)]
mod failure_tests {
    use super::*;
    use lettuce_jobs::{
        JobError, JobErrorCode, JobSpec, JobStore, JobSubject, OutcomeRef, SubjectKind,
    };
    use lettuce_types::{ConversationId, RequestId};

    #[test]
    fn invalid_response_and_provider_rejection_have_distinct_api_codes() {
        let database = lettuce_database::Database::open_in_memory().expect("database");
        let mut job = JobStore::create_or_get(
            &database,
            JobSpec::new(
                JobKind::MemoryExtraction,
                JobSubject::new(SubjectKind::Conversation, ConversationId::new().to_string())
                    .expect("subject"),
                OutcomeRef::Request(RequestId::new()),
            )
            .with_resources(vec![lettuce_jobs::ResourceClass::Cpu]),
        )
        .expect("job")
        .job;
        for (label, expected) in [
            (
                "companion-memory-invalid-response",
                dto::MemoryFailureCode::InvalidResponse,
            ),
            (
                "companion-memory-provider-rejected",
                dto::MemoryFailureCode::ProviderRejected,
            ),
        ] {
            job.error =
                Some(JobError::new(JobErrorCode::WorkerFailed, false, label).expect("error"));
            assert_eq!(failure(&job), Some(expected));
        }
    }
}
