//! Reads that explain a chat to its user: the request a reply was
//! generated from, the prompt the next speaker selection would send, who
//! spoke how much, and what a reply changed about a companion.

use std::collections::HashMap;

use lettuce_companions::CompanionTurnEffectRepository;
use lettuce_contracts::{self as dto, ApiError, ApiErrorCode};
use lettuce_conversations::{
    ContextSectionKind, ConversationOverviewReader, ConversationReader, GenerationOperation,
    InitialInferenceRepository, MessageRenderSource, MessageRole, MessageVisibility,
    ParticipantRole, ParticipantSource, ProviderContextPart,
};
use lettuce_types::{ConversationId, ConversationParticipantId, MessageId, PageLimit, PageRequest};

use crate::api::ApiContext;
use crate::api::conversations::messages::{active_branch, on_timeline};
use crate::api::error::{IntoApiError, api_error, invalid_field, parse_id};
use crate::api::mapping;

fn conversation_of(
    context: &ApiContext,
    message_id: MessageId,
) -> Result<ConversationId, ApiError> {
    ConversationOverviewReader::conversation_of_message(context.backend().database(), message_id)
        .map_err(IntoApiError::into_api_error)?
        .ok_or_else(|| api_error(ApiErrorCode::NotFound, "the message was not found"))
}

const fn operation(operation: GenerationOperation) -> dto::PromptOperation {
    match operation {
        GenerationOperation::Send => dto::PromptOperation::Send,
        GenerationOperation::Continue => dto::PromptOperation::Continue,
        GenerationOperation::Regenerate => dto::PromptOperation::Regenerate,
    }
}

const fn section_kind(kind: ContextSectionKind) -> dto::PromptSectionKind {
    match kind {
        ContextSectionKind::Character => dto::PromptSectionKind::Character,
        ContextSectionKind::Persona => dto::PromptSectionKind::Persona,
        ContextSectionKind::Scene => dto::PromptSectionKind::Scene,
        ContextSectionKind::Lorebook => dto::PromptSectionKind::Lorebook,
        ContextSectionKind::Memories => dto::PromptSectionKind::Memories,
        ContextSectionKind::AuthorNote => dto::PromptSectionKind::AuthorNote,
        ContextSectionKind::CompanionState => dto::PromptSectionKind::CompanionState,
        ContextSectionKind::ScheduledNotes => dto::PromptSectionKind::ScheduledNotes,
        ContextSectionKind::GroupCast => dto::PromptSectionKind::GroupCast,
        ContextSectionKind::PromptEntry => dto::PromptSectionKind::PromptEntry,
        ContextSectionKind::History => dto::PromptSectionKind::History,
        ContextSectionKind::Media => dto::PromptSectionKind::Media,
        ContextSectionKind::Tools => dto::PromptSectionKind::Tools,
    }
}

fn prompt_part(context: &ApiContext, part: &ProviderContextPart) -> dto::PromptPart {
    match part {
        ProviderContextPart::Text { text } => dto::PromptPart::Text { text: text.clone() },
        ProviderContextPart::MediaAsset { asset_id, role } => dto::PromptPart::Media {
            asset: context.asset_ref(*asset_id),
            role: mapping::media_role(*role),
        },
        ProviderContextPart::ToolCall(call) => dto::PromptPart::ToolCall {
            name: call.name.clone(),
            arguments: call.arguments.to_string(),
        },
        ProviderContextPart::ToolResult(result) => dto::PromptPart::ToolResult {
            name: result.name.clone(),
            output: result.output.value.to_string(),
        },
    }
}

