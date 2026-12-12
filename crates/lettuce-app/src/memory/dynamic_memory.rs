use std::collections::{HashMap, HashSet};

use lettuce_embeddings::{
    EmbeddingProjectionError, EmbeddingRequest, MemoryEmbeddingProjection, MemoryEmbeddingRepair,
    MemoryEmbeddingRepository,
};
use lettuce_jobs::{Claim, ResourceClass, handle::JobHandle};
use lettuce_memory::{
    CreateMemoryPreparation, DynamicMemoryToolCallEvidence, MemoryBatchResult, MemorySpaceSnapshot,
    MemoryToolArguments, MemoryToolOutcome,
};
use lettuce_types::{MemoryId, MemorySpaceId, TimestampMillis, ToolExecutionId};

use crate::{EmbeddingGenerationError, EmbeddingService, MemoryEmbeddingEngine};

const TOOL_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq)]
pub struct PreparedMemoryCreate {
    pub execution_id: ToolExecutionId,
    pub preparation: CreateMemoryPreparation,
    pub projection: Option<PreparedMemoryProjection>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PreparedMemoryProjection {
    Ready {
        retrieval: MemoryEmbeddingProjection,
        dedup: Option<MemoryEmbeddingProjection>,
    },
    RepairNeeded(MemoryEmbeddingRepair),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryCreateSeed {
    pub execution_id: ToolExecutionId,
    pub id: MemoryId,
    pub token_count: Option<u32>,
    pub created_at: TimestampMillis,
}

pub(crate) fn persist_created_projections<R: MemoryEmbeddingRepository + ?Sized>(
    repository: &R,
    stored: &MemorySpaceSnapshot,
    reduction: &MemoryBatchResult,
    prepared_creates: &[PreparedMemoryCreate],
) -> Vec<MemoryId> {
    let created = reduction
        .results
        .iter()
        .filter_map(|result| match result.outcome {
            MemoryToolOutcome::Created { id, .. } => Some((result.execution_id, id)),
            _ => None,
        })
        .collect::<HashMap<_, _>>();
    let mut pending = Vec::new();
    for prepared in prepared_creates {
        let Some(&created_id) = created.get(&prepared.execution_id) else {
            continue;
        };
        if !stored.items.iter().any(|item| item.id == created_id) {
            continue;
        }
        let Some(projection) = &prepared.projection else {
            continue;
        };
        let result = match projection {
            PreparedMemoryProjection::Ready { retrieval, dedup } => {
                let primary = repository
                    .put_ready(retrieval.clone())
                    .map(|_| ())
                    .or_else(|_| {
                        repository.mark_repair_needed(MemoryEmbeddingRepair {
                            space_id: retrieval.space_id,
                            memory_id: retrieval.memory_id,
                            source_text: retrieval.source_text.clone(),
                            source_revision: retrieval.vector.source_revision.clone(),
                            dimensions: retrieval.dimensions,
                            updated_at: retrieval.updated_at,
                        })
                    });
                if let Some(dedup) = dedup
                    && let Err(error) = repository.put_ready(dedup.clone())
                {
                    tracing::warn!(%error, memory_id = %dedup.memory_id, "dedup projection write failed");
                }
                primary
            }
            PreparedMemoryProjection::RepairNeeded(repair) => {
                repository.mark_repair_needed(repair.clone())
            }
        };
        if result.is_err() {
            pending.push(created_id);
        }
    }
    pending
}

#[derive(Debug)]
pub struct DynamicMemoryCreatePreparer<
    'a,
    E: MemoryEmbeddingEngine + ?Sized,
    R: MemoryEmbeddingRepository + ?Sized,
> {
    engine: &'a E,
    repository: &'a R,
}

impl<'a, E: MemoryEmbeddingEngine + ?Sized, R: MemoryEmbeddingRepository + ?Sized>
    DynamicMemoryCreatePreparer<'a, E, R>
{
    #[must_use]
    pub const fn new(engine: &'a E, repository: &'a R) -> Self {
        Self { engine, repository }
    }

    pub fn prepare_background_calls(
        &self,
        space_id: MemorySpaceId,
        calls: &[DynamicMemoryToolCallEvidence],
        seeds: &[MemoryCreateSeed],
        duplicate_threshold: Option<lettuce_memory::Score>,
        claim: &Claim,
        handle: &JobHandle,
    ) -> Result<Vec<PreparedMemoryCreate>, DynamicMemoryPreparationError> {
        if calls.is_empty() {
            return Err(DynamicMemoryPreparationError::InvalidExecution {
                reason: "no tool calls to prepare",
            });
        }
        let run_id = calls[0].run_id;
        let attempt_id = calls[0].attempt_id;
        let round_ordinal = calls[0].round_ordinal;
        let mut previous = None;
        let mut ids = HashSet::with_capacity(calls.len());
        for call in calls {
            call.validate().map_err(|error| {
                tracing::warn!(%error, "tool call evidence failed validation");
                DynamicMemoryPreparationError::InvalidExecution {
                    reason: "tool call evidence failed validation",
                }
            })?;
            if call.run_id != run_id
                || call.attempt_id != attempt_id
                || call.round_ordinal != round_ordinal
                || call.definition_version != TOOL_VERSION
                || previous.is_some_and(|ordinal| call.ordinal != ordinal + 1)
                || !ids.insert(call.id)
            {
                return Err(DynamicMemoryPreparationError::InvalidExecution {
                    reason: "tool calls differ in run, attempt, round, version or ordinal order",
                });
            }
            previous = Some(call.ordinal);
        }
        self.prepare_call_values(
            space_id,
            calls.iter().map(|call| {
                (
                    call.id,
                    call.definition_version,
                    call.call.name.as_str(),
                    &call.call.arguments,
                )
            }),
            seeds,
            duplicate_threshold,
            claim,
            handle,
        )
    }

    fn prepare_call_values<'b>(
        &self,
        space_id: MemorySpaceId,
        calls: impl Iterator<Item = (ToolExecutionId, u32, &'b str, &'b serde_json::Value)>,
        seeds: &[MemoryCreateSeed],
        duplicate_threshold: Option<lettuce_memory::Score>,
        claim: &Claim,
        handle: &JobHandle,
    ) -> Result<Vec<PreparedMemoryCreate>, DynamicMemoryPreparationError> {
        validate_embedding_admission(claim, handle)?;
        let calls = calls.collect::<Vec<_>>();
        let cancellation = handle.cancellation_token();
        let source_revision = self.engine.source_revision();
        let dedup_space = self.engine.dedup_space();
        let (dedup_revision, dedup_dimensions) =
            dedup_space.unwrap_or((source_revision, self.engine.dimensions()));
        let effective_duplicate_threshold = duplicate_threshold.map(|threshold| {
            if threshold.basis_points() == lettuce_settings::DEFAULT_DUPLICATE_THRESHOLD_BASIS_POINTS
                && let Some(model_threshold) = self.engine.dedup_threshold()
                && let Ok(score) = lettuce_memory::Score::from_ratio(f64::from(model_threshold))
            {
                score
            } else {
                threshold
            }
        });
        let dedup_calibration = if dedup_space.is_some() {
            lettuce_embeddings::SimilarityCalibration::RawCosine
        } else {
            self.engine.calibration()
        };
        let mut existing = self
            .repository
            .list_ready(space_id, dedup_revision, dedup_dimensions)?
            .into_iter()
            .map(|projection| (projection.memory_id, projection.vector))
            .collect::<Vec<_>>();
        let seed_count = seeds.len();
        let mut seeds = seeds
            .iter()
            .map(|seed| (seed.execution_id, *seed))
            .collect::<HashMap<_, _>>();
        if seeds.len() != seed_count
            || seeds.len()
                != calls
                    .iter()
                    .filter(|(_, _, name, _)| *name == "create_memory")
                    .count()
        {
            return Err(DynamicMemoryPreparationError::InvalidSeeds {
                reason: "seed count differs from the create_memory call count",
            });
        }
        let mut prepared = Vec::with_capacity(seeds.len());
        for (execution_id, definition_version, name, value) in calls {
            if definition_version != TOOL_VERSION {
                return Err(DynamicMemoryPreparationError::InvalidExecution {
                    reason: "tool call uses an unsupported definition version",
                });
            }
            let arguments = MemoryToolArguments::parse_or_skip(name, value);
            let MemoryToolArguments::CreateMemory { text, .. } = arguments else {
                if name == "create_memory" {
                    seeds.remove(&execution_id);
                }
                continue;
            };
            let seed =
                seeds
                    .remove(&execution_id)
                    .ok_or(DynamicMemoryPreparationError::InvalidSeeds {
                        reason: "create_memory call has no seed",
                    })?;
            if cancellation.is_cancelled() {
                return Err(DynamicMemoryPreparationError::Cancelled);
            }
            let generated = self.engine.embed_document(
                &EmbeddingRequest::document(text.clone(), self.engine.dimensions()),
                &cancellation,
            );
            let (semantic_duplicates, projection) = match generated {
                Ok(doc) => {
                    let compare_vector = doc.dedup.as_ref().unwrap_or(&doc.retrieval);
                    let evidence =
                        effective_duplicate_threshold.map_or_else(Vec::new, |threshold| {
                            EmbeddingService::semantic_duplicate_matches(
                                compare_vector,
                                &existing,
                                threshold,
                                &dedup_calibration,
                            )
                        });
                    if evidence.is_empty() {
                        existing.push((seed.id, compare_vector.clone()));
                    }
                    let dedup_projection = doc.dedup.and_then(|dedup_vector| {
                        let (_, dedup_dims) = dedup_space?;
                        Some(MemoryEmbeddingProjection {
                            space_id,
                            memory_id: seed.id,
                            source_text: text.clone(),
                            vector: dedup_vector,
                            dimensions: dedup_dims,
                            updated_at: seed.created_at,
                        })
                    });
                    (
                        evidence,
                        PreparedMemoryProjection::Ready {
                            retrieval: MemoryEmbeddingProjection {
                                space_id,
                                memory_id: seed.id,
                                source_text: text,
                                vector: doc.retrieval,
                                dimensions: self.engine.dimensions(),
                                updated_at: seed.created_at,
                            },
                            dedup: dedup_projection,
                        },
                    )
                }
                Err(EmbeddingGenerationError::Cancelled) => {
                    return Err(DynamicMemoryPreparationError::Cancelled);
                }
                Err(EmbeddingGenerationError::Unavailable) if self.engine.requires_model() => {
                    return Err(DynamicMemoryPreparationError::EmbeddingUnavailable);
                }
                Err(EmbeddingGenerationError::Unavailable) => (
                    Vec::new(),
                    PreparedMemoryProjection::RepairNeeded(MemoryEmbeddingRepair {
                        space_id,
                        memory_id: seed.id,
                        source_text: text,
                        source_revision: source_revision.to_owned(),
                        dimensions: self.engine.dimensions(),
                        updated_at: seed.created_at,
                    }),
                ),
            };
            prepared.push(PreparedMemoryCreate {
                execution_id,
                preparation: CreateMemoryPreparation {
                    id: seed.id,
                    token_count: seed.token_count,
                    created_at: seed.created_at,
                    semantic_duplicates,
                },
                projection: Some(projection),
            });
        }
        if !seeds.is_empty() {
            return Err(DynamicMemoryPreparationError::InvalidSeeds {
                reason: "seeds are left over after matching the calls",
            });
        }
        Ok(prepared)
    }
}

fn validate_embedding_admission(
    claim: &Claim,
    handle: &JobHandle,
) -> Result<(), DynamicMemoryPreparationError> {
    let required = [
        ResourceClass::ModelLoad,
        ResourceClass::DiskRead,
        ResourceClass::Cpu,
    ];
    if claim.claim.job_id != handle.id()
        || claim.cancellation_policy != lettuce_jobs::CancellationPolicy::Cooperative
        || required
            .iter()
            .any(|resource| !claim.resources.contains(resource))
    {
        return Err(DynamicMemoryPreparationError::InvalidAdmission {
            reason: "claim does not belong to the job, is not cooperative or lacks a required resource",
        });
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum DynamicMemoryPreparationError {
    #[error("embedding job admission is invalid: {reason}")]
    InvalidAdmission { reason: &'static str },
    #[error("dynamic-memory execution is invalid or not running: {reason}")]
    InvalidExecution { reason: &'static str },
    #[error("dynamic-memory create seeds are invalid: {reason}")]
    InvalidSeeds { reason: &'static str },
    #[error("dynamic-memory preparation was cancelled")]
    Cancelled,
    #[error("the embedding model dynamic memory needs is unavailable")]
    EmbeddingUnavailable,
    #[error("embedding projection repository failed: {0}")]
    Projection(#[from] EmbeddingProjectionError),
}

#[cfg(test)]
mod tests {
    use lettuce_conversations::ProposedToolCall;
    use lettuce_embeddings::{
        EmbeddingDimensions, EmbeddingRequest, EmbeddingVector, MemoryEmbeddingProjection,
        MemoryEmbeddingRepository,
    };
    use lettuce_jobs::{
        AttemptNo, CancellationPolicy, Claim, ClaimRef, LeaseId, OutcomeRef, RecoveryPolicy,
        ResourceClass, WorkerId, handle::CancellationToken, handle::JobHandle,
    };
    use lettuce_memory::{
        DynamicMemoryToolCallEvidence, MemoryCategory, MemoryItem, MemoryRepository,
        MemorySpaceSnapshot, Score,
    };
    use lettuce_types::{
        DynamicMemoryAttemptId, DynamicMemoryRunId, JobId, MemoryId, MemorySpaceId, Revision,
        TimestampMillis, ToolExecutionId,
    };
    use serde_json::json;

    use super::{
        DynamicMemoryCreatePreparer, DynamicMemoryPreparationError, MemoryCreateSeed,
        PreparedMemoryCreate, PreparedMemoryProjection,
    };
    use crate::{AppBackend, EmbeddingGenerationError, MemoryEmbeddingEngine};

    struct FakeEmbeddingEngine {
        unavailable: bool,
    }

    /// Unavailable, and memory cycles must not run without it.
    struct RequiredEmbeddingEngine;

    impl MemoryEmbeddingEngine for RequiredEmbeddingEngine {
        fn source_revision(&self) -> &str {
            "v4-test"
        }

        fn dimensions(&self) -> EmbeddingDimensions {
            EmbeddingDimensions::D128
        }

        fn count_tokens(&self, _text: &str) -> Result<u32, EmbeddingGenerationError> {
            Err(EmbeddingGenerationError::Unavailable)
        }

        fn embed_memory(
            &self,
            _request: &EmbeddingRequest,
            _cancellation: &CancellationToken,
        ) -> Result<EmbeddingVector, EmbeddingGenerationError> {
            Err(EmbeddingGenerationError::Unavailable)
        }

        fn requires_model(&self) -> bool {
            true
        }
    }

    impl MemoryEmbeddingEngine for FakeEmbeddingEngine {
        fn source_revision(&self) -> &str {
            "v4-test"
        }

        fn dimensions(&self) -> EmbeddingDimensions {
            EmbeddingDimensions::D128
        }

        fn count_tokens(&self, text: &str) -> Result<u32, EmbeddingGenerationError> {
            u32::try_from(text.split_whitespace().count())
                .map_err(|_| EmbeddingGenerationError::Unavailable)
        }

        fn embed_memory(
            &self,
            request: &EmbeddingRequest,
            cancellation: &CancellationToken,
        ) -> Result<EmbeddingVector, EmbeddingGenerationError> {
            if cancellation.is_cancelled() {
                return Err(EmbeddingGenerationError::Cancelled);
            }
            if self.unavailable {
                return Err(EmbeddingGenerationError::Unavailable);
            }
            let mut values = vec![0.0; request.dimensions.get()];
            values[0] = 1.0;
            Ok(EmbeddingVector {
                source_revision: self.source_revision().to_owned(),
                values,
            })
        }
    }

    fn admitted_embedding_job() -> (Claim, JobHandle) {
        let id = JobId::new();
        (
            Claim {
                claim: ClaimRef {
                    job_id: id,
                    worker_id: WorkerId::new(),
                    attempt: AttemptNo::new(1),
                    lease_id: LeaseId::new(),
                },
                lease_expires_at: TimestampMillis::new(100),
                input_ref: OutcomeRef::MemoryRun(MemoryId::new()),
                recovery_policy: RecoveryPolicy::Restart,
                cancellation_policy: CancellationPolicy::Cooperative,
                resources: vec![
                    ResourceClass::ModelLoad,
                    ResourceClass::DiskRead,
                    ResourceClass::Cpu,
                ],
            },
            JobHandle::new(id),
        )
    }

    fn space(backend: &AppBackend, items: Vec<MemoryItem>) -> MemorySpaceId {
        let space_id = MemorySpaceId::new();
        MemoryRepository::create(
            backend.database(),
            MemorySpaceSnapshot {
                id: space_id,
                revision: Revision::INITIAL,
                items,
            },
        )
        .expect("space");
        space_id
    }

    fn create_call(text: &str) -> DynamicMemoryToolCallEvidence {
        DynamicMemoryToolCallEvidence {
            id: ToolExecutionId::new(),
            run_id: DynamicMemoryRunId::new(),
            attempt_id: DynamicMemoryAttemptId::new(),
            round_ordinal: 0,
            ordinal: 0,
            definition_version: 1,
            call: ProposedToolCall {
                provider_call_id: Some("call-0".to_owned()),
                name: "create_memory".to_owned(),
                arguments: json!({"text": text, "category": "preference"}),
                raw_arguments: None,
                provider_replay: None,
            },
            admitted_at: TimestampMillis::new(1),
        }
    }

    fn prepare(
        backend: &AppBackend,
        engine: &dyn MemoryEmbeddingEngine,
        space_id: MemorySpaceId,
        call: &DynamicMemoryToolCallEvidence,
        cancelled: bool,
    ) -> Result<Vec<PreparedMemoryCreate>, DynamicMemoryPreparationError> {
        let (claim, handle) = admitted_embedding_job();
        if cancelled {
            handle.request_cancel();
        }
        DynamicMemoryCreatePreparer::new(engine, backend.database()).prepare_background_calls(
            space_id,
            std::slice::from_ref(call),
            &[MemoryCreateSeed {
                execution_id: call.id,
                id: MemoryId::new(),
                token_count: Some(4),
                created_at: TimestampMillis::new(4),
            }],
            Some(Score::from_basis_points(9_000).expect("score")),
            &claim,
            &handle,
        )
    }

    #[test]
    fn available_embedding_prepares_a_ready_projection() {
        let backend = AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let space_id = space(&backend, Vec::new());
        let engine = FakeEmbeddingEngine { unavailable: false };
        let prepared = prepare(
            &backend,
            &engine,
            space_id,
            &create_call("Mira prefers tea"),
            false,
        )
        .expect("prepare");
        assert_eq!(prepared.len(), 1);
        assert!(prepared[0].preparation.semantic_duplicates.is_empty());
        assert!(matches!(
            &prepared[0].projection,
            Some(PreparedMemoryProjection::Ready { retrieval: projection, .. })
                if projection.memory_id == prepared[0].preparation.id
                    && projection.source_text == "Mira prefers tea"
        ));
    }

    #[test]
    fn unavailable_embedding_keeps_the_create_and_requests_repair() {
        let backend = AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let space_id = space(&backend, Vec::new());
        let engine = FakeEmbeddingEngine { unavailable: true };
        let prepared = prepare(
            &backend,
            &engine,
            space_id,
            &create_call("Mira prefers tea"),
            false,
        )
        .expect("prepare");
        assert!(matches!(
            &prepared[0].projection,
            Some(PreparedMemoryProjection::RepairNeeded(repair))
                if repair.memory_id == prepared[0].preparation.id
                    && repair.source_revision == "v4-test"
        ));
    }

    #[test]
    fn an_engine_that_requires_its_model_fails_the_create() {
        let backend = AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let space_id = space(&backend, Vec::new());
        let error = prepare(
            &backend,
            &RequiredEmbeddingEngine,
            space_id,
            &create_call("Mira prefers tea"),
            false,
        )
        .expect_err("the create needs the model");
        assert!(matches!(
            error,
            DynamicMemoryPreparationError::EmbeddingUnavailable
        ));
    }

    #[test]
    fn live_same_revision_projection_supplies_duplicate_evidence() {
        let backend = AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let existing_id = MemoryId::new();
        let space_id = space(
            &backend,
            vec![MemoryItem {
                id: existing_id,
                short_id: lettuce_memory::MemoryShortId::derived(existing_id),
                text: "Mira likes green tea".to_owned(),
                origin: lettuce_memory::MemoryOrigin::Model,
                category: Some(MemoryCategory::Other),
                source_message_id: None,
                source_role: None,
                observed_at: None,
                observed_time_precision: None,
                superseded_by: None,
                superseded_at: None,
                supersedes: Vec::new(),
                token_count: Some(3),
                is_cold: false,
                is_pinned: false,
                importance: Score::FULL,
                persistence_importance: Score::FULL,
                prompt_importance: Score::FULL,
                volatility: Score::LEGACY_VOLATILITY,
                access_count: 0,
                created_at: TimestampMillis::new(1),
                last_accessed_at: TimestampMillis::new(1),
            }],
        );
        backend
            .database()
            .put_ready(MemoryEmbeddingProjection {
                space_id,
                memory_id: existing_id,
                source_text: "Mira likes green tea".to_owned(),
                vector: EmbeddingVector {
                    source_revision: "v4-test".to_owned(),
                    values: {
                        let mut values = vec![0.0; 128];
                        values[0] = 1.0;
                        values
                    },
                },
                dimensions: EmbeddingDimensions::D128,
                updated_at: TimestampMillis::new(2),
            })
            .expect("existing projection");
        let engine = FakeEmbeddingEngine { unavailable: false };
        let prepared = prepare(
            &backend,
            &engine,
            space_id,
            &create_call("Mira strongly prefers tea"),
            false,
        )
        .expect("prepare");
        assert_eq!(
            prepared[0]
                .preparation
                .semantic_duplicates
                .iter()
                .map(|evidence| evidence.existing_id)
                .collect::<Vec<_>>(),
            [existing_id]
        );
    }

    #[test]
    fn a_create_is_compared_with_earlier_creates_of_the_same_response() {
        let backend = AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let space_id = space(&backend, Vec::new());
        let engine = FakeEmbeddingEngine { unavailable: false };
        let first = create_call("User's dog is named Max");
        let mut second = create_call("The user has a dog called Max");
        second.run_id = first.run_id;
        second.attempt_id = first.attempt_id;
        second.ordinal = 1;
        let seeds = [&first, &second].map(|call| MemoryCreateSeed {
            execution_id: call.id,
            id: MemoryId::new(),
            token_count: Some(4),
            created_at: TimestampMillis::new(4),
        });
        let (claim, handle) = admitted_embedding_job();
        let prepared = DynamicMemoryCreatePreparer::new(&engine, backend.database())
            .prepare_background_calls(
                space_id,
                &[first, second],
                &seeds,
                Some(Score::from_basis_points(9_000).expect("score")),
                &claim,
                &handle,
            )
            .expect("prepare");
        assert!(prepared[0].preparation.semantic_duplicates.is_empty());
        assert_eq!(
            prepared[1]
                .preparation
                .semantic_duplicates
                .iter()
                .map(|evidence| evidence.existing_id)
                .collect::<Vec<_>>(),
            [seeds[0].id]
        );
    }

    #[test]
    fn a_disabled_meaning_check_keeps_the_embedding_but_gathers_no_duplicates() {
        let backend = AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let space_id = space(&backend, Vec::new());
        let engine = FakeEmbeddingEngine { unavailable: false };
        let first = create_call("User's dog is named Max");
        let mut second = create_call("The user has a dog called Max");
        second.run_id = first.run_id;
        second.attempt_id = first.attempt_id;
        second.ordinal = 1;
        let seeds = [&first, &second].map(|call| MemoryCreateSeed {
            execution_id: call.id,
            id: MemoryId::new(),
            token_count: Some(4),
            created_at: TimestampMillis::new(4),
        });
        let (claim, handle) = admitted_embedding_job();
        let prepared = DynamicMemoryCreatePreparer::new(&engine, backend.database())
            .prepare_background_calls(space_id, &[first, second], &seeds, None, &claim, &handle)
            .expect("prepare");
        assert!(
            prepared
                .iter()
                .all(|create| create.preparation.semantic_duplicates.is_empty())
        );
        assert!(
            prepared.iter().all(|create| matches!(
                create.projection,
                Some(PreparedMemoryProjection::Ready { .. })
            ))
        );
    }

    #[test]
    fn cancelled_embedding_job_stops_before_preparation() {
        let backend = AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let space_id = space(&backend, Vec::new());
        let engine = FakeEmbeddingEngine { unavailable: false };
        assert!(matches!(
            prepare(
                &backend,
                &engine,
                space_id,
                &create_call("Mira prefers tea"),
                true
            ),
            Err(DynamicMemoryPreparationError::Cancelled)
        ));
    }

    struct DualBranchFakeEngine;

    impl MemoryEmbeddingEngine for DualBranchFakeEngine {
        fn source_revision(&self) -> &str {
            "v6-pro"
        }

        fn dimensions(&self) -> EmbeddingDimensions {
            EmbeddingDimensions::D1024
        }

        fn dedup_space(&self) -> Option<(&str, EmbeddingDimensions)> {
            Some(("v6-pro:dedup", EmbeddingDimensions::D256))
        }

        fn dedup_threshold(&self) -> Option<f32> {
            Some(0.9729)
        }

        fn count_tokens(&self, _text: &str) -> Result<u32, EmbeddingGenerationError> {
            Ok(4)
        }

        fn embed_memory(
            &self,
            request: &EmbeddingRequest,
            _cancellation: &CancellationToken,
        ) -> Result<EmbeddingVector, EmbeddingGenerationError> {
            let mut values = vec![0.0; request.dimensions.get()];
            values[0] = 1.0;
            Ok(EmbeddingVector {
                source_revision: "v6-pro".to_owned(),
                values,
            })
        }

        fn embed_document(
            &self,
            request: &EmbeddingRequest,
            cancellation: &CancellationToken,
        ) -> Result<lettuce_embeddings::DocumentEmbedding, EmbeddingGenerationError> {
            let retrieval = self.embed_memory(request, cancellation)?;
            let mut dedup = vec![0.0; 256];
            if request.text.contains("different") {
                dedup[0] = 0.95;
                dedup[1] = (1.0f32 - 0.95 * 0.95).sqrt();
            } else {
                dedup[0] = 1.0;
            }
            Ok(lettuce_embeddings::DocumentEmbedding {
                retrieval,
                dedup: Some(EmbeddingVector {
                    source_revision: "v6-pro:dedup".to_owned(),
                    values: dedup,
                }),
            })
        }
    }

    #[test]
    fn dual_branch_engine_compares_dedup_vectors_and_applies_model_default_threshold() {
        let backend = AppBackend::open_in_memory(TimestampMillis::new(1)).expect("backend");
        let space_id = space(&backend, Vec::new());
        let first = create_call("Elara hid the sword in the well");
        let mut near_non_dup = create_call("Elara hid a different sword in the well");
        near_non_dup.run_id = first.run_id;
        near_non_dup.attempt_id = first.attempt_id;
        near_non_dup.ordinal = 1;
        let mut exact_dup = create_call("Elara concealed the sword in the well");
        exact_dup.run_id = first.run_id;
        exact_dup.attempt_id = first.attempt_id;
        exact_dup.ordinal = 2;
        let seeds = [&first, &near_non_dup, &exact_dup].map(|call| MemoryCreateSeed {
            execution_id: call.id,
            id: MemoryId::new(),
            token_count: Some(4),
            created_at: TimestampMillis::new(4),
        });
        let (claim, handle) = admitted_embedding_job();
        let default_threshold = Score::from_basis_points(
            lettuce_settings::DEFAULT_DUPLICATE_THRESHOLD_BASIS_POINTS,
        )
        .expect("score");
        let prepared = DynamicMemoryCreatePreparer::new(&DualBranchFakeEngine, backend.database())
            .prepare_background_calls(
                space_id,
                &[first, near_non_dup, exact_dup],
                &seeds,
                Some(default_threshold),
                &claim,
                &handle,
            )
            .expect("prepare");
        // 0.95 < 0.9729 (Pro model threshold) even though 0.95 > 0.93 (legacy default).
        assert!(prepared[0].preparation.semantic_duplicates.is_empty());
        assert!(prepared[1].preparation.semantic_duplicates.is_empty());
        // 1.0 > 0.9729 -> duplicate of first!
        assert_eq!(prepared[2].preparation.semantic_duplicates.len(), 1);
        assert_eq!(
            prepared[2].preparation.semantic_duplicates[0].source_revision,
            "v6-pro:dedup"
        );
        assert_eq!(
            prepared[2].preparation.semantic_duplicates[0].dimensions,
            256
        );
        assert!(matches!(
            &prepared[0].projection,
            Some(PreparedMemoryProjection::Ready {
                retrieval,
                dedup: Some(dedup),
            }) if retrieval.vector.source_revision == "v6-pro"
                && dedup.vector.source_revision == "v6-pro:dedup"
                && dedup.dimensions == EmbeddingDimensions::D256
        ));
    }
}