pub(super) fn snapshot_view(
    context: &ApiContext,
    turn_id: lettuce_types::GenerationTurnId,
    candidate: &lettuce_conversations::MessageCandidate,
    record: &lettuce_conversations::InitialInferenceRecord,
) -> dto::PromptSnapshot {
    let profile = &record.request.profile.chat_profile;
    let parameters = &profile.parameters;
    let budget = &record.request.context.budget;
    let sections = record.request.context.attributions.sections.as_ref();
    dto::PromptSnapshot {
        used_sources: record
            .request
            .context
            .attributions
            .used_sources
            .as_ref()
            .map(|sources| dto::PromptSources {
                lorebook_entries: sources
                    .lorebook_entries
                    .iter()
                    .map(|entry| dto::PromptLorebookEntry {
                        lorebook_id: entry.lorebook_id.to_string(),
                        entry_id: entry.entry_id.to_string(),
                        lorebook_name: entry.lorebook_name.clone(),
                        title: entry.title.clone(),
                        text: entry.text.clone(),
                    })
                    .collect(),
                memories: sources
                    .memories
                    .iter()
                    .map(|memory| dto::PromptMemory {
                        memory_id: memory.memory_id.map(|id| id.to_string()),
                        text: memory.text.clone(),
                        match_score_basis_points: memory.match_score_basis_points,
                    })
                    .collect(),
                memory_summary: sources.memory_summary.clone(),
            }),
        speaker_selection: None,
        prompt: None,
        lorebooks: Vec::new(),
        turn_id: turn_id.to_string(),
        candidate_id: candidate.id.to_string(),
        operation: operation(record.request.operation),
        model: dto::PromptModel {
            display_name: candidate.model.as_ref().map_or_else(
                || profile.external_model_id.clone(),
                |model| model.display_name.clone(),
            ),
            external_model_id: profile.external_model_id.clone(),
            provider_kind: profile.provider_kind.clone(),
        },
        streaming: profile.streaming_enabled,
        parameters: dto::PromptParameters {
            temperature: parameters.temperature,
            top_p: parameters.top_p,
            top_k: parameters.top_k,
            max_output_tokens: parameters.visible_max_output_tokens,
            context_length: parameters.context_length,
            frequency_penalty: parameters.frequency_penalty,
            presence_penalty: parameters.presence_penalty,
            repetition_penalty: parameters.repetition_penalty,
            reasoning_budget_tokens: parameters.reasoning_budget_tokens,
            total_completion_allowance: parameters.total_completion_allowance,
        },
        messages: record
            .request
            .context
            .messages
            .iter()
            .map(|message| dto::PromptMessage {
                role: mapping::message_role(message.role),
                parts: message
                    .parts
                    .iter()
                    .map(|part| prompt_part(context, part))
                    .collect(),
            })
            .collect(),
        budget: dto::PromptBudget {
            selected_messages: budget.selected_messages,
            omitted_messages: budget.omitted_messages,
            input_bytes: budget.input_bytes,
            estimated_input_tokens: budget.estimated_input_tokens,
            truncated: budget.truncated,
        },
        sections: sections.map(|sections| {
            sections
                .iter()
                .map(|section| dto::PromptSection {
                    kind: section_kind(section.kind),
                    label: section.label.clone(),
                    estimated_tokens: section.estimated_tokens,
                })
                .collect()
        }),
        sections_unavailable: sections
            .is_none()
            .then_some(dto::PromptSectionsUnavailable::PredatesBreakdown),
    }
}

fn shown_candidate(
    context: &ApiContext,
    message_id: MessageId,
) -> Result<(ConversationId, lettuce_conversations::MessageCandidate), ApiError> {
    let conversation_id = conversation_of(context, message_id)?;
    let branch_id = active_branch(context, conversation_id)?;
    let item = on_timeline(context, conversation_id, branch_id, message_id)?.item;
    if item.message.role != MessageRole::Assistant {
        return Err(invalid_field("message_id", "the message is not a reply"));
    }
    let candidate_id = match (&item.message.active_render_source, &item.active_revision) {
        (MessageRenderSource::Candidate(id), _) => Some(*id),
        (MessageRenderSource::Revision(_), Some(revision)) => revision.supersedes_candidate_id,
        (MessageRenderSource::Revision(_), None) => None,
    }
    .ok_or_else(|| {
        api_error(
            ApiErrorCode::NotFound,
            "the reply has no generated variant with a recorded request",
        )
    })?;
    let candidate = ConversationReader::get_candidate(context.backend().database(), candidate_id)
        .map_err(IntoApiError::into_api_error)?;
    Ok((conversation_id, candidate))
}

/// The HTTP requests and raw answers behind the shown reply, in the order
/// they were sent.
pub async fn message_provider_exchanges(
    context: &ApiContext,
    request: dto::MessagePromptSnapshotRequest,
) -> Result<dto::ProviderExchanges, ApiError> {
    let message_id: MessageId = parse_id(&request.message_id, "message_id")?;
    context
        .blocking(move |context| {
            let (_, candidate) = shown_candidate(context, message_id)?;
            let exchanges = context
                .backend()
                .exchanges()
                .of_attempt(candidate.attempt_id)
                .into_iter()
                .map(|exchange| dto::ProviderExchange {
                    request_body: exchange.request.text(),
                    request_truncated: exchange.request.truncated,
                    response_body: exchange.response.text(),
                    response_truncated: exchange.response.truncated,
                    elapsed_ms: u32::try_from(exchange.elapsed_ms).unwrap_or(u32::MAX),
                    error: exchange.error.map(str::to_owned),
                    url: exchange.url,
                    status: exchange.status,
                    content_type: exchange.content_type,
                    request_id: exchange.request_id,
                })
                .collect();
            Ok(dto::ProviderExchanges { exchanges })
        })
        .await
}

/// The request a reply was generated from, as recorded when it was sent:
/// the messages, the resolved sampling parameters and, for a request
/// recorded with them, what each source contributed. A reply whose request
/// was never recorded (imported ones) is `NotFound`. The reply shown, or the
/// variant an edit of it supersedes, decides which request it is.
pub async fn message_prompt_snapshot(
    context: &ApiContext,
    request: dto::MessagePromptSnapshotRequest,
) -> Result<dto::PromptSnapshot, ApiError> {
    let message_id: MessageId = parse_id(&request.message_id, "message_id")?;
    context
        .blocking(move |context| {
            let database = context.backend().database();
            let (conversation_id, candidate) = shown_candidate(context, message_id)?;
            let turn = ConversationReader::get_turn(database, candidate.turn_id)
                .map_err(IntoApiError::into_api_error)?;
            let job_id = turn
                .attempts
                .iter()
                .find(|attempt| attempt.id == candidate.attempt_id)
                .and_then(|attempt| attempt.job_id)
                .ok_or_else(|| {
                    api_error(
                        ApiErrorCode::NotFound,
                        "the reply's request was never recorded",
                    )
                })?;
            let record = InitialInferenceRepository::initial_inference_for_attempt(
                database,
                conversation_id,
                turn.id,
                candidate.attempt_id,
                job_id,
            )
            .map_err(IntoApiError::into_api_error)?
            .ok_or_else(|| {
                api_error(
                    ApiErrorCode::NotFound,
                    "the reply's request was never recorded",
                )
            })?;
            let mut view = snapshot_view(context, turn.id, &candidate, &record);
            view.speaker_selection =
                turn.selected_speaker
                    .as_ref()
                    .map(|decision| dto::SpeakerSelectionDetails {
                        reason: decision.rationale_summary.clone(),
                        heuristic_fallback: decision.fallback
                            == lettuce_conversations::SpeakerFallback::Heuristic,
                    });
            view.prompt = turn
                .prompt
                .as_ref()
                .map(|prompt| {
                    Ok::<_, ApiError>(dto::HistoricalSourceView {
                        id: prompt.document_id.to_string(),
                        name: prompt.name.clone(),
                        deleted: lettuce_context::PromptRepository::get(
                            database,
                            prompt.document_id,
                        )
                        .map_err(IntoApiError::into_api_error)?
                        .is_none(),
                    })
                })
                .transpose()?;
            view.lorebooks = turn
                .lorebooks
                .iter()
                .map(|book| {
                    Ok(dto::HistoricalSourceView {
                        id: book.lorebook_id.to_string(),
                        name: book.name.clone(),
                        deleted: lettuce_context::LorebookRepository::get(
                            database,
                            book.lorebook_id,
                        )
                        .map_err(IntoApiError::into_api_error)?
                        .is_none(),
                    })
                })
                .collect::<Result<_, ApiError>>()?;
            Ok(view)
        })
        .await
}

/// The prompt the chat's next LLM speaker selection would send, rendered
/// from the live cast and the selected branch, plus `user_message` when the
/// caller asks about one that is not sent yet. Nothing is sent to a
/// provider. A one-to-one chat has no speaker selection (`Unsupported`), and
/// a group without a member that can speak is `Conflict`.
pub async fn conversation_speaker_selection_preview(
    context: &ApiContext,
    request: dto::SpeakerSelectionPreviewRequest,
) -> Result<dto::SpeakerSelectionPreview, ApiError> {
    let conversation_id: ConversationId = parse_id(&request.conversation_id, "conversation_id")?;
    context
        .blocking(move |context| {
            let backend = context.backend();
            let embedding = context.embedding();
            let runner = backend.prepared_conversation_generation_runner(
                embedding.as_ref(),
                context.inference(),
                &crate::api::worker::UnstoredReplyMedia,
            );
            let prompt = runner
                .speaker_selection_preview(
                    conversation_id,
                    request.user_message.as_deref(),
                    context.now(),
                )
                .map_err(|error| match error {
                    crate::ConversationGenerationInputError::Repository(error) => {
                        error.into_api_error()
                    }
                    crate::ConversationGenerationInputError::SpeakerUnavailable => {
                        api_error(ApiErrorCode::Conflict, "no member of the group can speak")
                    }
                    error => api_error(ApiErrorCode::Internal, format!("{error:?}")),
                })?
                .ok_or_else(|| {
                    api_error(
                        ApiErrorCode::Unsupported,
                        "only a group chat selects its speaker",
                    )
                })?;
            Ok(dto::SpeakerSelectionPreview { prompt })
        })
        .await
}

/// Each character's replies on the selected branch: how many of the visible
/// replies it spoke, the share, and its newest one. Counted from the
/// timeline as it is now, so deleting, regenerating with another speaker or
/// switching branch changes it; nothing is counted separately.
pub async fn conversation_participation_stats(
    context: &ApiContext,
    request: dto::ConversationRequest,
) -> Result<dto::ParticipationStats, ApiError> {
    let conversation_id: ConversationId = parse_id(&request.conversation_id, "conversation_id")?;
    context
        .blocking(move |context| {
            let database = context.backend().database();
            let conversation = ConversationReader::get(database, conversation_id)
                .map_err(IntoApiError::into_api_error)?
                .conversation;
            let mut counts: HashMap<ConversationParticipantId, u64> = HashMap::new();
            let mut newest: HashMap<ConversationParticipantId, (MessageId, i64)> = HashMap::new();
            let mut cursor = None;
            loop {
                let page = ConversationReader::timeline_page(
                    database,
                    conversation_id,
                    conversation.active_branch_id,
                    &PageRequest {
                        cursor,
                        limit: PageLimit::new(200),
                    },
                )
                .map_err(IntoApiError::into_api_error)?;
                for item in &page.items {
                    let message = &item.message;
                    let Some(author) = message.author_participant_id else {
                        continue;
                    };
                    if message.role != MessageRole::Assistant
                        || message.visibility != MessageVisibility::Visible
                    {
                        continue;
                    }
                    *counts.entry(author).or_default() += 1;
                    newest
                        .entry(author)
                        .or_insert((message.id, message.created_at.get()));
                }
                match page.next_cursor {
                    Some(next) => cursor = Some(next),
                    None => break,
                }
            }
            let total = counts.values().sum::<u64>();
            let items = conversation
                .participants
                .iter()
                .filter(|participant| participant.role == ParticipantRole::Character)
                .map(|participant| {
                    let count = counts.get(&participant.id).copied().unwrap_or_default();
                    let last = newest.get(&participant.id);
                    dto::ParticipationStat {
                        participant_id: participant.id.to_string(),
                        character_id: match participant.source {
                            ParticipantSource::Character(id) => Some(id.to_string()),
                            _ => None,
                        },
                        name: participant.display_name.clone(),
                        enabled: participant.enabled,
                        muted: participant.muted,
                        message_count: count,
                        percent: if total == 0 {
                            0
                        } else {
                            u32::try_from((count as f64 / total as f64 * 100.0).round() as u64)
                                .unwrap_or(100)
                        },
                        last_spoke_message_id: last.map(|(id, _)| id.to_string()),
                        last_spoke_at: last.map(|(_, at)| *at),
                    }
                })
                .collect();
            Ok(dto::ParticipationStats {
                items,
                total_messages: total,
            })
        })
        .await
}

/// Status and memory changes come from the memory system, not from the log row.
fn effect_view(
    context: &ApiContext,
    conversation_id: lettuce_types::ConversationId,
    message_id: MessageId,
    sheet: &lettuce_companions::CompanionMessageSheet,
) -> Result<dto::MessageCompanionEffect, ApiError> {
    use lettuce_companions::CompanionMemoryChanges;
    use lettuce_memory::{DynamicMemoryRunRepository, MemoryRepository, MemorySummaryRepository};

    let database = context.backend().database();
    fn unreadable<E>(_: E) -> ApiError {
        api_error(
            ApiErrorCode::Internal,
            "the companion effect could not be read",
        )
    }
    let mut changes = CompanionMemoryChanges::default();
    let mut texts: Vec<(lettuce_types::MemoryId, String)> = Vec::new();
    let mut messages_until_memory_cycle = None;
    let status = if sheet.invalidated {
        dto::CompanionEffectStatus::Invalidated
    } else {
        let aggregate = ConversationReader::get(database, conversation_id)
            .map_err(IntoApiError::into_api_error)?;
        let branch_id = aggregate.conversation.active_branch_id;
        let progress = database
            .memory_progress_for_message(conversation_id, message_id, branch_id)
            .map_err(unreadable)?;
        let space = MemoryRepository::get_for_branch(database, conversation_id, branch_id)
            .map_err(unreadable)?;
        let cursor = match &space {
            Some(space) => MemorySummaryRepository::summary_cursor(
                database,
                space.id,
                conversation_id,
                branch_id,
            )
            .map_err(unreadable)?,
            None => 0,
        };
        if progress.dialogue_index < cursor {
            if let Some(space) = &space {
                let before = progress
                    .succeeded_run_id
                    .map(|id| database.load_dynamic_memory_run(id))
                    .transpose()
                    .map_err(unreadable)?
                    .map(|run| {
                        run.starting_memory
                            .items
                            .into_iter()
                            .map(|item| item.id)
                            .collect::<std::collections::HashSet<_>>()
                    })
                    .unwrap_or_default();
                let from_turn =
                    |item: &lettuce_memory::MemoryItem| item.source_message_id == Some(message_id);
                texts = space
                    .items
                    .iter()
                    .map(|item| (item.id, item.text.clone()))
                    .collect();
                for item in &space.items {
                    if from_turn(item) {
                        if before.contains(&item.id) {
                            changes.updated.push(item.id);
                        } else {
                            changes.added.push(item.id);
                        }
                    } else if item.superseded_by.is_some_and(|replacement| {
                        space
                            .items
                            .iter()
                            .any(|other| other.id == replacement && from_turn(other))
                    }) {
                        changes.superseded.push(item.id);
                    }
                }
            }
            dto::CompanionEffectStatus::Ready
        } else if progress.latest_attempt_failed {
            dto::CompanionEffectStatus::Failed
        } else {
            let settings = lettuce_settings::GlobalSettingsStore::load(database)
                .map_err(unreadable)?
                .settings;
            let memory_on = crate::companion::companion_memory_host::dynamic_memory_on(
                database,
                &aggregate.conversation,
                &settings,
            )
            .map_err(unreadable)?;
            if memory_on {
                let dynamic = &settings.dynamic_memory;
                if dynamic.run_mode != lettuce_settings::MemoryRunMode::Manual {
                    use lettuce_memory::MemoryReadRepository;
                    messages_until_memory_cycle = database
                        .read_memory_scope(conversation_id, aggregate.conversation.revision)
                        .ok()
                        .map(|scope| {
                            u64::from(dynamic.summary_message_interval.max(1)).saturating_sub(
                                scope.message_count.saturating_sub(scope.summary_cursor),
                            )
                        });
                }
                dto::CompanionEffectStatus::Processing
            } else {
                dto::CompanionEffectStatus::Ready
            }
        }
    };
    let ids = |ids: &[lettuce_types::MemoryId]| {
        ids.iter()
            .map(|id| {
                texts
                    .iter()
                    .find(|(known, _)| known == id)
                    .map_or_else(|| id.to_string(), |(_, text)| text.clone())
            })
            .collect()
    };
    Ok(dto::MessageCompanionEffect {
        status,
        summary: (status == dto::CompanionEffectStatus::Ready)
            .then(|| {
                crate::companion::companion_memory_effect::summarize_turn_effect(sheet, &changes)
            })
            .flatten(),
        relationship: dto::RelationshipChange {
            closeness: sheet.relationship_delta.closeness,
            trust: sheet.relationship_delta.trust,
            affection: sheet.relationship_delta.affection,
            tension: sheet.relationship_delta.tension,
            stability: sheet.relationship_delta.stability,
        },
        relationship_levels: sheet
            .relationship
            .as_ref()
            .map(|state| dto::RelationshipChange {
                closeness: state.closeness,
                trust: state.trust,
                affection: state.affection,
                tension: state.tension,
                stability: state.stability,
            }),
        feelings: crate::api::companion::feeling_change(&sheet.emotion_delta),
        feeling_levels: sheet
            .levels
            .as_ref()
            .map(crate::api::companion::feelings_view),
        labels: sheet
            .fired
            .iter()
            .filter_map(|label| {
                let [joy, warmth, affection, sadness, anger, fear] =
                    lettuce_companions::label_steps(label)?;
                Some(dto::CompanionFiredLabel {
                    label: label.clone(),
                    steps: dto::FeelingChange {
                        joy,
                        warmth,
                        affection,
                        sadness,
                        anger,
                        fear,
                    },
                    resolved_by: lettuce_companions::resolved_by(label, &sheet.fired)
                        .map(str::to_owned),
                })
            })
            .collect(),
        paused: sheet.paused,
        memories_added: ids(&changes.added),
        memories_updated: ids(&changes.updated),
        memories_superseded: ids(&changes.superseded),
        messages_until_memory_cycle,
    })
}

/// What a message of a direct companion chat changed: none for a message without a
/// log row. An effect that is still processing settles later, and
/// `ApiEvent::MessageEffectSettled` says when to read it again.
pub async fn message_companion_effect(
    context: &ApiContext,
    request: dto::MessageCompanionEffectRequest,
) -> Result<Option<dto::MessageCompanionEffect>, ApiError> {
    let message_id: MessageId = parse_id(&request.message_id, "message_id")?;
    context
        .blocking(move |context| {
            let conversation_id = conversation_of(context, message_id)?;
            let sheet = CompanionTurnEffectRepository::sheet_for_message(
                context.backend().database(),
                conversation_id,
                message_id,
            )
            .map_err(|_| {
                api_error(
                    ApiErrorCode::Internal,
                    "the companion effect could not be read",
                )
            })?;
            sheet
                .as_ref()
                .map(|sheet| effect_view(context, conversation_id, message_id, sheet))
                .transpose()
        })
        .await
}
